//! Upgrade a verified relay once, after authorization and before the first PeerInfo.
//! Only the host decides. Until READY the controller may abandon its new socket;
//! after READY it must receive a decision or reconnect, never guess the route.
mod network;
mod policy;

pub(crate) use network::{route, transport_rtt_ms};

use base::{
    config::keys,
    message_proto::{lan_route::Stage, message, LanRoute, LoginRequest, Message},
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    bytes::Bytes,
    config::{self, Config, LocalConfig},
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
    matches!(peer, Stream::Tcp(_)) && peer.is_secured() && policy::permitted()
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
        .ok_or_else(|| anyhow!("Relay closed during LAN negotiation"))??;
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
        // TCP authenticated both endpoints and carried both fresh nonces. Prove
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
        log::info!("Authenticated LAN/WebRTC committed; relay released");
    }
}

pub(crate) struct Controller {
    root: sign::PublicKey,
    nonce: Bytes,
}

impl Controller {
    pub fn new(peer: &Stream, key: &str, allowed: bool) -> Option<Self> {
        if !allowed
            || !eligible(peer)
            || key == config::RS_PUB_KEY
            || LocalConfig::get_option(keys::OPTION_ENABLE_WEBRTC) == "N"
        {
            return None;
        }
        Some(Self {
            root: crate::get_rs_pk(key)?,
            nonce: rand::random::<[u8; 32]>().to_vec().into(),
        })
    }

    pub fn challenge(&self) -> Bytes {
        self.nonce.clone()
    }

    pub async fn answer(self, peer: &mut Stream, offer: LanRoute) -> ResultType<bool> {
        let deadline = Instant::now() + PROBE;
        if !eligible(peer)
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
        {
            send(peer, stage(Stage::ABORT)).await?;
            return Ok(false);
        }
        send(peer, stage(Stage::READY)).await?;
        let decision = timeout(DECISION, receive(peer)).await??;
        match decision.union {
            Some(message::Union::LanRoute(msg)) if msg.stage.enum_value() == Ok(Stage::COMMIT) => {
                lan.commit(peer, config::CONNECT_TIMEOUT);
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
        // Framed TCP keeps any partial message in its read buffer on timeout.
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

// False means the peer explicitly closed, not a failed probe. The host must
// revoke the reconnect session before sending any LoginResponse in that case.
#[cfg(not(target_os = "ios"))]
pub(crate) async fn upgrade(
    peer: &mut Stream,
    server: &str,
    login: &LoginRequest,
    last_delay: &mut Option<Instant>,
    deferred: &mut Option<Message>,
    send_timeout: u64,
) -> ResultType<bool> {
    let client = &login.lan_challenge;
    if client.len() != 32
        || !eligible(peer)
        || Config::get_option(keys::OPTION_WHITELIST)
            .split(',')
            .any(|entry| !entry.trim().is_empty())
    {
        return Ok(true);
    }
    let Some(root) = policy::root().await else {
        return Ok(true);
    };
    let nonce = rand::random::<[u8; 32]>();
    let Ok(Ok(grant)) = timeout(
        Duration::from_millis(700),
        policy::request(server, &root, client, &nonce),
    )
    .await
    else {
        log::trace!("LAN policy unavailable or denied; keeping relay");
        return Ok(true);
    };
    let deadline = Instant::now() + PROBE;
    let Ok(Ok((mut lan, endpoint))) = timeout_at(deadline, Candidate::open("")).await else {
        return Ok(true);
    };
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
        {
            send(peer, stage(Stage::COMMIT)).await?;
            lan.commit(peer, send_timeout);
            *last_delay = None;
            return Ok(true);
        }
    }
    if deferred
        .as_ref()
        .is_some_and(|m| m.misc().has_close_reason())
    {
        return Ok(false);
    }
    log::trace!("LAN probe declined or unreachable; keeping relay");
    send(peer, stage(Stage::ABORT)).await?;
    Ok(true)
}
