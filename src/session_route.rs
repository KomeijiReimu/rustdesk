//! Optional direct paths for one authorized desktop. Only its encrypted TCP
//! connection carries the nonces, endpoints, and final route decision.
mod channel;

use crate::{
    client::{routes::Kind, wan_route},
    kcp_stream::KcpStream, lan_route, secure_signal,
};
use base::{
    config::keys,
    message_proto::{
        lan_route::Stage as LanStage, message, session_route::Stage, Message, SessionRoute,
        SessionRouteHello,
    },
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    config::Config,
    futures_util::future::join_all,
    log, rand,
    secure_signal::{public_ip, ALL, KCP4, KCP6, WEBRTC},
    sha2::{Digest, Sha256},
    tokio::{
        self,
        net::UdpSocket,
        time::{timeout, timeout_at, Duration, Instant},
    },
    ResultType, Stream,
};
use std::{net::SocketAddr, sync::Arc};

const DISCOVERY: Duration = Duration::from_millis(3000);
const CONNECT: Duration = Duration::from_millis(2200);
const IO: Duration = Duration::from_secs(6);
const METHODS: [u32; 3] = [KCP4, KCP6, WEBRTC];

pub(crate) struct Attempt {
    server: String,
    key: String,
    identity: Vec<u8>,
    hello: SessionRouteHello,
    host: bool,
}

struct Binding<'a> {
    attempt: &'a Attempt,
    controller: &'a [u8; 32],
    responder: &'a [u8; 32],
    methods: u32,
}

struct Endpoint {
    socket: Arc<UdpSocket>,
    advertised: SocketAddr,
    remote: SocketAddr,
}

struct Candidate {
    method: u32,
    stream: Stream,
    guard: Option<KcpStream>,
}

pub(crate) struct Selected {
    pub name: &'static str,
    pub guard: Option<KcpStream>,
}

fn stage(stage: Stage) -> SessionRoute {
    SessionRoute {
        stage: stage.into(),
        ..Default::default()
    }
}

fn permitted(server: &str, key: &str, host: bool) -> u32 {
    if wan_route::check_root(server, key).is_err()
        || (host
            && Config::get_option(keys::OPTION_WHITELIST)
                .split(',')
                .any(|s| !s.trim().is_empty()))
    {
        return 0;
    }
    wan_route::transports(server)
}

impl Attempt {
    pub(crate) fn new(
        peer: &Stream,
        server: &str,
        key: &str,
        identity: &[u8],
        host: bool,
    ) -> Option<Self> {
        if identity.len() != 32 || !peer.is_secured() || !matches!(peer, Stream::Tcp(_)) {
            return None;
        }
        let transports = permitted(server, key, host);
        if transports == 0 {
            return None;
        }
        let (_, public) = Config::get_existing_key_pair()?;
        if public.len() != 32 || public == identity {
            return None;
        }
        Some(Self {
            server: server.to_owned(),
            key: key.to_owned(),
            identity: identity.to_vec(),
            host,
            hello: SessionRouteHello {
                transports,
                identity: public.into(),
                challenge: rand::random::<[u8; 32]>().to_vec().into(),
                ..Default::default()
            },
        })
    }

    pub(crate) fn hello(&self) -> SessionRouteHello {
        self.hello.clone()
    }

    fn bind<'a>(&'a self, remote: &'a SessionRouteHello) -> Option<Binding<'a>> {
        if remote.identity[..] != self.identity
            || remote.transports & !ALL != 0
            || remote.challenge == self.hello.challenge
            || remote.challenge[..] == [0; 32]
        {
            return None;
        }
        let methods = self.hello.transports
            & remote.transports
            & permitted(&self.server, &self.key, self.host);
        if methods == 0 {
            return None;
        }
        let (a, b) = if self.host {
            (remote, &self.hello)
        } else {
            (&self.hello, remote)
        };
        Some(Binding {
            attempt: self,
            controller: a.challenge.as_ref().try_into().ok()?,
            responder: b.challenge.as_ref().try_into().ok()?,
            methods,
        })
    }
}

