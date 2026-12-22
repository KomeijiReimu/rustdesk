use super::{meter::Meter, wire::*, *};
use hbb_common::{
    bytes::BytesMut,
    futures_util::{future::poll_fn, Sink, Stream as ReadFrames},
    tokio::{io::{AsyncReadExt, AsyncWriteExt}, task::JoinHandle, time},
};

const RELAY: usize = 0;
const DIRECT: usize = 1;
const FAILOVER: Duration = Duration::from_secs(4);
const EXPIRED: Duration = Duration::from_secs(25);
const DECIDE: Duration = Duration::from_secs(3);
const REPROBE: Duration = Duration::from_secs(7);
const BACKOFF: [u64; 5] = [10, 30, 60, 120, 300];

struct Worker(JoinHandle<()>);
impl Drop for Worker {
    fn drop(&mut self) { self.0.abort(); }
}

struct Lane {
    generation: u64,
    meter: Meter,
    tx: mpsc::Sender<Frame>,
    control: mpsc::Sender<Frame>,
    receipt: watch::Sender<u64>,
    stop: mpsc::Sender<(Bytes, mpsc::Sender<()>)>,
    _worker: Worker,
}

enum Event {
    Packet(usize, u64, Frame),
    Sent(usize, u64, Option<u32>),
    Lost(usize, u64),
    Signal(u64, LanRoute),
    Candidate(u64, Option<Stream>),
}

struct Outbound {
    id: [u8; 16],
    index: usize,
    generation: u64,
    data: mpsc::Receiver<Frame>,
    control: mpsc::Receiver<Frame>,
    receipt: watch::Receiver<u64>,
    priority_run: u8,
    stop: mpsc::Receiver<(Bytes, mpsc::Sender<()>)>,
    stopping: Option<mpsc::Sender<()>>,
    events: mpsc::Sender<Event>,
}

impl Outbound {
    async fn next(&mut self) -> ResultType<Vec<u8>> {
        // ACK is cumulative and independently replaceable. Neither a burst of
        // inbound DATA nor a long replay can starve the other direction.
        let urgent = self.priority_run < 4;
        let frame = tokio::select! {
            biased;
            Some((data, done)) = self.stop.recv() => {
                self.stopping = Some(done);
                Some(Frame { kind: STOP, seq: 0, ack: 0, data })
            }
            frame = self.control.recv(), if urgent || self.data.is_empty() => frame,
            Ok(()) = self.receipt.changed(), if urgent || self.data.is_empty() => {
                Some(Frame { kind: ACK, seq: 0, ack: *self.receipt.borrow_and_update(), data: Bytes::new() })
            }
            frame = self.data.recv() => frame,
        }.ok_or_else(|| anyhow!("Route ended"))?;
        self.priority_run = if frame.kind == DATA { 0 } else { self.priority_run.saturating_add(1) };
        Ok(frame.encode(&self.id))
    }

    async fn sent(&self, rtt: Option<u32>) -> ResultType<()> {
        if let Some(done) = &self.stopping {
            let _ = done.try_send(());
            // Do not start another application write while the other lane
            // flushes its STOP. The router owns and cancels both workers.
            return std::future::pending().await;
        }
        self.events.send(Event::Sent(self.index, self.generation, rtt)).await
            .map_err(|_| anyhow!("Route ended"))
    }
}

impl Lane {
    fn open(mut stream: Stream, id: [u8; 16], index: usize, generation: u64, events: mpsc::Sender<Event>) -> Self {
        let (tx, data) = mpsc::channel(4);
        let (control, priority) = mpsc::channel(16);
        let (receipt, latest) = watch::channel(0);
        let (stop, cancel) = mpsc::channel(1);
        stream.set_max_packet_length(LIMIT);
        stream.set_send_timeout(EXPIRED.as_millis() as _);
        let worker = tokio::spawn(async move {
            let out = Outbound { id, index, generation, data, control: priority,
                priority_run: 0, receipt: latest,
                stop: cancel, stopping: None, events: events.clone() };
            if let Err(e) = Self::pump(&mut stream, out).await {
                log::debug!("Live route lane={index} ended: {e}");
            }
            let _ = events.send(Event::Lost(index, generation)).await;
        });
        Self { generation, tx, control, receipt, stop, meter: Default::default(), _worker: Worker(worker) }
    }

