use crate::kcp_stream::KcpStream;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    bail,
    secure_signal::{public_ip, KCP4, KCP6, VERSION},
    sodiumoxide::{crypto::auth, randombytes},
    timeout,
    tokio::net::{lookup_host, UdpSocket},
    webrtc::WebRTCStream,
    ResultType, Stream,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use stunclient::StunClient;

const DISCOVERY_MS: u64 = 1_400;
const NONCE_LEN: usize = 32;

fn candidate(addr: SocketAddr) -> bool {
    addr.port() >= 1024 && public_ip(addr.ip()) && addr == SocketAddr::new(addr.ip(), addr.port())
}

pub(crate) async fn discover(
    family: u32,
    public_stun_v1: bool,
) -> ResultType<(Arc<UdpSocket>, SocketAddr)> {
    timeout(DISCOVERY_MS, async {
        match family {
            KCP4 => {
                let servers = WebRTCStream::wan_stun_servers(public_stun_v1);
                ensure!(!servers.is_empty(), "No configured WAN STUN server");
                let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
                // STUN responses share the punch socket's receive queue. Query serially
                // so a concurrent reader cannot consume another transaction's response.
                let attempts = servers.len().min(3);
                let mut last = anyhow!("WAN STUN timed out");
                for server in servers.into_iter().take(attempts) {
                    let query = async {
                        let target = lookup_host(server)
                            .await?
                            .find(|a| a.is_ipv4() && candidate(*a))
                            .context("No public IPv4 STUN endpoint")?;
                        let mapped = StunClient::new(target)
                            .query_external_address_async(&socket)
                            .await?;
                        ensure!(mapped.is_ipv4() && candidate(mapped), "Invalid STUN mapping");
                        Ok(mapped)
                    };
                    match timeout(DISCOVERY_MS / attempts as u64, query).await {
                        Ok(Ok(addr)) => return Ok((socket, addr)),
                        Ok(Err(err)) => last = err,
                        Err(err) => last = err.into(),
                    }
                }
                Err(last)
            }
            KCP6 => {
                // As in common::test_bind_ipv6, connect selects a route without sending.
                // Keep the actual punch socket wildcard-bound for the peer's route.
                let probe = UdpSocket::bind("[::]:0").await?;
                probe.connect("[2001:4860:4860::8888]:53").await?;
                let socket = Arc::new(UdpSocket::bind("[::]:0").await?);
                let addr = SocketAddr::new(probe.local_addr()?.ip(), socket.local_addr()?.port());
                ensure!(candidate(addr), "No public IPv6 route");
                Ok((socket, addr))
            }
            _ => bail!("Invalid WAN KCP family"),
        }
    })
    .await?
}

pub(crate) async fn establish(
    socket: Arc<UdpSocket>,
    advertised: SocketAddr,
    remote: SocketAddr,
    secret: &[u8],
    host: bool,
) -> ResultType<(KcpStream, Stream)> {
    let key = auth::Key::from_slice(secret).context("Invalid WAN KCP secret length")?;
    let local = socket.local_addr()?;
    ensure!(
        candidate(advertised)
            && candidate(remote)
            && local.ip().is_unspecified()
            && local.is_ipv4() == advertised.is_ipv4()
            && advertised.is_ipv4() == remote.is_ipv4(),
        "Invalid WAN KCP endpoints"
    );
    socket.connect(remote).await?;
    let family = if remote.is_ipv6() {
        ensure!(socket.local_addr()? == advertised, "IPv6 source changed");
        KCP6
    } else {
        KCP4
    };
    let initial = crate::punch_udp(socket.clone(), host).await?;
    let limit = Duration::from_secs(3);
    let (guard, mut stream) = if host {
        KcpStream::accept(socket, limit, initial).await?
    } else {
        KcpStream::connect(socket, limit).await?
    };

    // Both send first. The MAC always covers controller nonce then host nonce;
    // the final byte identifies the prover, so our own tag cannot be reflected.
    stream.set_max_packet_length(NONCE_LEN);
    timeout(3_000, async {
        let mut nonce = [0; NONCE_LEN];
        randombytes::randombytes_into(&mut nonce);
        stream.send_bytes(nonce.to_vec().into()).await?;
        let peer = stream.next().await.context("Missing WAN KCP nonce")??;
        ensure!(peer.len() == NONCE_LEN, "Invalid WAN KCP nonce");
        let mut transcript = b"RustDesk/secure-signal/kcp\0".to_vec();
        transcript.extend_from_slice(&VERSION.to_be_bytes());
        transcript.extend_from_slice(&family.to_be_bytes());
        transcript.extend_from_slice(if host { &peer } else { &nonce });
        transcript.extend_from_slice(if host { &nonce } else { &peer });
        transcript.push(u8::from(host));
        let tag = auth::authenticate(&transcript, &key);
        stream.send_bytes(tag.0.to_vec().into()).await?;
        let reply = stream.next().await.context("Missing WAN KCP proof")??;
        let reply = auth::Tag::from_slice(&reply).context("Invalid WAN KCP proof length")?;
        transcript.pop();
        transcript.push(u8::from(!host));
        ensure!(
            auth::verify(&reply, &transcript, &key),
            "Invalid WAN KCP proof"
        );
        Ok::<_, hbb_common::anyhow::Error>(())
    })
    .await??;
    stream.set_max_packet_length(usize::MAX);
    Ok((guard, stream))
}