impl Binding<'_> {
    fn allowed(&self, method: u32) -> bool {
        self.methods & method != 0
            && permitted(&self.attempt.server, &self.attempt.key, self.attempt.host) & method != 0
    }

    fn ticket(&self, family: u8) -> [u8; 102] {
        let mut ticket = [0; 102];
        ticket[..5].copy_from_slice(b"RDAU1");
        ticket[5] = family;
        let digest = Sha256::new()
            .chain_update(b"RustDesk/session/ticket/v1\0")
            .chain_update([family])
            .chain_update(self.controller)
            .chain_update(self.responder)
            .finalize();
        ticket[6..38].copy_from_slice(&digest);
        let own = &self.attempt.hello.identity[..];
        let remote = &self.attempt.identity[..];
        let (controller, host) = if self.attempt.host {
            (remote, own)
        } else {
            (own, remote)
        };
        ticket[38..70].copy_from_slice(controller);
        ticket[70..].copy_from_slice(host);
        ticket
    }

    async fn discover(&self, family: u8) -> Vec<(u32, Endpoint)> {
        let mask = self.methods & if family == 4 { KCP4 | WEBRTC } else { KCP6 };
        if mask == 0 {
            return vec![];
        }
        let ticket = self.ticket(family);
        let Attempt {
            server, key, host, ..
        } = self.attempt;
        let deadline = Instant::now() + DISCOVERY;
        let admission = secure_signal::admit_session(server, key, *host, &ticket, mask);
        let Ok(Ok((remote, grant, target))) = timeout_at(deadline, admission).await else {
            log::trace!("No session grant for IPv{family}");
            return vec![];
        };
        // Share the discovery budget without discarding a sibling's completed mapping.
        let ticket = &ticket;
        let mappings = METHODS
            .into_iter()
            .filter(|method| grant & method != 0)
            .map(|method| async move {
                let mapping =
                    secure_signal::discover_session(server, key, *host, ticket, method, target);
                let (socket, advertised) = timeout_at(deadline, mapping).await.ok()?.ok()?;
                Some((
                    method,
                    Endpoint {
                        socket,
                        advertised,
                        remote,
                    },
                ))
            });
        join_all(mappings).await.into_iter().flatten().collect()
    }
}

fn ports(endpoints: &[(u32, Endpoint)]) -> SessionRoute {
    let mut route = stage(Stage::PORTS);
    for (method, ep) in endpoints {
        let target = match *method {
            WEBRTC => &mut route.webrtc,
            KCP4 => &mut route.kcp4,
            KCP6 => &mut route.kcp6,
            _ => continue,
        };
        *target = ep.advertised.to_string();
    }
    route
}

fn confirmed_endpoint(observed: SocketAddr, value: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = value.parse().ok()?;
    (addr.ip() == observed.ip()
        && public_ip(addr.ip())
        && addr.port() >= 1024
        && addr == SocketAddr::new(addr.ip(), addr.port())
        && addr.to_string() == value)
        .then_some(addr)
}

async fn send(peer: &mut Stream, route: SessionRoute) -> ResultType<()> {
    let mut msg = Message::new();
    msg.set_session_route(route);
    timeout(IO, peer.send(&msg)).await??;
    Ok(())
}

async fn receive(peer: &mut Stream) -> ResultType<Message> {
    timeout(IO, lan_route::receive(peer)).await?
}

async fn read(peer: &mut Stream, expected: Stage) -> ResultType<SessionRoute> {
    let Some(message::Union::SessionRoute(reply)) = receive(peer).await?.union else {
        return Err(anyhow!("Unexpected session route response"));
    };
    ensure!(
        reply.stage.enum_value() == Ok(expected),
        "Unexpected session route stage"
    );
    Ok(reply)
}