    // A blocked write must not starve reads on this lane, and never stalls
    // another lane. The single owning Stream is dropped on either half's error.
    async fn pump(stream: &mut Stream, mut out: Outbound) -> ResultType<()> {
        let (id, index, generation, events) = (out.id, out.index, out.generation, out.events.clone());
        let incoming = |bytes: BytesMut| {
            let events = events.clone();
            async move {
                let frame = Frame::decode(bytes, &id)?;
                events.send(Event::Packet(index, generation, frame)).await.map_err(|_| anyhow!("Route closed"))
            }
        };
        match stream {
            Stream::WebRTC(rtc) => {
                // Share only WebRTCStream's channel handle, never a second
                // owning Stream. There is exactly one reader and one writer.
                ensure!(rtc.is_secured(), "Unverified LAN path");
                let mut writer = rtc.clone();
                tokio::select! {
                    result = async {
                        while let Some(bytes) = rtc.next().await { incoming(bytes?).await?; }
                        Ok(())
                    } => result,
                    result = async {
                        loop {
                            let bytes = out.next().await?;
                            timeout(EXPIRED, writer.send_raw(bytes)).await??;
                            out.sent(None).await?;
                        }
                    } => result,
                }
            }
            Stream::Tcp(tcp) => {
                // Poll both halves of the existing codec, with no lock held
                // across an await. Unlike split(), this retains access to the
                // underlying socket for kernel RTT measurements. The current
                // counters and buffered bytes survive the barrier unchanged.
                let cipher = tcp.2.as_mut().ok_or_else(|| anyhow!("Unsecured relay"))?;
                let mut decrypt = cipher.clone();
                let shared = Mutex::new(&mut tcp.0);
                tokio::select! {
                    result = async {
                        while let Some(bytes) = poll_fn(|cx| {
                            Pin::new(&mut **shared.lock().unwrap()).poll_next(cx)
                        }).await {
                            let mut bytes = bytes?;
                            decrypt.dec(&mut bytes)?;
                            incoming(bytes).await?;
                        }
                        Ok(())
                    } => result,
                    result = async {
                        let mut sample_at = Instant::now();
                        let mut rtt = None;
                        loop {
                            let bytes = out.next().await?;
                            let mut pending = Some(Bytes::from(cipher.enc(&bytes)));
                            timeout(EXPIRED, poll_fn(|cx| {
                                let mut tcp = shared.lock().unwrap();
                                let mut writer = Pin::new(&mut **tcp);
                                if pending.is_some() {
                                    std::task::ready!(writer.as_mut().poll_ready(cx))?;
                                    writer.as_mut().start_send(pending.take().unwrap())?;
                                }
                                writer.poll_flush(cx)
                            })).await??;
                            if Instant::now() >= sample_at {
                                sample_at = Instant::now() + Duration::from_millis(500);
                                rtt = shared.lock().unwrap().get_ref().0.as_ref().tcp_socket()
                                    .and_then(super::super::network::socket_rtt_ms);
                            }
                            out.sent(rtt).await?;
                        }
                    } => result,
                }
            }
            _ => Err(anyhow!("Unsupported live transport")),
        }
    }
}

struct Probe {
    id: u64,
    tx: mpsc::Sender<LanRoute>,
    _worker: Worker,
}

impl Probe {
    fn new(id: u64, policy: Policy, events: mpsc::Sender<Event>) -> Self {
        let (tx, incoming) = mpsc::channel(4);
        let (outgoing, mut rx) = mpsc::channel(4);
        let worker = tokio::spawn(async move {
            let result = timeout(REPROBE, async {
                let run = reprobe::run(policy.scope, policy.root, policy.host, incoming, outgoing);
                let drain = async {
                    while let Some(msg) = rx.recv().await {
                        events.send(Event::Signal(id, msg)).await.map_err(|_| anyhow!("Route ended"))?;
                    }
                    Ok(())
                };
                let (stream, ()) = tokio::try_join!(run, drain)?;
                Ok::<_, hbb_common::anyhow::Error>(stream)
            }).await;
            let stream = result.ok().and_then(Result::ok);
            let _ = events.send(Event::Candidate(id, stream)).await;
        });
        Self { id, tx, _worker: Worker(worker) }
    }
}

