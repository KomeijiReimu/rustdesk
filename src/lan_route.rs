//! Compare paths before the first PeerInfo. A negotiated live route additionally
//! keeps the authenticated relay for the lifetime of the desktop session.
//! Only the host decides. Until READY the controller may abandon its new socket;
//! after READY it must receive a decision or reconnect, never guess the route.
mod network;
mod policy;
mod reprobe;
pub(crate) mod live;
pub(crate) mod quality;

pub(crate) use network::{label, route, transport_rtt_ms};
#[cfg(any(feature = "flutter", target_os = "android", target_os = "ios"))]
pub(crate) use network::lan_ip_addrs;

use crate::client::{routes::Kind, wan_route};
use base::{
    config::keys,
    message_proto::{lan_route::Stage, message, LanRoute, LoginRequest, Message},
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    bytes::Bytes,
    config::{self, Config},
    log,
    protobuf::Message as _,
    rand,
    sha2::{Digest, Sha256},
    sodiumoxide::crypto::{secretbox, sign},
    tokio::{
        task::spawn_blocking,
        time::{timeout, timeout_at, Duration, Instant},
    },
    webrtc::WebRTCStream,
    ResultType, Stream,
};

const PROBE: Duration = Duration::from_millis(1800);
const DECISION: Duration = Duration::from_secs(5);
const SAMPLE_FRAME: usize = 16 * 1024 + 64; // Protobuf envelope and TCP authentication tag.

fn eligible(peer: &Stream) -> bool {
    (matches!(peer, Stream::Tcp(_)) || matches!(peer, Stream::WebRTC(s) if s.is_dedicated()))
        && peer.is_secured()
        && policy::permitted()
}

fn stage(stage: Stage) -> LanRoute {
    LanRoute {
        stage: stage.into(),
        ..Default::default()
    }
}

// Encrypted TCP advances its nonce *before* the write. Any failed/ambiguous
// write is terminal for this stream, even an ABORT. Never retry on that nonce.
async fn send(peer: &mut Stream, route: LanRoute) -> ResultType<()> {
    let mut msg = Message::new();
    msg.set_lan_route(route);
    timeout(PROBE, send_control(peer, &msg)).await??;
    Ok(())
}

pub(crate) async fn send_control(peer: &mut Stream, msg: &Message) -> ResultType<()> {
    if !peer.is_webrtc() {
        return peer.send(msg).await;
    }
    // Serialize separately: only a failed data-channel write is a transport loss.
    let bytes = msg.write_to_bytes()?;
    peer.send_raw(bytes).await.map_err(|err| {
        if err.is::<std::io::Error>() {
            err
        } else {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, err).into()
        }
    })
}

#[derive(Debug)]
pub(crate) struct PeerClosed(pub String);

impl std::fmt::Display for PeerClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Peer close")
    }
}

impl std::error::Error for PeerClosed {}

pub(crate) async fn receive(peer: &mut Stream) -> ResultType<Message> {
    let bytes = peer
        .next()
        .await
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Connection closed during route negotiation"))??;
    let msg = Message::parse_from_bytes(&bytes)?;
    if msg.misc().has_close_reason() {
        return Err(PeerClosed(msg.misc().close_reason().to_owned()).into());
    }
    Ok(msg)
}

// Stream owns the peer connection. Wrapping a clone for measurement would
// close the winning channel when the temporary Stream goes out of scope.
struct Candidate {
    channel: Stream,
}

impl Candidate {
    async fn open(remote: &str) -> ResultType<(Self, String)> {
        let ips = spawn_blocking(network::interfaces).await?;
        let mut candidate = Self {
            channel: Stream::WebRTC(WebRTCStream::new_lan(remote, ips, PROBE.as_millis() as u64).await?),
        };
        let endpoint = candidate.webrtc()?.lan_endpoint().await?;
        Ok((candidate, endpoint))
    }

    fn webrtc(&mut self) -> ResultType<&mut WebRTCStream> {
        match &mut self.channel {
            Stream::WebRTC(conn) => Ok(conn),
            _ => Err(anyhow!("Invalid LAN candidate")),
        }
    }