impl Binding<'_> {
    async fn kcp(&self, method: u32, ep: Endpoint) -> Option<Candidate> {
        if !self.allowed(method) {
            Kind::method(method).skipped();
            return None;
        }
        let connect = channel::kcp(ep, self.attempt.host, self.controller, self.responder);
        let result = timeout(CONNECT, connect).await;
        Kind::method(method).outcome(matches!(result, Ok(Ok(_))));
        let (guard, stream) = result.ok()?.ok()?;
        Some(Candidate {
            method,
            stream,
            guard: Some(guard),
        })
    }

    async fn webrtc(
        &self,
        peer: &mut Stream,
        ep: Option<Endpoint>,
    ) -> ResultType<Option<Candidate>> {
        let host = self.attempt.host;
        let description = if host {
            String::new()
        } else {
            read(peer, Stage::DESCRIPTION).await?.endpoint
        };
        let prepare = async {
            let ep = ep?;
            if !self.allowed(WEBRTC) || (!host && !(1..=512).contains(&description.len())) {
                Kind::DirectWebrtc.skipped();
                return None;
            }
            Kind::DirectWebrtc.pending();
            let stream = Stream::WebRTC(channel::open(ep, &description).await.ok()?);
            let Stream::WebRTC(rtc) = &stream else {
                return None;
            };
            Some((rtc.session_endpoint().await.ok()?, stream))
        };
        let (endpoint, stream) = match timeout(CONNECT, prepare).await {
            Ok(Some((endpoint, stream))) if self.allowed(WEBRTC) => (endpoint, Some(stream)),
            _ => (String::new(), None),
        };
        send(
            peer,
            SessionRoute {
                endpoint,
                ..stage(Stage::DESCRIPTION)
            },
        )
        .await?;
        let answer = if host {
            read(peer, Stage::DESCRIPTION).await?.endpoint
        } else {
            String::new()
        };
        let Some(mut stream) = stream else {
            return Ok(None);
        };
        let Stream::WebRTC(rtc) = &mut stream else {
            return Ok(None);
        };
        let prove = async {
            if host {
                ensure!(
                    (1..=512).contains(&answer.len()) && self.allowed(WEBRTC),
                    "No valid answer"
                );
                rtc.set_session_answer(&answer).await?;
            }
            channel::prove(rtc, host, self.controller, self.responder).await
        };
        let proven = matches!(timeout(CONNECT, prove).await, Ok(Ok(())));
        Kind::DirectWebrtc.outcome(proven);
        if !proven {
            return Ok(None);
        }
        Ok(Some(Candidate {
            method: WEBRTC,
            stream,
            guard: None,
        }))
    }

    async fn connect(
        &self,
        peer: &mut Stream,
        endpoints: Vec<(u32, Endpoint)>,
        remote: SessionRoute,
    ) -> ResultType<Vec<Candidate>> {
        let mut rtc = None;
        let mut kcp = Vec::new();
        let describe = !remote.webrtc.is_empty() && endpoints.iter().any(|(m, _)| *m == WEBRTC);
        for (method, mut ep) in endpoints {
            let value = match method {
                WEBRTC => &remote.webrtc,
                KCP4 => &remote.kcp4,
                KCP6 => &remote.kcp6,
                _ => continue,
            };
            let Some(addr) = confirmed_endpoint(ep.remote, value) else {
                continue;
            };
            ep.remote = addr;
            if method == WEBRTC {
                rtc = Some(ep);
            } else {
                kcp.push(self.kcp(method, ep));
            }
        }
        let (paths, rtc) = tokio::join!(join_all(kcp), async {
            if describe {
                self.webrtc(peer, rtc).await
            } else {
                Ok(None)
            }
        });
        let mut candidates: Vec<_> = paths
            .into_iter()
            .flatten()
            .chain(rtc?)
            .filter(|c| self.allowed(c.method))
            .collect();
        let selected = candidates.iter().fold(0, |mask, path| mask | path.method);
        send(
            peer,
            SessionRoute {
                selected,
                ..stage(Stage::READY)
            },
        )
        .await?;
        let ready = read(peer, Stage::READY).await?;
        candidates.retain(|c| c.method & ready.selected != 0);
        Ok(candidates)
    }
}

impl Candidate {
    fn install(mut self, peer: &mut Stream, send_timeout: u64) -> Selected {
        self.stream.set_send_timeout(send_timeout);
        *peer = self.stream;
        Selected {
            name: match self.method {
                KCP4 => "WAN/KCP4",
                KCP6 => "WAN/KCP6",
                _ => "WAN/WebRTC",
            },
            guard: self.guard,
        }
    }
}