#[derive(Clone, Copy)]
struct Decision {
    id: u64,
    index: usize,
    pin: bool,
    confirming: bool,
    until: Instant,
}

struct Router {
    id: [u8; 16],
    host: bool,
    policy: Option<Policy>,
    allowed: bool,
    policy_check: Instant,
    events: mpsc::Sender<Event>,
    lanes: [Option<Lane>; 2],
    active: usize,
    tx: Window,
    cursor: u64,
    rx: u64,
    accepted: u64,
    last_ack: Instant,
    trial: Instant,
    probe: Option<Probe>,
    generation: u64,
    last_probe: Option<Instant>,
    retry: usize,
    compare_at: Instant,
    compare_until: Option<Instant>,
    decision: Option<Decision>,
    choice: u64,
    notice: Option<(&'static str, Instant)>,
    unstable: bool,
    next_report: Instant,
    status: Status,
    report: watch::Sender<Status>,
    peer_end: Arc<Mutex<Option<String>>>,
}

pub(super) fn start(io: Pipe, id: [u8; 16], policy: Option<Policy>, relay: Stream, direct: Option<Stream>, pinned: bool) -> Link {
    let host = policy.as_ref().is_some_and(|p| p.host);
    launch(io, id, host, policy, relay, direct, pinned)
}

#[cfg(test)]
pub(super) fn start_test(io: Pipe, id: [u8; 16], host: bool, relay: Stream, direct: Option<Stream>, pinned: bool) -> Link {
    launch(io, id, host, None, relay, direct, pinned)
}

fn launch(io: Pipe, id: [u8; 16], host: bool, policy: Option<Policy>, relay: Stream, direct: Option<Stream>, pinned: bool) -> Link {
    let now = Instant::now();
    let (events, mut rx) = mpsc::channel(32);
    let (commands, cmd) = mpsc::channel(4);
    let (end, mut stop) = mpsc::channel::<(Bytes, oneshot::Sender<()>)>(1);
    let peer_end = Arc::new(Mutex::new(None));
    let direct = direct.filter(|_| !pinned);
    let active = usize::from(direct.is_some());
    let initial = Status { direct: active == DIRECT, relay_available: true, pinned, ..Default::default() };
    let (report, status) = watch::channel(initial);
    let lanes = [Some(Lane::open(relay, id, RELAY, 0, events.clone())),
        direct.map(|s| Lane::open(s, id, DIRECT, 0, events.clone()))];
    let mut router = Router {
        id, host, policy, allowed: true, policy_check: now, events, lanes, active,
        tx: Default::default(), cursor: 1, rx: 0, accepted: 0, last_ack: now, trial: now,
        probe: None, generation: 0, last_probe: None, retry: 0,
        compare_at: now + Duration::from_secs(BACKOFF[0]), compare_until: None,
        decision: None, choice: 0, notice: None, unstable: false, next_report: now,
        status: initial, report, peer_end: peer_end.clone(),
    };
    tokio::spawn(async move {
        let Pipe(io, closed) = io;
        tokio::select! {
            biased;
            Some((reason, done)) = stop.recv() => {
                router.stop(reason, &mut rx).await;
                let _ = done.send(());
            }
            _ = closed => {}
            result = router.run(io, &mut rx, cmd) => if let Err(e) = result {
                log::info!("Live desktop transport ended: {e}");
            }
        }
    });
    Link { status, commands, end, peer_end }
}

impl Router {
    async fn stop(&mut self, reason: Bytes, events: &mut mpsc::Receiver<Event>) {
        self.probe = None;
        let (tx, mut sent) = mpsc::channel(2);
        for lane in self.lanes.iter().flatten() {
            let _ = lane.stop.try_send((reason.clone(), tx.clone()));
        }
        drop(tx);
        let _ = timeout(Duration::from_millis(300), async {
            // Keep the inbox alive for an in-flight physical write or read.
            // Dropping or filling it would kill that pump before it sent STOP.
            // No more payloads are delivered or scheduled here.
            let mut remaining = self.lanes.iter().flatten().count();
            while remaining > 0 {
                tokio::select! {
                    biased;
                    result = sent.recv() => {
                        if result.is_none() { break; }
                        remaining -= 1;
                    }
                    Some(_) = events.recv() => {}
                }
            }
        }).await;
    }