    async fn prove(
        &mut self,
        host: bool,
        controller_nonce: &[u8],
        host_nonce: &[u8],
    ) -> ResultType<()> {
        let conn = self.webrtc()?;
        conn.set_max_packet_length(32);
        conn.wait_connected(0).await?;
        conn.lan_pair().await?;
        let local = conn.local_dtls_fingerprint().await?;
        let remote = conn.remote_dtls_fingerprint().await?;
        let (offer, answer) = if host {
            (local, remote)
        } else {
            (remote, local)
        };
        // The authenticated connection carried both fresh nonces. Prove
        // receipt in each direction on the corresponding DTLS channel itself.
        let binding = Sha256::new()
            .chain_update(b"RustDesk/LAN/channel/v1\0")
            .chain_update(controller_nonce)
            .chain_update(host_nonce)
            .chain_update(offer)
            .chain_update(answer);
        let proof = |role: bool| binding.clone().chain_update([role as u8]).finalize();
        conn.send_raw(proof(host).to_vec()).await?;
        let got = conn
            .next()
            .await
            .ok_or_else(|| anyhow!("LAN channel closed"))??;
        ensure!(got[..] == proof(!host)[..], "LAN channel binding mismatch");
        // For WebRTC this marks the peer verified; DTLS retains its own traffic keys.
        conn.set_key(secretbox::Key(binding.finalize().into()));
        conn.set_max_packet_length(usize::MAX);
        Ok(())
    }

    fn commit(mut self, peer: &mut Stream, send_timeout: u64) {
        self.channel.set_send_timeout(send_timeout);
        *peer = self.channel;
        log::info!("Authenticated LAN/WebRTC committed; previous transport released");
    }
}

// A pending login can outlive its approval. Removing the server from the
// approvals list must not turn that login into a legacy LAN attempt.
#[derive(Clone)]
pub struct Scope {
    pub(crate) server: String,
    enrolled: bool,
}

impl Scope {
    pub(crate) fn new(server: &str) -> Self {
        Self {
            server: server.into(),
            enrolled: wan_route::protected(server),
        }
    }

    fn allowed(&self) -> bool {
        (!self.enrolled && !wan_route::protected(&self.server)) || wan_route::allowed(&self.server)
    }
}

pub(crate) struct Controller {
    root: sign::PublicKey,
    nonce: Bytes,
    scope: Scope,
}

impl Controller {
    pub fn new(
        peer: &Stream,
        key: &str,
        allowed: bool,
        server: &str,
    ) -> Option<Self> {
        if !allowed || !eligible(peer) || key == config::RS_PUB_KEY {
            return None;
        }
        Some(Self {
            root: crate::get_rs_pk(key)?,
            nonce: rand::random::<[u8; 32]>().to_vec().into(),
            scope: Scope::new(server),
        })
    }

    pub fn challenge(&self) -> Bytes {
        self.nonce.clone()
    }

    pub async fn answer(self, peer: &mut Stream, offer: LanRoute, retain: bool) -> ResultType<Upgrade> {
        let deadline = Instant::now() + PROBE;
        if !eligible(peer)
            || !self.scope.allowed()
            || offer.stage.enum_value() != Ok(Stage::OFFER)
            || !offer.compare
            || (offer.retain_relay && !retain)
            || offer.endpoint.is_empty()
            || policy::verify(&self.root, &self.nonce, &offer.host_challenge, &offer.grant).is_err()
        {
            Kind::LanWebrtc.skipped();
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(Upgrade::Existing);
        }
        Kind::LanWebrtc.pending();
        let Ok(Ok((mut lan, endpoint))) =
            timeout_at(deadline, Candidate::open(&offer.endpoint)).await
        else {
            // Gathering can stop before any peer check, e.g. no eligible interface.
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(Upgrade::Existing);
        };
        if !self.scope.allowed() || !policy::permitted() {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(Upgrade::Existing);
        }
        send(
            peer,
            LanRoute {
                endpoint,
                ..stage(Stage::ANSWER)
            },
        )
        .await?;
        let proven = matches!(
            timeout_at(
                deadline,
                lan.prove(false, &self.nonce, &offer.host_challenge)
            )
            .await,
            Ok(Ok(()))
        );
        Kind::LanWebrtc.outcome(proven);
        if !proven || !policy::permitted() || !self.scope.allowed() {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(Upgrade::Existing);
        }
        send(peer, stage(Stage::READY)).await?;
        peer.set_max_packet_length(SAMPLE_FRAME);
        lan.channel.set_max_packet_length(SAMPLE_FRAME);
        let commit = timeout(DECISION, echo_and_decide(peer, &mut lan.channel)).await??;
        peer.set_max_packet_length(usize::MAX);
        lan.channel.set_max_packet_length(usize::MAX);
        if !commit {
            return Ok(Upgrade::Existing);
        }
        if offer.retain_relay {
            return Ok(Upgrade::Retained(lan.channel));
        }
        ensure!(
            self.scope.allowed() && policy::permitted(),
            "LAN policy changed"
        );
        let needs_ack = network::tcp_socket(peer).is_none();
        lan.commit(peer, config::CONNECT_TIMEOUT);
        if needs_ack {
            send(peer, stage(Stage::COMMIT)).await?;
        }
        Ok(Upgrade::Committed)
    }
}