#[cfg(not(target_os = "ios"))]
async fn choose(
    peer: &mut Stream,
    paths: &mut [Candidate],
    binding: &Binding<'_>,
) -> ResultType<u32> {
    let deadline = Instant::now() + Duration::from_millis(1400);
    let probes = paths.iter_mut().map(|candidate| async move {
        let result = timeout_at(
            deadline,
            lan_route::measure(&mut candidate.stream, deadline),
        )
        .await;
        result.ok()?.ok()?.map(|sample| (candidate.method, sample))
    });
    let scores = join_all(probes).await;
    if scores.iter().all(Option::is_none) {
        return Ok(0);
    }
    send(peer, stage(Stage::COMPARE)).await?;
    let Some(baseline) =
        lan_route::measure(peer, Instant::now() + Duration::from_millis(1400)).await?
    else {
        // The old connection may still carry one final echo. The ordinary
        // message loop ignores it; stop the controller's echo loop explicitly.
        timeout(IO, peer.send(&stop_echo())).await??;
        return Ok(0);
    };
    let mut winner = 0;
    let mut best = baseline;
    for (method, sample) in scores.into_iter().flatten() {
        if binding.allowed(method)
            && lan_route::quality::prefer_candidate(baseline, sample)
            && (winner == 0 || lan_route::quality::prefer_candidate(best, sample))
        {
            best = sample;
            winner = method;
        }
    }
    Ok(winner)
}

fn stop_echo() -> Message {
    let mut abort = Message::new();
    abort.mut_lan_route().stage = LanStage::ABORT.into();
    abort
}

async fn answer(peer: &mut Stream, paths: &mut [Candidate]) -> ResultType<u32> {
    let mut echoed = [false; METHODS.len()];
    let first =
        {
            let echoes = join_all(paths.iter_mut().zip(&mut echoed).map(
                |(path, done)| async move {
                    *done = matches!(lan_route::echo_samples(&mut path.stream).await, Ok(true));
                },
            ));
            let next = receive(peer);
            tokio::pin!(next);
            tokio::select! {
                biased;
                _ = echoes => next.await?,
                msg = &mut next => msg?,
            }
        };
    if first.session_route() == &stage(Stage::ABORT) {
        return Ok(0);
    }
    ensure!(
        first.session_route() == &stage(Stage::COMPARE),
        "Missing session comparison"
    );
    let complete = timeout(IO, lan_route::echo_samples(peer)).await??;
    let decision = receive(peer).await?;
    // The host can time out on the last echo just as we finish writing it.
    if complete && decision == stop_echo() {
        ensure!(
            read(peer, Stage::ABORT).await? == stage(Stage::ABORT),
            "Invalid session abort"
        );
        return Ok(0);
    }
    let decision = decision.session_route();
    if decision == &stage(Stage::ABORT) {
        return Ok(0);
    }
    ensure!(
        complete
            && decision.stage.enum_value() == Ok(Stage::COMMIT)
            && paths
                .iter()
                .zip(echoed)
                .any(|(p, done)| done && p.method == decision.selected),
        "Invalid session decision"
    );
    Ok(decision.selected)
}

