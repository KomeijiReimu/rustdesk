use super::{pair, receive, wan_route, Pair, MAX_CANDIDATES, MAX_CANDIDATE_BYTES};
use crate::{client::routes::Kind as RouteKind, kcp_stream::KcpStream};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    bail,
    config::{Config, CONNECT_TIMEOUT},
    futures::future::{select_ok, BoxFuture, FutureExt},
    rendezvous_proto::{
        rendezvous_message::Union, secure_signal::Kind, IceCandidate, PunchHoleRequest,
        PunchHoleSent, RendezvousMessage, SecureSignal,
    },
    secure_signal::{public_ip, KCP4, KCP6, WEBRTC},
    tokio::{
        self,
        sync::{mpsc, oneshot},
    },
    webrtc::WebRTCStream,
    AddrMangle, ResultType, Stream,
};
use std::{
    io::{Error, ErrorKind},
    net::SocketAddr,
    sync::Arc,
};

pub(crate) struct Direct {
    pub stream: Stream,
    pub address: SocketAddr,
    pub signed_id: Vec<u8>,
    pub kcp: Option<KcpStream>,
    pub name: &'static str,
    pub family: u32,
}

type Outbox = mpsc::UnboundedSender<RendezvousMessage>;
type Candidate = (Stream, Option<KcpStream>, u32);
const SELECTED: &[u8] = b"RustDesk/direct/v2";

// The controller alone selects. A responder that wins its local race first
// must not send a SignedId, or discard a different path the controller chose.
async fn candidate(mut path: Candidate, host: bool) -> ResultType<Candidate> {
    if host {
        path.0.set_max_packet_length(SELECTED.len());
        let selected = path.0.next().await.context("Direct transport closed")??;
        ensure!(selected.as_ref() == SELECTED, "Invalid direct selection");
        path.0.set_max_packet_length(usize::MAX);
    }
    Ok(path)
}

pub(crate) async fn connect<T: Send + Sync + 'static>(
    server: &str,
    key: &str,
    target: &str,
    ticket: &[u8],
    slot: T,
) -> ResultType<Direct> {
    let slot = Arc::new(slot);
    let Pair {
        mut socket,
        address,
        grant,
    } = pair(server, key, target, ticket).await?;
    let mask = grant.transports;
    let host = target.is_empty();
    ensure!(
        wan_route::transports(server) & mask == mask,
        "Direct authorization withdrawn"
    );
    let (tx, mut outgoing) = mpsc::unbounded_channel();
    let (rtc_tx, rtc_rx) = mpsc::unbounded_channel();
    let mut attempts: Vec<BoxFuture<'_, ResultType<Candidate>>> = Vec::new();
    if mask & WEBRTC != 0 {
        let rtc = web_rtc(
            server,
            target,
            address,
            &grant.signed_id,
            tx.clone(),
            rtc_rx,
            slot.clone(),
        );
        attempts.push(async move { candidate((rtc.await?, None, WEBRTC), host).await }.boxed());
    }
    let mut endpoints = [None, None];
    for (channel, family) in endpoints.iter_mut().zip([KCP4, KCP6]) {
        if mask & family == 0 {
            continue;
        }
        let (sender, receiver) = oneshot::channel();
        *channel = Some(sender);
        let out = tx.clone();
        let secret = &grant.pair_secret;
        attempts.push(
            async move {
                let public_stun = wan_route::public_stun_v1(server, family)?;
                let (socket, local) = super::kcp::discover(family, public_stun).await?;
                let mut msg = RendezvousMessage::new();
                msg.set_secure_signal(SecureSignal {
                    kind: Kind::KCP_ENDPOINT.into(),
                    endpoint: local.to_string(),
                    ..Default::default()
                });
                out.send(msg).map_err(|_| anyhow!("KCP signaling closed"))?;
                let remote = receiver.await?;
                RouteKind::method(family).pending();
                let result = super::kcp::establish(socket, local, remote, secret, host).await;
                RouteKind::method(family).outcome(result.is_ok());
                let (guard, stream) = result?;
                candidate((stream, Some(guard), family), host).await
            }
            .boxed(),
        );
    }
    drop(tx);
    // Exactly one owner serializes all writes and advances the encrypted TCP nonce.
    let bridge = async move {
        let mut remaining = 1 + MAX_CANDIDATES;
        loop {
            tokio::select! {
                Some(msg) = outgoing.recv() => socket.send(&msg).await?,
                input = receive(&mut socket) => match input {
                    Err(error) => break Err(error),
                    Ok(Union::SecureSignal(mut signal)) => {
                        let text = std::mem::take(&mut signal.endpoint);
                        let addr: SocketAddr = text.parse()?;
                        let expected = SecureSignal { kind: Kind::KCP_ENDPOINT.into(), ..Default::default() };
                        ensure!(signal == expected && text == addr.to_string() && addr.port() >= 1024
                            && public_ip(addr.ip()) && addr == SocketAddr::new(addr.ip(), addr.port())
                            && (addr.is_ipv6() || addr.ip() == address.ip()), "Invalid direct endpoint");
                        let sender = endpoints[usize::from(addr.is_ipv6())].take().context("Unexpected KCP endpoint")?;
                        if sender.send(addr).is_err() {
                            hbb_common::log::trace!("KCP discovery already ended");
                        }
                    }
                    Ok(msg) => {
                        ensure!(mask & WEBRTC != 0 && remaining != 0, "Unexpected WebRTC signaling");
                        remaining -= 1;
                        if rtc_tx.send(msg).is_err() {
                            hbb_common::log::trace!("WebRTC attempt already ended");
                        }
                    }
                }
            }
        }
    };
    let race = select_ok(attempts);
    tokio::pin!(race);
    let ((mut stream, kcp, family), losers) = tokio::select! {
        winner = &mut race => winner?,
        result = bridge => {
            let result: ResultType<()> = result;
            // The faster controller can close signaling before SELECTED arrives.
            if let Err(e) = result {
                if !matches!(e.downcast_ref::<Error>().map(Error::kind),
                    Some(ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)) {
                    return Err(e);
                }
            }
            race.await?
        }
    };
    drop(losers);
    ensure!(
        wan_route::transports(server) & family != 0,
        "Direct authorization withdrawn"
    );
    if !host {
        stream.send_bytes(SELECTED.into()).await?;
    }
    let name = match family {
        KCP6 => "IPv6",
        KCP4 => "UDP",
        _ => "WebRTC",
    };
    Ok(Direct {
        stream,
        address,
        signed_id: grant.signed_id.to_vec(),
        kcp,
        family,
        name,
    })
}