    fn control(&self, index: usize, kind: u8, seq: u64, data: Bytes) -> bool {
        self.lanes[index].as_ref().is_some_and(|lane| {
            if kind == ACK {
                lane.receipt.send_replace(self.rx);
                return true;
            }
            lane.control.try_send(Frame { kind, seq, ack: self.rx, data }).is_ok()
        })
    }

    fn fill(&mut self) {
        let Some(lane) = &self.lanes[self.active] else { return; };
        self.cursor = self.cursor.max(self.tx.acked + 1);
        while let Some(data) = self.tx.get(self.cursor) {
            if lane.tx.try_send(Frame { kind: DATA, seq: self.cursor, ack: self.rx, data }).is_err() { break; }
            if self.tx.sent == self.tx.acked { self.last_ack = Instant::now(); }
            self.tx.sent = self.tx.sent.max(self.cursor);
            self.cursor += 1;
        }
    }

    fn fresh(&self, index: usize, now: Instant) -> bool {
        self.lanes[index].as_ref().is_some_and(|l| l.meter.fresh(now))
    }

    fn notice(&mut self, state: &'static str) {
        self.notice = Some((state, Instant::now() + Duration::from_secs(3)));
    }

    fn defer_probe(&mut self, now: Instant) {
        self.retry = (self.retry + 1).min(BACKOFF.len() - 1);
        self.compare_at = now + Duration::from_secs(BACKOFF[self.retry]);
        self.compare_until = None;
    }

    fn select(&mut self, index: usize, now: Instant, reason: &'static str) {
        self.compare_until = None;
        // A liveness failover is not a change of preference. In particular,
        // a rescue onto the proposed relay must not discard a PIN in flight.
        // lost() invalidates a decision if its own lane actually goes away.
        // A rescue *away* from an automatic candidate, however, cancels it
        // even if this peer never left the relay. Ignore its late FINALIZE.
        if self.decision.is_some_and(|d| !d.pin && d.index != index) {
            self.decision = None;
            self.defer_probe(now);
        }
        if self.active == index { return; }
        self.active = index;
        self.cursor = self.tx.acked + 1;
        self.trial = now;
        self.status.direct = index == DIRECT;
        self.status.tcp_rtt_ms = None;
        self.notice("restored");
        self.compare_at = now + Duration::from_secs(BACKOFF[self.retry]);
        if index == RELAY { self.retry = (self.retry + 1).min(BACKOFF.len() - 1); }
        hbb_common::throttled_log!(Duration::from_millis(500), info,
            "Live route switched direct={} reason={reason} replay_chunks={}",
            self.status.direct, self.tx.sent - self.tx.acked);
    }

    fn lost(&mut self, index: usize, now: Instant) -> ResultType<()> {
        self.lanes[index] = None;
        if index == RELAY {
            self.probe = None;
            self.status.relay_available = false;
            self.status.tcp_rtt_ms = None;
        }
        if self.decision.as_ref().is_some_and(|d| d.index == index) {
            self.decision = None;
            self.notice(if index == RELAY { "no_relay" } else { "kept" });
        }
        if self.active == index {
            let next = 1 - index;
            ensure!(self.lanes[next].is_some() && (next == RELAY || !self.status.pinned && self.allowed),
                "No remaining verified path");
            self.select(next, now, "closed");
            self.control(next, RESCUE, self.choice, Bytes::new());
        } else if index == DIRECT {
            self.defer_probe(now);
        }
        Ok(())
    }