impl Attempt {
    pub(crate) async fn negotiate(
        &self,
        peer: &mut Stream,
        remote: &SessionRouteHello,
        send_timeout: u64,
        deferred: &mut Option<Message>,
        last_delay: &mut Option<Instant>,
    ) -> ResultType<Option<Selected>> {
        let binding = self.bind(remote);
        let mut endpoints = Vec::new();
        if let Some(ref b) = binding {
            let (v4, v6) = tokio::join!(b.discover(4), b.discover(6));
            endpoints.extend(v4);
            endpoints.extend(v6);
            endpoints.retain(|(m, _)| b.allowed(*m));
        }
        let local_ports = ports(&endpoints);
        if !self.host {
            send(peer, local_ports.clone()).await?;
        }
        let deadline = Instant::now() + IO;
        let remote_ports = loop {
            let msg = timeout_at(deadline, lan_route::receive(peer)).await??;
            match msg.union {
                Some(message::Union::SessionRoute(value))
                    if value.stage.enum_value() == Ok(Stage::PORTS) =>
                {
                    break value
                }
                Some(message::Union::SessionRoute(value)) if value == stage(Stage::ABORT) => {
                    return Ok(None)
                }
                // A timed-out LAN attempt can leave its final response in the TCP stream.
                Some(message::Union::LanRoute(ref value))
                    if self.host
                        && matches!(
                            value.stage.enum_value(),
                            Ok(LanStage::ANSWER
                                | LanStage::READY
                                | LanStage::ABORT
                                | LanStage::ECHO)
                        ) =>
                {
                    ensure!(
                        Instant::now() < deadline,
                        "Late LAN response budget exhausted"
                    );
                }
                Some(message::Union::TestDelay(ref delay))
                    if self.host && !delay.from_client && last_delay.is_some() =>
                {
                    *last_delay = None
                }
                _ if self.host => {
                    *deferred = Some(msg);
                    send(peer, stage(Stage::ABORT)).await?;
                    return Ok(None);
                }
                _ => return Err(anyhow!("Missing session mappings")),
            }
        };
        if self.host {
            send(peer, local_ports.clone()).await?;
        }
        if local_ports == stage(Stage::PORTS) || remote_ports == stage(Stage::PORTS) {
            return Ok(None);
        }
        let binding = binding.context("Invalid session grant")?;
        let mut paths = binding.connect(peer, endpoints, remote_ports).await?;
        if paths.is_empty() {
            return Ok(None);
        }
        let selected = if self.host {
            #[cfg(not(target_os = "ios"))]
            let winner = choose(peer, &mut paths, &binding).await?;
            #[cfg(target_os = "ios")]
            let winner = 0;
            if winner == 0 || !binding.allowed(winner) {
                send(peer, stage(Stage::ABORT)).await?;
                return Ok(None);
            }
            send(
                peer,
                SessionRoute {
                    selected: winner,
                    ..stage(Stage::COMMIT)
                },
            )
            .await?;
            winner
        } else {
            answer(peer, &mut paths).await?
        };
        if selected == 0 {
            return Ok(None);
        }
        ensure!(binding.allowed(selected), "Session authorization withdrawn");
        let path = paths
            .into_iter()
            .find(|c| c.method == selected)
            .context("Unproven session route")?;
        Ok(Some(path.install(peer, send_timeout)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn final_echo_timeout_keeps_tcp_and_consumes_both_aborts() -> ResultType<()> {
        let (mut host, mut client) = lan_route::tests::pair().await?;
        let exchange = async {
            send(&mut host, stage(Stage::COMPARE)).await?;
            assert!(lan_route::measure(&mut host, Instant::now() + IO)
                .await?
                .is_some());
            host.send(&stop_echo()).await?;
            send(&mut host, stage(Stage::ABORT)).await?;
            host.send(&Message::new()).await
        };
        let (_, selected) = tokio::try_join!(exchange, answer(&mut client, &mut []))?;
        assert_eq!(selected, 0);
        assert_eq!(receive(&mut client).await?, Message::new());
        Ok(())
    }

    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn reject_commit_without_a_completed_candidate_echo() -> ResultType<()> {
        let (mut host, mut client) = lan_route::tests::pair().await?;
        let (_idle, stream) = lan_route::tests::pair().await?;
        let mut paths = [Candidate {
            method: WEBRTC,
            stream,
            guard: None,
        }];
        let exchange = async {
            send(&mut host, stage(Stage::COMPARE)).await?;
            assert!(lan_route::measure(&mut host, Instant::now() + IO)
                .await?
                .is_some());
            let mut commit = stage(Stage::COMMIT);
            commit.selected = WEBRTC;
            send(&mut host, commit).await
        };
        let (sent, chosen) = tokio::join!(exchange, answer(&mut client, &mut paths));
        sent?;
        assert!(chosen.is_err());
        Ok(())
    }

    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn explicit_close_is_terminal_during_route_negotiation() -> ResultType<()> {
        let (mut host, mut client) = lan_route::tests::pair().await?;
        let mut close = Message::new();
        close
            .mut_misc()
            .set_close_reason("Closed manually by the peer".into());
        client.send(&close).await?;
        let err = read(&mut host, Stage::READY).await.unwrap_err();
        assert!(err.is::<lan_route::PeerClosed>());
        Ok(())
    }

    #[test]
    fn restrict_mappings_to_the_observed_public_peer() {
        let observed = "8.8.4.4:51677".parse().unwrap();
        assert_eq!(
            confirmed_endpoint(observed, "8.8.4.4:32001"),
            Some("8.8.4.4:32001".parse().unwrap())
        );
        for bad in [
            "8.8.4.4:80",
            "8.8.8.8:32001",
            "127.0.0.1:31234",
            "[::1]:31000",
            "8.8.4.4:01024",
        ] {
            assert!(confirmed_endpoint(observed, bad).is_none());
        }
    }
}
