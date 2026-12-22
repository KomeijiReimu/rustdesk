//! A transport underneath a single admitted remote desktop. Login, authorization,
//! input, video credit, file jobs, privacy and termination stay in their original
//! state machines. No listener, second login or process-wide session registry.
mod meter;
mod router;
mod wire;
#[cfg(all(test, not(target_os = "ios")))]
mod tests;

use super::{policy, reprobe, Scope};
use base::message_proto::{LanRoute, Message};
use hbb_common::{
    anyhow::{anyhow, ensure},
    bytes::Bytes,
    log, protobuf::Message as _, rand,
    sodiumoxide::crypto::{secretbox, sign},
    tcp::{FramedStream, KxTranscript},
    tokio::{self, io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf}, sync::{mpsc, oneshot, watch}, time::{timeout, Duration, Instant}},
    ResultType, Stream,
};
use std::{pin::Pin, sync::{Arc, Mutex}, task::{Context, Poll}};

const SETUP: Duration = Duration::from_secs(5);
const PIPE: usize = 256 * 1024;

#[derive(Clone)]
pub(crate) struct Policy {
    scope: Scope,
    root: sign::PublicKey,
    host: bool,
}

impl Policy {
    pub(crate) fn new(scope: Scope, key: &str, host: bool) -> Option<Self> {
        if key.is_empty() || key == hbb_common::config::RS_PUB_KEY
            || !reprobe::permitted(&scope, host) || crate::is_public(&scope.server)
        {
            return None;
        }
        Some(Self { root: crate::get_rs_pk(key)?, scope, host })
    }

    async fn allows_direct(&self) -> bool {
        reprobe::permitted(&self.scope, self.host) && policy::root().await == Some(self.root)
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    pub direct: bool,
    pub relay_available: bool,
    pub pinned: bool,
    pub state: &'static str,
    pub tcp_rtt_ms: Option<u32>,
}

#[derive(Clone, Copy)]
pub(crate) enum Command { Auto, Relay, Network }

#[derive(Clone)]
pub(crate) struct Link {
    status: watch::Receiver<Status>,
    commands: mpsc::Sender<Command>,
    end: mpsc::Sender<(Bytes, oneshot::Sender<()>)>,
    peer_end: Arc<Mutex<Option<String>>>,
}

impl Link {
    pub fn status(&self) -> Status { *self.status.borrow() }

    pub fn request(&self, action: Command) -> bool {
        self.commands.try_send(action).is_ok()
    }

    pub fn peer_end(&self) -> Option<String> { self.peer_end.lock().unwrap().clone() }

    pub fn ended(&self) -> bool {
        self.commands.is_closed() || self.peer_end.lock().unwrap().is_some()
    }

    pub async fn closed(&self) {
        self.commands.closed().await;
    }

    pub fn interrupt(&self, reason: &str) -> oneshot::Receiver<()> {
        let (done, wait) = oneshot::channel();
        let _ = self.end.try_send((Bytes::copy_from_slice(reason.as_bytes()), done));
        wait
    }
}

// Only the application owns this sender. A UI/status observer may outlive the
// round; it must never keep a router or unacknowledged input alive. Dropping
// the stream interrupts even a completely backpressured read side.
struct Owner(DuplexStream, #[allow(dead_code)] oneshot::Sender<()>);
struct Pipe(DuplexStream, oneshot::Receiver<()>);

impl AsyncRead for Owner {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Owner {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

// The normal application continues to see a secured, framed Stream. The two
// authenticated physical transports carry the *same* opaque inner bytes, split
// into bounded chunks. Only the original encrypted relay carries the fresh
// traffic key. Use the library's directional stream keys, not two independent
// writers on the same cipher and not an unencrypted local TCP listener.
fn application(
    relay: &Stream, host: bool, key: secretbox::Key, controller: &[u8], server: &[u8],
) -> ResultType<(Stream, Pipe)> {
    ensure!(relay.is_secured() && matches!(relay, Stream::Tcp(_)), "Expected a secured relay");
    let (app, io) = tokio::io::duplex(PIPE);
    let (owner, closed) = oneshot::channel();
    let mut stream = Stream::Tcp(FramedStream::from(Owner(app, owner), relay.local_addr()));
    stream.set_negotiated_key(key, !host, &KxTranscript {
        initiator_pk: controller, responder_pk: server, advertised: 1, picked: 1,
    })?;
    // Backpressure is bounded by the router's progress deadline. Cancelling
    // a partial local write and trying the next message would corrupt framing.
    Ok((stream, Pipe(io, closed)))
}

async fn start(
    peer: &mut Stream, policy: Policy, direct: Option<Stream>, key: secretbox::Key,
    controller: &[u8], server: &[u8], pinned: bool,
) -> ResultType<Link> {
    ensure!(direct.as_ref().map_or(true, Stream::is_secured), "Unverified route");
    let direct = if !pinned && policy.allows_direct().await { direct } else { None };
    let (app, io) = application(peer, policy.host, key, controller, server)?;
    let id = server[..16].try_into()?;
    let relay = std::mem::replace(peer, app);
    Ok(router::start(io, id, Some(policy), relay, direct, pinned))
}

fn marker(nonce: &[u8]) -> Message {
    let mut msg = Message::new();
    msg.set_live_route_start(Bytes::copy_from_slice(nonce));
    msg
}

// Both barriers are ordered on the original TCP stream. An earlier login
// retry or TestDelay reply belongs to the application, never to the new codec.
#[cfg(not(target_os = "ios"))]
pub(crate) async fn host(
    peer: &mut Stream, policy: Policy, direct: Option<Stream>,
    pending: &mut std::collections::VecDeque<Message>, pinned: bool,
) -> ResultType<Link> {
    ensure!(policy.host && peer.is_secured() && matches!(peer, Stream::Tcp(_)), "Not a relay");
    timeout(SETUP, async {
        let server = rand::random::<[u8; 32]>();
        peer.send(&marker(&server)).await?;
        let mut budget = 2 * 1024 * 1024usize;
        let controller = loop {
            let msg = super::receive(peer).await?;
            if msg.has_live_route_start() {
                ensure!(msg.live_route_start().len() == 32, "Invalid controller barrier");
                break msg.live_route_start().to_vec();
            }
            ensure!(pending.len() < 128, "Missing controller barrier");
            budget = budget.checked_sub(msg.compute_size() as usize)
                .ok_or_else(|| anyhow!("Route prelude too large"))?;
            pending.push_back(msg);
        };
        // No protobuf (in particular, no LoginRequest, audit or UI structure)
        // contains this key. This is the last record on the old framing.
        let key = secretbox::gen_key();
        peer.send_raw(key.0.to_vec()).await?;
        start(peer, policy, direct, key, &controller, &server, pinned).await
    }).await?
}

pub(crate) async fn controller(
    peer: &mut Stream, policy: Policy, direct: Option<Stream>, server: &[u8], pinned: bool,
) -> ResultType<Link> {
    ensure!(!policy.host && server.len() == 32 && peer.is_secured() && matches!(peer, Stream::Tcp(_)),
        "Invalid live route start");
    timeout(SETUP, async {
        let client = rand::random::<[u8; 32]>();
        peer.send(&marker(&client)).await?;
        let packet = peer.next().await.ok_or_else(|| anyhow!("Relay closed during start"))??;
        let key = secretbox::Key::from_slice(&packet).ok_or_else(|| anyhow!("Invalid route start"))?;
        start(peer, policy, direct, key, &client, server, pinned).await
    }).await?
}