    fn choose(&mut self, index: usize, pin: bool, now: Instant) {
        self.choice += 1;
        self.decision = Some(Decision {
            id: self.choice, index, pin, confirming: false, until: now + DECIDE,
        });
        if !self.control(index, if pin { PIN } else { SELECT }, self.choice, Bytes::new()) {
            self.decision = None;
            self.notice(if pin { "no_relay" } else { "kept" });
            self.defer_probe(now);
        }
    }

    // All steps of a decision travel on the proposed, ordered lane. Enqueueing
    // COMMIT does not prove it reached the host. Keep the old route and the old
    // preference until its matching reply. The host must also keep its old lane
    // until it knows the controller received that reply, not just sent it.
    fn confirm(&mut self, index: usize, kind: u8, id: u64, now: Instant) {
        let Some(mut d) = self.decision else { return };
        if d.id != id || d.index != index || now >= d.until { return; }
        match (self.host, d.confirming, kind) {
            (false, false, ACCEPT) | (true, false, COMMIT) => {
                let reply = if self.host { CONFIRMED } else { COMMIT };
                if self.control(index, reply, id, Bytes::new()) {
                    d.confirming = true;
                    self.decision = Some(d);
                }
                return;
            }
            (false, true, CONFIRMED) => {
                if !self.control(index, FINALIZE, id, Bytes::new()) { return; }
            }
            (true, true, FINALIZE) => {}
            _ => return,
        }
        self.decision = None;
        self.status.pinned = d.pin;
        self.select(index, now, "confirmed");
        if d.pin {
            self.probe = None;
            self.lanes[DIRECT] = None;
        }
    }

    fn request(&mut self, cmd: Command, now: Instant) {
        if self.host { return; }
        match cmd {
            Command::Relay => {
                if self.lanes[RELAY].is_none() {
                    self.notice("no_relay");
                    return;
                }
                self.probe = None;
                self.compare_until = None;
                self.choose(RELAY, true, now);
            }
            Command::Auto => {
                self.decision = None;
                self.retry = 0;
                self.compare_at = now;
                self.choose(self.active, false, now);
            }
            Command::Network => {
                // A network callback is a hint, not evidence of a failed path.
                if self.status.pinned || self.active == DIRECT || self.probe.is_some() { return; }
                self.compare_at = self.compare_at.min(now + Duration::from_secs(2));
            }
        }
    }

    fn signal(&mut self, id: u64, route: LanRoute, now: Instant) {
        if !self.allowed || self.status.pinned || self.active != RELAY { return; }
        if self.host && id > self.generation && self.probe.is_none()
            && route.sample.len() == 32 && route.stage.enum_value() == Ok(base::message_proto::lan_route::Stage::READY)
            && self.last_probe.map_or(true, |at| now - at >= REPROBE)
        {
            let Some(policy) = self.policy.clone() else { return; };
            self.lanes[DIRECT] = None;
            self.generation = id;
            self.last_probe = Some(now);
            self.probe = Some(Probe::new(id, policy, self.events.clone()));
        }
        if let Some(probe) = self.probe.as_ref().filter(|p| p.id == id) {
            let _ = probe.tx.try_send(route);
        }
    }

    fn compare(&mut self, now: Instant) {
        if self.host || self.active != RELAY || self.status.pinned || !self.allowed
            || self.decision.is_some() || self.probe.is_some() || now < self.compare_at
        { return; }
        let Some(relay) = &self.lanes[RELAY] else { return; };
        if let Some(direct) = &self.lanes[DIRECT] {
            let end = *self.compare_until.get_or_insert(now + Duration::from_secs(6));
            if direct.meter.beats(&relay.meter, now) {
                self.compare_until = None;
                self.choose(DIRECT, false, now);
            } else if now >= end {
                if !direct.meter.fresh(now) { self.lanes[DIRECT] = None; }
                self.notice("kept");
                self.defer_probe(now);
            }
        } else if self.fresh(RELAY, now) && self.last_probe.map_or(true, |at| now - at >= REPROBE) {
            let Some(policy) = self.policy.clone() else { return; };
            self.generation += 1;
            self.last_probe = Some(now);
            self.probe = Some(Probe::new(self.generation, policy, self.events.clone()));
        }
    }

