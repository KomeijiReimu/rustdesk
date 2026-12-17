//! Upgrade a verified connection once, after authorization and before the first PeerInfo.
//! Only the host decides. Until READY the controller may abandon its new socket;
//! after READY it must receive a decision or reconnect, never guess the route.
mod network;
mod policy;

pub(crate) use network::{route, transport_rtt_ms};

use crate::client::wan_route;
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
    timeout(PROBE, peer.send(&msg)).await??;
    Ok(())
}

async fn receive(peer: &mut Stream) -> ResultType<Message> {
    let bytes = peer
        .next()
        .await
        .ok_or_else(|| anyhow!("Connection closed during LAN negotiation"))??;
    Ok(Message::parse_from_bytes(&bytes)?)
}

// A losing or cancelled offer must close its pc on the runtime that owns it.
struct Candidate {
    channel: WebRTCStream,
    committed: bool,
}

impl Drop for Candidate {
    fn drop(&mut self) {
        if !self.committed {
            self.channel.close_detached();
        }
    }
}

impl Candidate {
    async fn open(remote: &str) -> ResultType<(Self, String)> {
        let ips = spawn_blocking(network::interfaces).await?;
        let candidate = Self {
            channel: WebRTCStream::new_lan(remote, ips, PROBE.as_millis() as u64).await?,
            committed: false,
        };
        let endpoint = candidate.channel.lan_endpoint().await?;
        Ok((candidate, endpoint))
    }

    async fn prove(
        &mut self,
        host: bool,
        controller_nonce: &[u8],
        host_nonce: &[u8],
    ) -> ResultType<()> {
        let conn = &mut self.channel;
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
        *peer = Stream::WebRTC(self.channel.clone());
        self.committed = true;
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
    pub fn new(peer: &Stream, key: &str, allowed: bool, server: &str) -> Option<Self> {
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

    pub async fn answer(self, peer: &mut Stream, offer: LanRoute) -> ResultType<bool> {
        let deadline = Instant::now() + PROBE;
        if !eligible(peer)
            || !self.scope.allowed()
            || offer.stage.enum_value() != Ok(Stage::OFFER)
            || offer.endpoint.is_empty()
            || policy::verify(&self.root, &self.nonce, &offer.host_challenge, &offer.grant).is_err()
        {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(false);
        }
        let Ok(Ok((mut lan, endpoint))) =
            timeout_at(deadline, Candidate::open(&offer.endpoint)).await
        else {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(false);
        };
        if !self.scope.allowed() || !policy::permitted() {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(false);
        }
        send(
            peer,
            LanRoute {
                endpoint,
                ..stage(Stage::ANSWER)
            },
        )
        .await?;
        if !matches!(
            timeout_at(
                deadline,
                lan.prove(false, &self.nonce, &offer.host_challenge)
            )
            .await,
            Ok(Ok(()))
        ) || !policy::permitted()
            || !self.scope.allowed()
        {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(false);
        }
        send(peer, stage(Stage::READY)).await?;
        let decision = timeout(DECISION, receive(peer)).await??;
        match decision.union {
            Some(message::Union::LanRoute(msg)) if msg.stage.enum_value() == Ok(Stage::COMMIT) => {
                let needs_ack = network::tcp_socket(peer).is_none();
                lan.commit(peer, config::CONNECT_TIMEOUT);
                if needs_ack {
                    send(peer, stage(Stage::COMMIT)).await?;
                }
                Ok(true)
            }
            Some(message::Union::LanRoute(msg)) if msg.stage.enum_value() == Ok(Stage::ABORT) => {
                Ok(false)
            }
            _ => Err(anyhow!("Missing LAN route decision; reconnecting")),
        }
    }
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

#[cfg(not(target_os = "ios"))]
pub(crate) enum Upgrade {
    Existing,
    Committed,
    Closed,
}

// A declined probe can keep an existing WebRTC connection. Only COMMIT
// enables the LAN receipt window; stream type alone cannot distinguish it.
#[cfg(not(target_os = "ios"))]
pub(crate) async fn upgrade(
    peer: &mut Stream,
    scope: &Scope,
    login: &LoginRequest,
    last_delay: &mut Option<Instant>,
    deferred: &mut Option<Message>,
    send_timeout: u64,
) -> ResultType<Upgrade> {
    let client = &login.lan_challenge;
    if client.len() != 32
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
            ..stage(Stage::OFFER)
        },
    )
    .await?;
    if let Some(answer) = read_stage(peer, Stage::ANSWER, deadline, last_delay, deferred).await? {
        let check = async {
            lan.channel.set_lan_answer(&answer.endpoint).await?;
            lan.prove(true, client, &nonce).await
        };
        if matches!(timeout_at(deadline, check).await, Ok(Ok(())))
            && read_stage(peer, Stage::READY, deadline, last_delay, deferred)
                .await?
                .is_some()
            && policy::permitted()
            && scope.allowed()
        {
            send(peer, stage(Stage::COMMIT)).await?;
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
    if deferred
        .as_ref()
        .is_some_and(|m| m.misc().has_close_reason())
    {
        return Ok(Upgrade::Closed);
    }
    log::trace!("LAN probe declined or unreachable; keeping current route");
    send(peer, stage(Stage::ABORT)).await?;
    Ok(Upgrade::Existing)
}