struct Pending<T: Send + 'static>(WebRTCStream, Option<T>);
impl<T: Send + 'static> Drop for Pending<T> {
    fn drop(&mut self) {
        if let Some(slot) = self.1.take() {
            self.0.close_detached_with(slot);
        }
    }
}

async fn web_rtc<T: Send + 'static>(
    server: &str,
    target: &str,
    peer_addr: SocketAddr,
    signed_id: &[u8],
    out: Outbox,
    mut incoming: mpsc::UnboundedReceiver<Union>,
    slot: T,
) -> ResultType<Stream> {
    let host = target.is_empty();
    let offer = if host {
        let Some(Union::PunchHole(offer)) = incoming.recv().await else {
            bail!("Expected direct offer")
        };
        ensure!(
            !offer.force_relay
                && AddrMangle::decode(&offer.socket_addr) == peer_addr
                && (1..=4096).contains(&offer.webrtc_sdp_offer.len()),
            "Invalid direct offer"
        );
        WebRTCStream::validate_wan_endpoint(&offer.webrtc_sdp_offer, true)?;
        offer.webrtc_sdp_offer
    } else {
        String::new()
    };
    let public_stun = wan_route::public_stun_v1(server, WEBRTC)?;
    let channel = WebRTCStream::new_dedicated(&offer, CONNECT_TIMEOUT, public_stun).await?;
    let mut pending = Pending(channel.clone(), Some(slot));
    let mut ice = channel.take_local_ice_rx().context("Missing local ICE")?;
    let mut msg = RendezvousMessage::new();
    if host {
        msg.set_punch_hole_sent(PunchHoleSent {
            id: Config::get_id(),
            webrtc_sdp_answer: channel.local_endpoint().into(),
            ..Default::default()
        });
    } else {
        msg.set_punch_hole_request(PunchHoleRequest {
            id: target.into(),
            webrtc_sdp_offer: channel.local_endpoint().into(),
            ..Default::default()
        });
    }
    out.send(msg).map_err(|_| anyhow!("SDP signaling closed"))?;
    if !host {
        let Some(Union::PunchHoleResponse(answer)) = incoming.recv().await else {
            bail!("Expected direct answer")
        };
        ensure!(
            answer.pk.as_ref() == signed_id
                && AddrMangle::decode(&answer.socket_addr) == peer_addr
                && (1..=4096).contains(&answer.webrtc_sdp_answer.len()),
            "Invalid direct answer"
        );
        WebRTCStream::validate_wan_endpoint(&answer.webrtc_sdp_answer, false)?;
        channel
            .set_remote_endpoint(&answer.webrtc_sdp_answer)
            .await?;
    }
    let session = channel.session_key();
    ensure!(!session.is_empty(), "Missing ICE session");
    let mut waiter = channel.clone();
    RouteKind::DirectWebrtc.pending();
    let connected = waiter.wait_connected(CONNECT_TIMEOUT).inspect(|result| {
        if result.is_err() {
            RouteKind::DirectWebrtc.outcome(false);
        }
    });
    tokio::pin!(connected);
    let mut sent = 0;
    loop {
        tokio::select! {
            result = &mut connected => { result?; break; }
            Some(raw) = ice.recv() => {
                sent += 1;
                ensure!(sent <= MAX_CANDIDATES && (1..=MAX_CANDIDATE_BYTES).contains(&raw.len()), "Invalid local ICE candidate");
                let Some(candidate) = WebRTCStream::wan_candidate(&raw)? else { continue };
                let mut msg = RendezvousMessage::new();
                msg.set_ice_candidate(IceCandidate {
                    session_key: session.into(), candidate, ..Default::default()
                });
                if out.send(msg).is_err() { connected.await?; break; }
            }
            input = incoming.recv() => {
                let Some(input) = input else { connected.await?; break };
                let Union::IceCandidate(remote) = input else { bail!("Expected ICE candidate") };
                ensure!(remote.session_key == session && remote.id.is_empty() && remote.socket_addr.is_empty()
                    && (1..=MAX_CANDIDATE_BYTES).contains(&remote.candidate.len()), "Invalid remote ICE candidate");
                let candidate = WebRTCStream::wan_candidate(&remote.candidate)?.context("Non-public WAN candidate")?;
                channel.add_remote_ice_candidate(&candidate).await.map_err(|_| anyhow!("Rejected remote ICE candidate"))?;
            }
        }
    }
    channel.check_wan_pair().await?;
    RouteKind::DirectWebrtc.outcome(true);
    pending.1.take();
    Ok(Stream::WebRTC(channel))
}