fn decision(msg: Message, can_commit: bool) -> ResultType<bool> {
    match msg.union {
        Some(message::Union::LanRoute(m)) if m == stage(Stage::ABORT) => Ok(false),
        Some(message::Union::LanRoute(m)) if can_commit && m == stage(Stage::COMMIT) => Ok(true),
        _ => Err(anyhow!("Missing LAN route decision; reconnecting")),
    }
}

fn sample(kind: Stage, sample: Bytes) -> LanRoute {
    LanRoute {
        sample,
        ..stage(kind)
    }
}

pub(crate) async fn echo_samples(stream: &mut Stream) -> ResultType<bool> {
    for size in quality::SIZES {
        let Some(message::Union::LanRoute(probe)) = receive(stream).await?.union else {
            return Err(anyhow!("Missing LAN probe"));
        };
        if probe == stage(Stage::ABORT) {
            return Ok(false);
        }
        ensure!(
            probe.sample.len() == size && probe == sample(Stage::PROBE, probe.sample.clone()),
            "Invalid LAN probe"
        );
        send(stream, sample(Stage::ECHO, probe.sample)).await?;
    }
    Ok(true)
}

async fn echo_and_decide(peer: &mut Stream, candidate: &mut Stream) -> ResultType<bool> {
    // The host can abandon the candidate at any point. Only the original
    // connection carries decisions, even when the candidate's last write fails.
    let complete = hbb_common::tokio::select! {
        biased;
        result = echo_samples(candidate) => matches!(result, Ok(true)),
        msg = receive(peer) => return decision(msg?, false),
    };
    if complete && !echo_samples(peer).await? {
        return Ok(false);
    }
    decision(receive(peer).await?, complete)
}

#[cfg(not(target_os = "ios"))]
pub(crate) async fn measure(stream: &mut Stream, deadline: Instant) -> ResultType<Option<quality::Samples>> {
    measure_series(stream, deadline, false).await
}

#[cfg(not(target_os = "ios"))]
async fn measure_series(
    stream: &mut Stream,
    deadline: Instant,
    limit_writes: bool,
) -> ResultType<Option<quality::Samples>> {
    use rand::RngCore;

    let mut times = [Duration::ZERO; quality::SIZES.len()];
    for (time, size) in times.iter_mut().zip(quality::SIZES) {
        let mut payload = vec![0; size];
        rand::thread_rng().fill_bytes(&mut payload);
        let payload = Bytes::from(payload);
        let start = Instant::now();
        if start >= deadline {
            return Ok(None);
        }
        let write = send(stream, sample(Stage::PROBE, payload.clone()));
        if limit_writes {
            // Unlike a missing echo, an interrupted write makes the stream unusable.
            timeout_at(deadline, write).await??;
        } else {
            write.await?;
        }
        // Only one echo can be outstanding. Framed TCP and WebRTC retain
        // partial reads, and the remote-session loop ignores a late LanRoute.
        let Ok(reply) = timeout_at(deadline, receive(stream)).await else {
            return Ok(None);
        };
        *time = start.elapsed();
        ensure!(
            matches!(reply?.union, Some(message::Union::LanRoute(m)) if m == sample(Stage::ECHO, payload)),
            "Invalid LAN echo"
        );
    }
    Ok((Instant::now() <= deadline).then_some(times))
}

#[cfg(not(target_os = "ios"))]
async fn compare(peer: &mut Stream, lan: &mut Candidate) -> ResultType<bool> {
    // Leave a full COMMIT/ABORT write and network slack inside the READY window.
    let start = Instant::now();
    let cutoff = start + DECISION - PROBE;
    let deadline = (start + Duration::from_millis(700)).min(cutoff);
    let candidate = &mut lan.channel;
    candidate.set_max_packet_length(SAMPLE_FRAME);
    let Ok(Some(new)) = measure_series(candidate, deadline, true).await else {
        return Ok(false);
    };
    candidate.set_max_packet_length(usize::MAX);
    let deadline = (Instant::now() + Duration::from_millis(1600)).min(cutoff);
    peer.set_max_packet_length(SAMPLE_FRAME);
    let current = measure_series(peer, deadline, true).await?;
    peer.set_max_packet_length(usize::MAX);
    Ok(current.is_some_and(|current| quality::prefer_candidate(current, new)))
}

