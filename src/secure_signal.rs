mod admission;
mod direct;
pub(crate) mod kcp;
mod mapping;

pub(crate) use admission::admit_session;
pub(crate) use direct::connect;
pub(crate) use mapping::discover_session;

use crate::{client::wan_route, create_symmetric_key_msg, get_rs_pk};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    bail,
    config::{self, Config},
    protobuf::Message,
    rendezvous_proto::{
        rendezvous_message::Union, secure_signal::Kind, KeyExchange, KxParams, RendezvousMessage,
        SecureSignal,
    },
    secure_signal::{binding, ALL, KCP4, KCP6, VERSION},
    socket_client::connect_tcp,
    sodiumoxide::crypto::sign,
    tcp::{KxTranscript, KX_PARAMS_DOMAIN},
    timeout, ResultType, Stream,
};
use std::{
    io::{Error, ErrorKind},
    net::SocketAddr,
};

const PAIR_MS: u64 = 5_000;
const MAX_FRAME: usize = 64 * 1024;
const MAX_CANDIDATES: usize = 128;
const MAX_CANDIDATE_BYTES: usize = 2048;

pub(crate) async fn receive(socket: &mut Stream) -> ResultType<Union> {
    socket.set_max_packet_length(MAX_FRAME);
    let bytes = socket
        .next()
        .await
        .ok_or(ErrorKind::UnexpectedEof)
        .map_err(Error::from)??;
    RendezvousMessage::parse_from_bytes(&bytes)?
        .union
        .context("Empty signaling message")
}

struct Pair {
    socket: Stream,
    address: SocketAddr,
    grant: SecureSignal,
}

async fn pair(server: &str, key: &str, target: &str, ticket: &[u8]) -> ResultType<Pair> {
    wan_route::check_root(server, key)?;
    let (sk, _) = Config::get_existing_key_pair().context("Missing device key")?;
    let device_sk = sign::SecretKey::from_slice(&sk).context("Invalid device key")?;
    pair_with_identity(
        server,
        key,
        target,
        ticket,
        &Config::get_id(),
        include_str!("../FORK_VERSION").trim(),
        &device_sk,
        wan_route::transports(server),
    )
    .await
}

async fn pair_with_identity(
    server: &str,
    key: &str,
    target: &str,
    ticket: &[u8],
    id: &str,
    build: &str,
    device_sk: &sign::SecretKey,
    transports: u32,
) -> ResultType<Pair> {
    timeout(PAIR_MS, async {
        let kind = match (target.is_empty(), ticket.len()) {
            (false, 0) => Kind::OPEN,
            (true, 32) => Kind::PULL,
            _ => bail!("Invalid signaling role"),
        };
        ensure!(
            !id.is_empty() && !build.is_empty(),
            "Missing signaling identity"
        );
        ensure!(
            transports != 0 && transports & !ALL == 0,
            "No permitted transport"
        );
        let root = signaling_root(server, key)?;
        let mut socket = connect_tcp(server, PAIR_MS).await?;
        let bind = SecureSignal {
            kind: kind.into(),
            id: id.into(),
            build: build.into(),
            target: target.into(),
            ticket: ticket.to_vec().into(),
            licence_key: key.into(),
            transports,
            ..Default::default()
        };
        let grant = bind_signal(&mut socket, &root, bind, device_sk).await?;
        let address: SocketAddr = grant.peer_addr.parse()?;
        let expected = SecureSignal {
            kind: Kind::PAIRED.into(),
            peer_addr: address.to_string(),
            pair_secret: grant.pair_secret.clone(),
            signed_id: grant.signed_id.clone(),
            transports: grant.transports,
            ..Default::default()
        };
        ensure!(
            grant == expected
                && address.port() != 0
                && !address.ip().is_unspecified()
                && grant.transports != 0
                && grant.transports & !transports == 0
                && grant.pair_secret.len()
                    == if grant.transports & (KCP4 | KCP6) != 0 {
                        32
                    } else {
                        0
                    },
            "Invalid signaling grant"
        );
        if target.is_empty() {
            ensure!(grant.signed_id.is_empty(), "Unexpected target signature");
        } else {
            let (device, _) = crate::decode_id_pk(&grant.signed_id, &root)?;
            ensure!(device == target, "Unexpected signed target");
        }
        Ok(Pair {
            socket,
            address,
            grant,
        })
    })
    .await?
}

fn signaling_root(server: &str, key: &str) -> ResultType<sign::PublicKey> {
    let root = get_rs_pk(key).context("Invalid signaling server key")?;
    ensure!(
        Some(root) != get_rs_pk(config::RS_PUB_KEY),
        "Custom server key required"
    );
    ensure!(
        !server.contains("://") && !config::use_ws() && Config::get_socks().is_none(),
        "Signaling requires direct TCP"
    );
    Ok(root)
}

async fn bind_signal(
    socket: &mut Stream,
    root: &sign::PublicKey,
    mut bind: SecureSignal,
    device_sk: &sign::SecretKey,
) -> ResultType<SecureSignal> {
    ensure!(
        matches!(socket, Stream::Tcp(tcp) if tcp.0.get_ref().0.as_ref().tcp_socket().is_some()),
        "Signaling requires direct TCP"
    );
    let mut msg = RendezvousMessage::new();
    msg.set_secure_signal(SecureSignal {
        kind: Kind::HELLO.into(),
        ..Default::default()
    });
    socket.send(&msg).await?;
    let Union::KeyExchange(ex) = receive(socket).await? else {
        bail!("Expected signaling key exchange");
    };
    ensure!(ex.version == 1 && ex.keys.len() == 1, "Expected KX v1");
    let responder: [u8; 32] = sign::verify(&ex.keys[0], root)
        .map_err(|_| anyhow!("Invalid signaling key signature"))?
        .try_into()
        .map_err(|_| anyhow!("Invalid signaling key length"))?;
    ensure!(responder[31] & 0x80 != 0, "Missing signed KX marker");
    let signed = sign::verify(&ex.signed_params, root)
        .map_err(|_| anyhow!("Invalid signaling parameter signature"))?;
    let params = KxParams::parse_from_bytes(
        signed
            .strip_prefix(KX_PARAMS_DOMAIN)
            .context("Invalid KX domain")?,
    )?;
    ensure!(
        params.pk[..] == responder
            && params.version == ex.version
            && params.signal_version == VERSION,
        "Invalid signed signaling parameters"
    );
    let (pk, sealed, secret) = create_symmetric_key_msg(responder);
    let initiator: [u8; 32] = pk[..].try_into().context("Invalid initiator key length")?;
    msg.set_key_exchange(KeyExchange {
        keys: vec![pk, sealed],
        version: 1,
        ..Default::default()
    });
    socket.send(&msg).await?;
    socket.set_negotiated_key(
        secret,
        true,
        &KxTranscript {
            initiator_pk: &initiator,
            responder_pk: &responder,
            advertised: ex.version,
            picked: 1,
        },
    )?;
    ensure!(socket.is_secured(), "Unsecured signaling stream");
    bind.proof = sign::sign(&binding(&root.0, &initiator, &responder, &bind), device_sk).into();
    msg.set_secure_signal(bind);
    socket.send(&msg).await?;
    let Union::SecureSignal(grant) = receive(socket).await? else {
        bail!("Expected PAIRED");
    };
    Ok(grant)
}