    async fn tick(&mut self, now: Instant) -> ResultType<()> {
        if now >= self.policy_check {
            self.policy_check = now + Duration::from_secs(1);
            if let Some(policy) = &self.policy {
                self.allowed = policy.allows_direct().await;
                if !self.allowed {
                    self.probe = None;
                    if self.lanes[DIRECT].is_some() { self.lost(DIRECT, now)?; }
                }
            }
        }
        if self.decision.as_ref().is_some_and(|d| now >= d.until) {
            let d = self.decision.take().unwrap();
            if !self.host {
                self.notice(if d.pin { "no_relay" } else { "kept" });
                self.defer_probe(now);
            }
        }
        self.compare(now);
        for index in [RELAY, DIRECT] {
            if index == DIRECT && self.status.pinned { continue; }
            if let Some(lane) = self.lanes[index].as_mut() {
                if let Some(ping) = lane.meter.ping(now, self.compare_until.is_some()) {
                    self.control(index, PING, 0, ping.into());
                }
            }
        }
        let current = self.lanes[self.active].as_ref().unwrap();
        let age = now.saturating_duration_since(current.meter.last_alive());
        let outstanding = self.tx.sent - self.tx.acked;
        let ack_age = if outstanding == 0 { Duration::ZERO } else { now.saturating_duration_since(self.last_ack) };
        let blocked = ack_age >= FAILOVER;
        let other = 1 - self.active;
        let unstable = age >= Duration::from_millis(2500) || blocked;
        let rescue = self.lanes[other].as_ref().is_some_and(|l| l.meter.can_rescue(now));
        if unstable && now >= self.next_report {
            self.next_report = now + Duration::from_secs(5);
            log::warn!("Live route stalled: host={} direct={} alive_age_ms={} ack_age_ms={} unacked_chunks={} awaiting_delivery={} backup_responsive={}",
                self.host, self.active == DIRECT, age.as_millis(), ack_age.as_millis(), outstanding,
                self.accepted - self.rx, rescue);
        }
        ensure!(ack_age < EXPIRED, "No application acknowledgement progress");
        let stalled = age >= FAILOVER || blocked && now - self.trial >= FAILOVER;
        if stalled && rescue && (other == RELAY || !self.status.pinned && self.allowed) {
            self.select(other, now, "no_progress");
            self.control(other, RESCUE, self.choice, Bytes::new());
        } else {
            ensure!(age < EXPIRED, "No bidirectional progress");
        }
        if self.unstable && !unstable { self.notice("restored"); }
        self.unstable = unstable;
        Ok(())
    }

    fn publish(&mut self, now: Instant) {
        self.status.state = if self.decision.is_some() { "switching" }
            else if self.unstable { "unstable" }
            else { self.notice.filter(|(_, end)| now < *end).map_or("", |(s, _)| s) };
        if *self.report.borrow() != self.status { self.report.send_replace(self.status); }
    }

    fn frame(&mut self, index: usize, frame: Frame, now: Instant, deliver: &mpsc::Sender<Bytes>) -> ResultType<()> {
        if frame.ack > self.tx.acked {
            self.last_ack = now;
            if let Some(lane) = self.lanes[index].as_mut() { lane.meter.progress(now); }
        }
        self.tx.ack(frame.ack)?;
        match frame.kind {
            DATA => {
                // Each reliable writer starts at the cumulative ACK. Thus even
                // on a switch a new sequence cannot overtake a missing one.
                if frame.seq == self.accepted + 1 {
                    deliver.try_send(frame.data).map_err(|_| anyhow!("Local receive window stalled"))?;
                    self.accepted += 1;
                } else {
                    self.control(index, ACK, 0, Bytes::new());
                }
            }
            PING => { self.control(index, PONG, 0, frame.data); }
            PONG => {
                if let Some(lane) = self.lanes[index].as_mut() { lane.meter.pong(now, &frame.data); }
            }
            SELECT | PIN if self.host && frame.seq > self.choice => {
                if frame.kind == PIN && index != RELAY || index == DIRECT && (!self.allowed || self.status.pinned) { return Ok(()); }
                if !self.fresh(index, now) && self.active != index { return Ok(()); }
                // ACCEPT is provisional. A stale or lost response can never
                // pin the host to a relay the controller has already rejected.
                if self.control(index, ACCEPT, frame.seq, Bytes::new()) {
                    self.choice = frame.seq;
                    self.decision = Some(Decision {
                        id: frame.seq, index, pin: frame.kind == PIN,
                        confirming: false, until: now + EXPIRED,
                    });
                }
            }
            ACCEPT | COMMIT | CONFIRMED | FINALIZE => {
                self.confirm(index, frame.kind, frame.seq, now);
            }
            STOP => {
                *self.peer_end.lock().unwrap() = Some(String::from_utf8(frame.data.to_vec())?);
                return Err(anyhow!("Peer ended live session"));
            }
            RESCUE if frame.seq == self.choice && !self.status.pinned && (index == RELAY || self.allowed) => {
                self.select(index, now, "peer_recovery");
            }
            SIGNAL if index == RELAY => {
                if let Ok(route) = LanRoute::parse_from_bytes(&frame.data) { self.signal(frame.seq, route, now); }
            }
            _ => {}
        }
        Ok(())
    }