#[cfg(not(target_os = "ios"))]
async fn read_stage(
    peer: &mut Stream,
    expected: Stage,
    deadline: Instant,
    last_delay: &mut Option<Instant>,
    deferred: &mut Option<Message>,
) -> ResultType<Option<LanRoute>> {
    loop {
        // Both transports retain partial messages on a read timeout.
        let Ok(result) = timeout_at(deadline, receive(peer)).await else {
            return Ok(None);
        };
        let msg = result?;
        match msg.union {
            Some(message::Union::LanRoute(reply)) => {
                return Ok((reply.stage.enum_value() == Ok(expected)).then_some(reply))
            }
            Some(message::Union::TestDelay(ref t)) if !t.from_client && last_delay.is_some() => {
                *last_delay = None;
            }
            _ => {
                *deferred = Some(msg);
                return Ok(None);
            }
        }
    }
}

pub(crate) enum Upgrade {
    Existing,
    Committed,
    Retained(Stream),
}

// A declined probe can keep an existing WebRTC connection. Only COMMIT
// enables the LAN receipt window; stream type alone cannot distinguish it.
#[cfg(not(target_os = "ios"))]
pub(crate) async fn upgrade(
    peer: &mut Stream,
    scope: &Scope,
    login: &LoginRequest,
    retain_relay: bool,
    last_delay: &mut Option<Instant>,
    deferred: &mut Option<Message>,
    send_timeout: u64,
) -> ResultType<Upgrade> {
    let client = &login.lan_challenge;
    if client.len() != 32
        || !login.lan_quality
        || !eligible(peer)
        || !scope.allowed()
        || Config::get_option(keys::OPTION_WHITELIST)
            .split(',')
            .any(|entry| !entry.trim().is_empty())
    {
        return Ok(Upgrade::Existing);
    }
    let Some(root) = policy::root().await else {
        return Ok(Upgrade::Existing);
    };
    let nonce = rand::random::<[u8; 32]>();
    let Ok(Ok(grant)) = timeout(
        Duration::from_millis(700),
        policy::request(&scope.server, &root, client, &nonce),
    )
    .await
    else {
        log::trace!("LAN policy unavailable or denied; keeping current route");
        return Ok(Upgrade::Existing);
    };
    let deadline = Instant::now() + PROBE;
    let Ok(Ok((mut lan, endpoint))) = timeout_at(deadline, Candidate::open("")).await else {
        return Ok(Upgrade::Existing);
    };
    if !scope.allowed() || !policy::permitted() {
        return Ok(Upgrade::Existing);
    }
    send(
        peer,
        LanRoute {
            endpoint,
            host_challenge: nonce.to_vec().into(),
            grant: grant.into(),
            compare: true,
            retain_relay,
            ..stage(Stage::OFFER)
        },
    )
    .await?;
    if let Some(answer) = read_stage(peer, Stage::ANSWER, deadline, last_delay, deferred).await? {
        let check = async {
            lan.webrtc()?.set_lan_answer(&answer.endpoint).await?;
            lan.prove(true, client, &nonce).await
        };
        if matches!(timeout_at(deadline, check).await, Ok(Ok(())))
            && read_stage(peer, Stage::READY, deadline, last_delay, deferred)
                .await?
                .is_some()
            && policy::permitted()
            && scope.allowed()
            && compare(peer, &mut lan).await?
            && policy::permitted()
            && scope.allowed()
        {
            send(peer, stage(Stage::COMMIT)).await?;
            if retain_relay {
                *last_delay = None;
                return Ok(Upgrade::Retained(lan.channel));
            }
            if network::tcp_socket(peer).is_none() {
                // Dropping the old WebRTC or KCP transport can discard its queued COMMIT.
                // Keep it alive until the peer acknowledges on the proven channel.
                let bytes = timeout(DECISION, lan.channel.next())
                    .await?
                    .ok_or_else(|| anyhow!("LAN closed before COMMIT acknowledgement"))??;
                let mut expected = Message::new();
                expected.set_lan_route(stage(Stage::COMMIT));
                ensure!(Message::parse_from_bytes(&bytes)? == expected, "Missing LAN COMMIT acknowledgement");
            }
            lan.commit(peer, send_timeout);
            *last_delay = None;
            return Ok(Upgrade::Committed);
        }
    }
    log::trace!("LAN probe declined or unreachable; keeping current route");
    send(peer, stage(Stage::ABORT)).await?;
    Ok(Upgrade::Existing)
}

