use super::Endpoint;
use crate::kcp_stream::KcpStream;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    secure_signal::{public_ip, KCP4, KCP6},
    sha2::{Digest, Sha256},
    sodiumoxide::{
        crypto::{auth, box_, secretbox},
        utils::memcmp,
    },
    tcp::KxTranscript,
    webrtc::WebRTCStream,
    ResultType, Stream,
};
use std::sync::Arc;

pub(super) async fn kcp(
    ep: Endpoint,
    host: bool,
    controller: &[u8; 32],
    responder: &[u8; 32],
) -> ResultType<(KcpStream, Stream)> {
    let family = if ep.remote.is_ipv4() { KCP4 } else { KCP6 };
    let binding = Sha256::new()
        .chain_update(b"RustDesk/session/kcp/v1\0")
        .chain_update(family.to_be_bytes())
        .chain_update(controller)
        .chain_update(responder);
    let punch = binding.clone().chain_update(b"punch").finalize();
    let (guard, mut stream) =
        crate::secure_signal::kcp::establish(ep.socket, ep.advertised, ep.remote, &punch, host)
            .await?;

    // Authenticate each ephemeral key with its sender's role before using it.
    let mac_key = |role: bool| {
        auth::Key(
            binding
                .clone()
                .chain_update(b"kx")
                .chain_update([u8::from(role)])
                .finalize()
                .into(),
        )
    };
    let (pk, sk) = box_::gen_keypair();
    stream.set_max_packet_length(box_::PUBLICKEYBYTES);
    stream.send_raw(pk.0.to_vec()).await?;
    let tag = auth::authenticate(&pk.0, &mac_key(host));
    stream.send_raw(tag.0.to_vec()).await?;
    let peer = stream.next().await.context("Missing session KCP key")??;
    let peer = box_::PublicKey::from_slice(&peer).context("Invalid session KCP key")?;
    let tag = stream.next().await.context("Missing session KCP tag")??;
    let tag = auth::Tag::from_slice(&tag).context("Invalid session KCP tag")?;
    ensure!(
        auth::verify(&tag, &peer.0, &mac_key(!host)),
        "Session KCP key authentication failed"
    );
    let shared = box_::precompute(&peer, &sk);
    ensure!(
        !memcmp(&shared.0, &[0; 32]),
        "Invalid session KCP shared key"
    );
    let (initiator, responder) = if host { (peer, pk) } else { (pk, peer) };
    stream.set_negotiated_key(
        secretbox::Key(shared.0),
        !host,
        &KxTranscript {
            initiator_pk: &initiator.0,
            responder_pk: &responder.0,
            advertised: 1,
            picked: 1,
        },
    )?;

    // Echo the peer's key under the new directional keys, never via send_bytes.
    stream.set_max_packet_length(box_::PUBLICKEYBYTES + secretbox::MACBYTES);
    stream.send_raw(peer.0.to_vec()).await?;
    let got = stream
        .next()
        .await
        .context("Missing session KCP confirmation")??;
    ensure!(got[..] == pk.0, "Session KCP confirmation mismatch");
    stream.set_max_packet_length(usize::MAX);
    Ok((guard, stream))
}

pub(super) async fn open(ep: Endpoint, remote_description: &str) -> ResultType<WebRTCStream> {
    ensure!(
        [ep.advertised, ep.remote]
            .iter()
            .all(|addr| addr.is_ipv4() && addr.port() >= 1024 && public_ip(addr.ip())),
        "Invalid session WebRTC endpoints"
    );
    let socket = Arc::try_unwrap(ep.socket).map_err(|_| anyhow!("Shared session UDP socket"))?;
    socket.connect(ep.remote).await?;
    WebRTCStream::new_session(
        remote_description,
        socket.into_std()?,
        ep.advertised,
        ep.remote,
        1800,
    )
    .await
}

pub(super) async fn prove(
    stream: &mut WebRTCStream,
    host: bool,
    controller: &[u8; 32],
    responder: &[u8; 32],
) -> ResultType<()> {
    stream.set_max_packet_length(32);
    stream.wait_connected(0).await?;
    stream.check_session_pair().await?;
    let local = stream.local_dtls_fingerprint().await?;
    let remote = stream.remote_dtls_fingerprint().await?;
    let (offer, answer) = if host {
        (local, remote)
    } else {
        (remote, local)
    };
    let binding = Sha256::new()
        .chain_update(b"RustDesk/session/webrtc/v1\0")
        .chain_update(controller)
        .chain_update(responder)
        .chain_update(offer)
        .chain_update(answer);
    let proof = |role: bool| binding.clone().chain_update([u8::from(role)]).finalize();
    stream.send_raw(proof(host).to_vec()).await?;
    let got = stream
        .next()
        .await
        .context("Missing session WebRTC proof")??;
    ensure!(
        memcmp(&got, &proof(!host)),
        "Session WebRTC binding mismatch"
    );
    stream.set_key(secretbox::Key(binding.finalize().into()));
    stream.set_max_packet_length(usize::MAX);
    Ok(())
}
