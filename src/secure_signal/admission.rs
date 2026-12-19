use super::{bind_signal, signaling_root, wan_route, PAIR_MS};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    config::{Config, RENDEZVOUS_PORT},
    rendezvous_proto::{secure_signal::Kind, SecureSignal},
    secure_signal::{public_ip, KCP4, KCP6, WEBRTC},
    socket_client::check_port,
    sodiumoxide::crypto::sign,
    tcp::FramedStream,
    timeout,
    tokio::net::lookup_host,
    ResultType, Stream,
};
use std::net::SocketAddr;

fn session_binding(
    key: &str,
    host: bool,
    ticket: &[u8; 102],
    transports: u32,
    own: &sign::PublicKey,
) -> ResultType<SecureSignal> {
    let allowed = match ticket[5] {
        4 => KCP4 | WEBRTC,
        6 => KCP6 | WEBRTC,
        _ => bail!("Invalid session address family"),
    };
    ensure!(
        transports != 0 && transports & !allowed == 0,
        "Invalid session transports"
    );
    ensure!(
        ticket.starts_with(b"RDAU1") && ticket[6..38] != [0; 32],
        "Invalid session ticket"
    );
    let controller =
        sign::PublicKey::from_slice(&ticket[38..70]).context("Missing controller key")?;
    let responder = sign::PublicKey::from_slice(&ticket[70..]).context("Missing host key")?;
    ensure!(
        controller != responder
            && own == if host { &responder } else { &controller }
            && sign::to_curve25519_pk(&controller).is_ok()
            && sign::to_curve25519_pk(&responder).is_ok(),
        "Invalid session identities"
    );
    Ok(SecureSignal {
        kind: if host { Kind::PULL } else { Kind::OPEN }.into(),
        build: "session-v1".into(),
        licence_key: key.into(),
        ticket: ticket.to_vec().into(),
        transports,
        ..Default::default()
    })
}

fn session_grant(grant: SecureSignal, ipv4: bool, offered: u32) -> ResultType<(SocketAddr, u32)> {
    let address: SocketAddr = grant.peer_addr.parse()?;
    let expected = SecureSignal {
        kind: Kind::PAIRED.into(),
        peer_addr: address.to_string(),
        transports: grant.transports,
        ..Default::default()
    };
    ensure!(
        grant == expected
            && address.is_ipv4() == ipv4
            && address.port() != 0
            && public_ip(address.ip())
            && address == SocketAddr::new(address.ip(), address.port())
            && grant.transports != 0
            && grant.transports & !offered == 0,
        "Invalid session grant"
    );
    Ok((address, grant.transports))
}

fn check_consent(server: &str, key: &str, transports: u32) -> ResultType<()> {
    wan_route::check_root(server, key)?;
    ensure!(
        wan_route::transports(server) & transports == transports,
        "Session transport not authorized"
    );
    Ok(())
}

pub(crate) async fn admit_session(
    server: &str,
    key: &str,
    host: bool,
    ticket: &[u8; 102],
    transports: u32,
) -> ResultType<(SocketAddr, u32, SocketAddr)> {
    timeout(PAIR_MS, async {
        check_consent(server, key, transports)?;
        let root = signaling_root(server, key)?;
        let (sk, pk) = Config::get_existing_key_pair().context("Missing device key")?;
        let device_sk = sign::SecretKey::from_slice(&sk).context("Invalid device key")?;
        let own = device_sk.public_key();
        ensure!(own.0 == pk[..], "Inconsistent device key");
        let bind = session_binding(key, host, ticket, transports, &own)?;

        // The TCP source observed by the server must belong to the ticket family.
        // Keep the original server name as the consent and pin scope.
        let ipv4 = ticket[5] == 4;
        let target = lookup_host(check_port(server.trim(), RENDEZVOUS_PORT))
            .await?
            .find(|addr| match addr {
                SocketAddr::V4(_) => ipv4,
                SocketAddr::V6(v6) => !ipv4 && v6.ip().to_ipv4_mapped().is_none(),
            })
            .context("No signaling server address for session family")?;
        let mut socket = Stream::Tcp(FramedStream::new(target, None, PAIR_MS).await?);
        let grant = bind_signal(&mut socket, &root, bind, &device_sk).await?;
        let (address, mask) = session_grant(grant, ipv4, transports)?;
        check_consent(server, key, mask)?;
        Ok((address, mask, target))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ticket_binds_role_family_and_device_keys_without_ids() {
        let (controller, _) = sign::gen_keypair();
        let (host, _) = sign::gen_keypair();
        let mut ticket = [1; 102];
        ticket[..6].copy_from_slice(b"RDAU1\x04");
        ticket[38..70].copy_from_slice(&controller.0);
        ticket[70..].copy_from_slice(&host.0);
        let open = session_binding("key", false, &ticket, KCP4 | WEBRTC, &controller).unwrap();
        assert_eq!(open.kind.enum_value(), Ok(Kind::OPEN));
        assert!(open.id.is_empty() && open.target.is_empty());
        assert_eq!(open.build, "session-v1");
        assert_eq!(open.licence_key, "key");
        assert_eq!(open.ticket[..], ticket);
        assert!(session_binding("key", true, &ticket, WEBRTC, &controller).is_err());
        assert!(session_binding("key", true, &ticket, KCP6, &host).is_err());
        ticket[5] = 6;
        let pull = session_binding("key", true, &ticket, KCP6, &host).unwrap();
        assert_eq!(pull.kind.enum_value(), Ok(Kind::PULL));
        assert!(session_binding("key", true, &ticket, KCP4, &host).is_err());
        ticket[38..70].copy_from_slice(&host.0);
        assert!(session_binding("key", true, &ticket, WEBRTC, &host).is_err());
        ticket[38..70].fill(0);
        assert!(session_binding("key", true, &ticket, WEBRTC, &host).is_err());
    }

    #[test]
    fn session_grant_requires_only_public_peer_and_offered_transports() {
        let paired = |addr: &str| SecureSignal {
            kind: Kind::PAIRED.into(),
            peer_addr: addr.into(),
            transports: WEBRTC,
            ..Default::default()
        };
        let v4 = "8.8.8.8:45000";
        let v6 = "[2606:4700:4700::1111]:45000";
        assert_eq!(
            session_grant(paired(v4), true, WEBRTC | KCP4).unwrap(),
            (v4.parse().unwrap(), WEBRTC)
        );
        assert!(session_grant(paired(v6), false, WEBRTC).is_ok());
        assert!(session_grant(paired(v4), true, KCP4).is_err());
        let mut empty = paired(v4);
        empty.transports = 0;
        assert!(session_grant(empty, true, WEBRTC).is_err());
        for addr in [v6, "10.0.0.1:45000", "8.8.8.8:0", "8.8.8.8:080"] {
            assert!(session_grant(paired(addr), true, WEBRTC).is_err());
        }
        assert!(session_grant(paired("[2606:4700:4700::1111%3]:45000"), false, WEBRTC).is_err());
        let mut pilot = paired(v4);
        pilot.signed_id = vec![1].into();
        assert!(session_grant(pilot, true, WEBRTC).is_err());
        let mut pilot = paired(v4);
        pilot.pair_secret = vec![1; 32].into();
        assert!(session_grant(pilot, true, WEBRTC).is_err());
    }
}