#[cfg(all(test, not(target_os = "ios")))]
pub(crate) mod tests {
    use super::*;
    use hbb_common::tokio::{
        self,
        net::{TcpListener, TcpStream},
    };

    pub(crate) async fn pair() -> ResultType<(Stream, Stream)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut client = Stream::from(TcpStream::connect(addr).await?, addr);
        let (socket, remote) = listener.accept().await?;
        let mut host = Stream::from(socket, remote);
        let key = secretbox::gen_key();
        host.set_key(key.clone());
        client.set_key(key);
        Ok((host, client))
    }

    #[tokio::test]
    async fn prefer_lan_over_slow_relay_but_keep_faster_tcp() -> ResultType<()> {
        for (lan_ms, current_ms, switch) in [(5, 240, true), (50, 1, false)] {
            let (mut host, mut client) = pair().await?;
            let (channel, mut candidate) = pair().await?;
            let mut lan = Candidate { channel };
            let echo = async {
                for (stream, ms) in [(&mut candidate, lan_ms), (&mut client, current_ms)] {
                    for size in quality::SIZES {
                        let mut echo = receive(stream).await?;
                        assert_eq!(echo.lan_route().sample.len(), size);
                        echo.mut_lan_route().stage = Stage::ECHO.into();
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        stream.send(&echo).await?;
                    }
                }
                Ok(())
            };
            let (selected, ()) = timeout(DECISION, async {
                tokio::try_join!(compare(&mut host, &mut lan), echo)
            })
            .await??;
            assert_eq!(selected, switch);
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_abort_is_valid_before_both_series_finish() -> ResultType<()> {
        let (mut host, mut client) = pair().await?;
        let (channel, mut candidate) = pair().await?;
        let mut lan = Candidate { channel };
        assert!(!compare(&mut host, &mut lan).await?);
        send(&mut host, stage(Stage::ABORT)).await?;
        assert!(!timeout(PROBE, echo_and_decide(&mut client, &mut candidate)).await??);
        send(&mut host, stage(Stage::COMMIT)).await?;
        assert!(timeout(PROBE, echo_and_decide(&mut client, &mut candidate))
            .await?
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn both_complete_series_allow_commit_without_leftover_frames() -> ResultType<()> {
        let (mut host, mut client) = pair().await?;
        let (mut new_host, mut new_client) = pair().await?;
        let exchange = async {
            let deadline = Instant::now() + PROBE;
            assert!(measure(&mut new_host, deadline).await?.is_some());
            assert!(measure(&mut host, deadline).await?.is_some());
            send(&mut host, stage(Stage::COMMIT)).await
        };
        let (_, commit) = timeout(DECISION, async {
            tokio::try_join!(exchange, echo_and_decide(&mut client, &mut new_client))
        })
        .await??;
        assert!(commit);
        new_host.send(&Message::new()).await?;
        assert_eq!(timeout(PROBE, receive(&mut new_client)).await??, Message::new());
        Ok(())
    }

    #[tokio::test]
    async fn expired_measurement_leaves_one_framed_echo_and_consumes_abort() -> ResultType<()> {
        let (mut host, mut client) = pair().await?;
        let (channel, mut candidate) = pair().await?;
        let mut lan = Candidate { channel };
        let (selected, complete) = timeout(DECISION, async {
            tokio::try_join!(compare(&mut host, &mut lan), echo_samples(&mut candidate))
        })
        .await??;
        assert!(complete && !selected);
        send(&mut host, stage(Stage::ABORT)).await?;
        assert!(!timeout(PROBE, echo_samples(&mut client)).await??);
        client.send(&Message::new()).await?;
        let echo = timeout(PROBE, receive(&mut host)).await??;
        assert_eq!(echo.lan_route().stage.enum_value(), Ok(Stage::ECHO));
        assert_eq!(timeout(PROBE, receive(&mut host)).await??, Message::new());
        Ok(())
    }

    #[tokio::test]
    async fn wrong_echo_over_the_original_route_is_terminal() -> ResultType<()> {
        let (mut host, mut client) = pair().await?;
        send(
            &mut client,
            sample(Stage::ECHO, Bytes::from_static(b"wrong")),
        )
        .await?;
        assert!(measure(&mut host, Instant::now() + PROBE).await.is_err());
        Ok(())
    }
}