    fn event(&mut self, event: Event, now: Instant, deliver: &mpsc::Sender<Bytes>) -> ResultType<()> {
        match event {
            Event::Signal(id, msg) if self.probe.as_ref().is_some_and(|p| p.id == id) => {
                let data = msg.write_to_bytes()?;
                if data.len() > CHUNK || !self.control(RELAY, SIGNAL, id, data.into()) {
                    self.probe = None;
                    self.defer_probe(now);
                }
            }
            Event::Candidate(id, stream) if self.probe.as_ref().is_some_and(|p| p.id == id) => {
                self.probe = None;
                if let Some(s) = stream.filter(|s| s.is_secured() && self.allowed && !self.status.pinned && self.active == RELAY) {
                    self.lanes[DIRECT] = Some(Lane::open(s, self.id, DIRECT, id, self.events.clone()));
                    self.compare_at = now;
                } else {
                    self.defer_probe(now);
                }
            }
            Event::Packet(i, g, frame) if self.current(i, g) => self.frame(i, frame, now, deliver)?,
            Event::Lost(i, g) if self.current(i, g) => self.lost(i, now)?,
            Event::Sent(i, g, rtt) if self.current(i, g) && i == RELAY && i == self.active => self.status.tcp_rtt_ms = rtt,
            _ => {}
        }
        Ok(())
    }

    fn current(&self, i: usize, generation: u64) -> bool {
        self.lanes[i].as_ref().is_some_and(|l| l.generation == generation)
    }

    async fn run(&mut self, io: DuplexStream, events: &mut mpsc::Receiver<Event>, mut commands: mpsc::Receiver<Command>) -> ResultType<()> {
        let (mut read, mut write) = tokio::io::split(io);
        let (deliver, mut ordered) = mpsc::channel::<Bytes>(256);
        let (delivered, mut progress) = watch::channel(0u64);
        let delivery = async move {
            while let Some(data) = ordered.recv().await {
                write.write_all(&data).await?;
                delivered.send_modify(|seq| *seq += 1);
            }
            Ok::<_, hbb_common::anyhow::Error>(())
        };
        tokio::pin!(delivery);
        let mut tick = time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut buf = vec![0; CHUNK];
        self.tick(Instant::now()).await?;
        loop {
            tokio::select! {
                sent = &mut delivery => return sent,
                Ok(()) = progress.changed() => {
                    self.rx = *progress.borrow_and_update();
                    self.control(self.active, ACK, 0, Bytes::new());
                }
                count = read.read(&mut buf), if self.tx.writable() => {
                    let count = count?;
                    if count == 0 { return Ok(()); }
                    else { self.tx.push(Bytes::copy_from_slice(&buf[..count])); }
                }
                Some(event) = events.recv() => self.event(event, Instant::now(), &deliver)?,
                Some(cmd) = commands.recv(), if !self.host => self.request(cmd, Instant::now()),
                _ = tick.tick() => self.tick(Instant::now()).await?,
            }
            self.fill();
            let now = Instant::now();
            self.publish(now);
        }
    }
}
