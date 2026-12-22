//! Exercise the production router and encrypted application framing. The proxy
//! terminates only the outer transport, never the application's secret stream.
use super::super::tests::pair;
use super::{application, router, wire, Command, Link};
use hbb_common::{
    anyhow::anyhow,
    sodiumoxide::crypto::secretbox,
    tokio::{
        self,
        sync::watch,
        task::JoinHandle,
        time::{sleep, sleep_until, timeout, Duration, Instant},
    },
    ResultType, Stream,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const ID: [u8; 16] = [2; 16];
const IO: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    PauseController,
    PauseBoth,
    Duplicate,
    CutMidFile,
    LoseAccept,
    CutCommit,
    HoldConfirmed,
    BlockData,
}

#[derive(Clone, Copy, Default)]
struct Trace {
    pongs: [usize; 2],
    lost_accept: bool,
    accepted: u64,
    cut_commit: u64,
    held_confirmed: u64,
    confirmed_fenced: bool,
    finalized: u64,
    blocked: usize,
    // Controller-to-host DATA and its cumulative receipt in the reverse direction.
    bytes: usize,
    last_seq: u64,
    beyond_pipe: Option<u64>,
    ack: u64,
}

struct Lane {
    fault: watch::Sender<Fault>,
    trace: watch::Receiver<Trace>,
    forwarded: Arc<[AtomicUsize; 2]>,
    task: JoinHandle<ResultType<()>>,
}

impl Lane {
    async fn open(delay: Duration) -> ResultType<(Stream, Stream, Self)> {
        let (controller, mut left) = pair().await?;
        let (mut right, host) = pair().await?;
        let (fault, mut changes) = watch::channel(Fault::None);
        let (observed, trace) = watch::channel(Trace::default());
        let forwarded = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let counts = forwarded.clone();
        let task = tokio::spawn(async move {
            let mut first_chunk = None;
            let mut held = None;
            let mut released = false;
            let mut fence_ping = None;
            loop {
                let mode = *changes.borrow_and_update();
                if mode != Fault::HoldConfirmed {
                    if let Some(packet) = held.take() {
                        // Re-encrypt the delayed inner record on the same socket,
                        // independently of any new packet arriving on this lane.
                        left.send_raw(packet).await?;
                        released = true;
                    }
                }
                // Stop reading the paused direction, rather than discard bytes
                // or freeze the reverse direction behind a sleeping writer.
                let (from_host, packet) = tokio::select! {
                    biased;
                    changed = changes.changed() => {
                        changed?;
                        continue;
                    }
                    p = left.next(), if !matches!(mode, Fault::PauseBoth | Fault::PauseController)
                        && first_chunk.is_none() => (false, p),
                    p = right.next(), if mode != Fault::PauseBoth => (true, p),
                };
                let packet = packet.ok_or_else(|| anyhow!("lane closed"))??;
                let frame = wire::Frame::decode(packet.clone(), &ID)?;
                if mode == Fault::LoseAccept && from_host && frame.kind == wire::ACCEPT {
                    observed.send_modify(|t| t.lost_accept = true);
                    continue;
                }
                if mode == Fault::CutCommit && !from_host && frame.kind == wire::COMMIT {
                    observed.send_modify(|t| t.cut_commit = frame.seq);
                    return Ok(());
                }
                if mode == Fault::HoldConfirmed && from_host && frame.kind == wire::CONFIRMED {
                    if held.is_none() {
                        held = Some(packet.to_vec());
                        observed.send_modify(|t| t.held_confirmed = frame.seq);
                    }
                    continue;
                }
                let blocked = mode == Fault::BlockData && frame.kind == wire::DATA;
                observed.send_modify(|t| {
                    if from_host {
                        t.ack = t.ack.max(frame.ack);
                    } else if frame.kind == wire::DATA {
                        t.bytes += frame.data.len();
                        t.last_seq = frame.seq;
                        if t.bytes > super::PIPE {
                            t.beyond_pipe.get_or_insert(frame.seq);
                        }
                    }
                    if blocked {
                        t.blocked += 1;
                    }
                });
                if blocked {
                    continue;
                }
                if from_host && first_chunk.is_some_and(|seq| frame.ack >= seq) {
                    // Only cut once the host has consumed a prefix of the file.
                    // Do not forward its ACK: replay must also handle that prefix.
                    return Ok(());
                }
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                let target = if from_host { &mut left } else { &mut right };
                target.send_raw(packet.to_vec()).await?;
                if from_host && frame.kind == wire::ACCEPT {
                    observed.send_modify(|t| t.accepted = frame.seq);
                } else if !from_host && frame.kind == wire::FINALIZE {
                    observed.send_modify(|t| t.finalized = frame.seq);
                }
                // A matching PONG proves the controller processed the preceding
                // delayed confirmation, without sleeping or injecting a probe.
                if released && from_host && frame.kind == wire::PING {
                    fence_ping = Some(frame.data.clone());
                } else if !from_host
                    && frame.kind == wire::PONG
                    && fence_ping.as_ref() == Some(&frame.data)
                {
                    released = false;
                    fence_ping = None;
                    observed.send_modify(|t| t.confirmed_fenced = true);
                }
                if frame.kind == wire::PONG {
                    observed.send_modify(|t| t.pongs[usize::from(from_host)] += 1);
                } else if frame.kind == wire::DATA {
                    let count = &counts[usize::from(from_host)];
                    count.fetch_add(1, Ordering::Relaxed);
                    if mode == Fault::CutMidFile && !from_host {
                        first_chunk = Some(frame.seq);
                    } else if mode == Fault::Duplicate {
                        // Repeat the route record, with a fresh outer nonce.
                        sleep(Duration::from_millis(30)).await;
                        target.send_raw(packet.to_vec()).await?;
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });
        Ok((
            controller,
            host,
            Self {
                fault,
                trace,
                forwarded,
                task,
            },
        ))
    }

    fn counts(&self) -> [usize; 2] {
        std::array::from_fn(|i| self.forwarded[i].load(Ordering::Relaxed))
    }
}

struct Session {
    client: Stream,
    server: Stream,
    controller: Link,
    host: Link,
    direct: Lane,
    relay: Lane,
}

impl Session {
    async fn open() -> ResultType<Self> {
        timeout(IO, async {
            let (a, b, relay) = Lane::open(Duration::from_millis(25)).await?;
            let (c, d, direct) = Lane::open(Duration::ZERO).await?;
            let key = secretbox::gen_key();
            let (client, client_io) = application(&a, false, key.clone(), &[1; 32], &[2; 32])?;
            let (server, server_io) = application(&b, true, key, &[1; 32], &[2; 32])?;
            assert!(client.is_secured() && server.is_secured());
            let controller = router::start_test(client_io, ID, false, a, Some(c), false);
            let host = router::start_test(server_io, ID, true, b, Some(d), false);
            let mut session = Self {
                client,
                server,
                controller,
                host,
                direct,
                relay,
            };
            // relay_available initially means socket present, not a fresh RTT.
            // PIN must follow a PONG on the same ordered stream to the host.
            for lane in [&mut session.relay, &mut session.direct] {
                lane.trace.wait_for(|t| t.pongs.iter().all(|&n| n > 0)).await?;
            }
            session.wait_route(true, true, IO).await?;
            Ok(session)
        })
        .await?
    }

    async fn wait_route(&self, direct: bool, standby: bool, limit: Duration) -> ResultType<()> {
        timeout(limit, async {
            loop {
                let peers = [self.controller.status(), self.host.status()];
                if peers
                    .iter()
                    .all(|s| s.direct == direct && s.relay_available == standby)
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow!(
                "route timeout: {:?}, {:?}",
                self.controller.status(),
                self.host.status()
            )
        })
    }

    async fn wait_pinned(&mut self) -> ResultType<()> {
        timeout(IO, async {
            // Direct EOF can move the host to relay before FINALIZE arrives.
            // Wait for the preference as well as the active route at each end.
            self.relay.trace.wait_for(|t| t.finalized != 0).await?;
            for link in [&mut self.controller, &mut self.host] {
                link.status
                    .wait_for(|s| s.pinned && !s.direct && s.relay_available)
                    .await?;
            }
            Ok(())
        })
        .await?
    }

    // Distinct application records fence earlier writes in both directions. A
    // duplicated or reordered chunk must not consume the next application nonce.
    async fn exchange(&mut self, key: &[u8], reply: &[u8]) -> ResultType<()> {
        let (a, b) = (self.direct.counts(), self.relay.counts());
        let direct = self.controller.status().direct;
        timeout(IO, async {
            self.client.send_raw(key.to_vec()).await?;
            self.server.send_raw(reply.to_vec()).await?;
            expect(&mut self.server, key).await?;
            expect(&mut self.client, reply).await
        })
        .await??;
        let (before, after) = if direct {
            (a, self.direct.counts())
        } else {
            (b, self.relay.counts())
        };
        assert!(after[0] > before[0] && after[1] > before[1]);
        Ok(())
    }
}

async fn expect(peer: &mut Stream, payload: &[u8]) -> ResultType<()> {
    let got = peer
        .next()
        .await
        .ok_or_else(|| anyhow!("unexpected application EOF"))??;
    assert_eq!(got.len(), payload.len());
    assert!(got.as_ref() == payload, "application payload changed");
    Ok(())
}

#[tokio::test]
async fn brief_one_way_and_two_way_stalls_recover_on_direct() -> ResultType<()> {
    for (mode, seconds) in [(Fault::PauseController, 1), (Fault::PauseBoth, 3)] {
        let mut s = Session::open().await?;
        s.direct.fault.send(mode).unwrap();
        timeout(IO, async {
            s.client.send_raw(b"key-down:A".to_vec()).await?;
            s.server.send_raw(b"display:1".to_vec()).await?;
            if mode == Fault::PauseController {
                expect(&mut s.client, b"display:1").await?;
            }
            assert!(timeout(Duration::from_secs(seconds), s.server.next())
                .await
                .is_err());
            assert!(s.controller.status().direct && s.host.status().direct);
            s.direct.fault.send(Fault::None).unwrap();
            expect(&mut s.server, b"key-down:A").await?;
            if mode == Fault::PauseBoth {
                expect(&mut s.client, b"display:1").await?;
            }
            s.exchange(b"key-up:A", b"display:2").await
        })
        .await??;
        assert_eq!(s.relay.counts(), [0, 0]);
    }
    Ok(())
}

#[tokio::test]
async fn stalled_direct_replays_over_relay_then_wins_measured_return() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.exchange(b"key-down:B", b"display:1").await?;
    s.direct.fault.send(Fault::PauseBoth).unwrap();
    let start = Instant::now();
    timeout(IO, async {
        s.client.send_raw(b"key-up:B".to_vec()).await?;
        s.server.send_raw(b"display:2".to_vec()).await?;
        sleep_until(start + Duration::from_secs(5)).await;
        s.wait_route(false, true, IO).await?;
        expect(&mut s.server, b"key-up:B").await?;
        expect(&mut s.client, b"display:2").await
    })
    .await??;
    assert!(s.relay.counts().iter().all(|&n| n > 0));
    // The original DATA is still queued on the authenticated direct sockets.
    s.direct.fault.send(Fault::None).unwrap();
    s.exchange(b"key-down:C", b"display:3").await?;
    s.wait_route(true, true, Duration::from_secs(25)).await?;
    // Allow a heartbeat interval of slack before the 4s watchdog + 10s cooldown.
    assert!(start.elapsed() >= Duration::from_secs(13));
    s.exchange(b"key-up:C", b"display:4").await
}

#[tokio::test]
async fn delayed_duplicates_on_the_same_lane_are_not_delivered_twice() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.direct.fault.send(Fault::Duplicate).unwrap();
    s.exchange(b"key-down:D", b"display:1").await?;
    s.exchange(b"key-up:D", b"display:2").await?;
    assert!(s.direct.counts().iter().all(|&n| n >= 3));
    s.direct.fault.send(Fault::None).unwrap();
    s.exchange(b"key-down:E", b"display:3").await
}

#[tokio::test]
async fn direct_eof_mid_record_replays_only_missing_file_bytes() -> ResultType<()> {
    let mut s = Session::open().await?;
    let file: Vec<u8> = (0..(17 * wire::CHUNK + 31))
        .map(|i| (i % 251) as u8)
        .collect();
    s.direct.fault.send(Fault::CutMidFile).unwrap();
    timeout(IO, async {
        tokio::try_join!(s.client.send_raw(file.clone()), expect(&mut s.server, &file))
    })
    .await??;
    timeout(IO, &mut s.direct.task).await???;
    assert_eq!(s.direct.counts()[0], 1);
    assert!(s.relay.counts()[0] > 1);
    s.wait_route(false, true, IO).await?;
    s.exchange(b"file:end", b"file:accepted").await
}

#[tokio::test]
async fn manual_relay_pins_the_session_and_preserves_input_order() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.exchange(b"key-down:F", b"display:1").await?;
    assert!(s.controller.request(Command::Relay));
    s.wait_route(false, true, IO).await?;
    timeout(IO, s.host.status.wait_for(|s| s.pinned)).await??;
    assert!(s.controller.status().pinned && s.host.status().pinned);
    s.exchange(b"key-up:F", b"display:2").await
}

#[tokio::test]
async fn missing_standby_does_not_switch_and_losing_both_lanes_closes_apps() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.relay.task.abort();
    s.wait_route(true, false, IO).await?;
    assert!(s.controller.request(Command::Relay));
    s.exchange(b"key-down:G", b"display:1").await?;
    timeout(IO, s.controller.status.wait_for(|s| s.state == "no_relay")).await??;
    assert!(s.controller.status().direct && s.host.status().direct);
    assert!(!s.controller.status().pinned);
    s.exchange(b"key-up:G", b"display:2").await?;
    s.direct.task.abort();
    let (a, b) = timeout(IO, async { tokio::join!(s.client.next(), s.server.next()) }).await?;
    assert!(
        a.is_none() && b.is_none(),
        "expected EOF on both applications"
    );
    Ok(())
}

#[tokio::test]
async fn closing_requester_releases_handoff_even_with_a_retained_observer() -> ResultType<()> {
    let mut s = Session::open().await?;
    assert!(!s.host.ended());
    let observer = s.host.clone();
    let (close, ()) = timeout(IO, async {
        tokio::join!(s.controller.interrupt(""), observer.closed())
    }).await?;
    close?;
    assert!(s.host.ended());
    assert_eq!(s.host.peer_end().as_deref(), Some(""));
    assert!(timeout(IO, s.server.next()).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn lost_pin_accept_does_not_commit_either_peer_to_relay() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.exchange(b"key-down:H", b"display:1").await?;
    s.relay.fault.send(Fault::LoseAccept).unwrap();
    assert!(s.controller.request(Command::Relay));
    timeout(IO, s.relay.trace.wait_for(|t| t.lost_accept)).await??;
    let after_decision = Instant::now() + Duration::from_millis(3200);
    timeout(IO, s.controller.status.wait_for(|s| s.state == "no_relay")).await??;
    sleep_until(after_decision).await;
    for link in [&s.controller, &s.host] {
        assert!(link.status().direct && !link.status().pinned);
    }
    s.relay.task.abort();
    s.wait_route(true, false, IO).await?;
    assert!(!s.controller.status().pinned && !s.host.status().pinned);
    s.exchange(b"key-up:H", b"display:2").await
}

#[tokio::test]
async fn relay_cut_at_commit_after_accept_keeps_input_on_direct() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.exchange(b"key-down:K", b"display:1").await?;
    s.relay.fault.send(Fault::CutCommit).unwrap();
    assert!(s.controller.request(Command::Relay));
    timeout(IO, &mut s.relay.task).await???;
    let t = *s.relay.trace.borrow();
    assert_ne!(t.accepted, 0);
    assert_eq!(t.cut_commit, t.accepted);
    s.wait_route(true, false, IO).await?;
    assert!(!s.controller.status().pinned && !s.host.status().pinned);
    s.exchange(b"mouse:move:11:23", b"display:2").await?;
    s.exchange(b"key-up:K", b"display:3").await?;
    assert_eq!(s.relay.counts(), [0, 0]);
    Ok(())
}

#[tokio::test]
async fn expired_confirmation_is_ignored_before_retry_on_the_same_relay() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.relay.fault.send(Fault::HoldConfirmed).unwrap();
    assert!(s.controller.request(Command::Relay));
    timeout(IO, s.relay.trace.wait_for(|t| t.held_confirmed != 0)).await??;
    let old = s.relay.trace.borrow().held_confirmed;
    assert_eq!(old, s.relay.trace.borrow().accepted);
    timeout(IO, s.controller.status.wait_for(|s| s.state == "no_relay")).await??;
    s.wait_route(true, true, IO).await?;
    assert!(!s.controller.status().pinned && !s.host.status().pinned);
    s.exchange(b"key-down:L", b"display:1").await?;

    s.relay.fault.send(Fault::None).unwrap();
    timeout(IO, s.relay.trace.wait_for(|t| t.confirmed_fenced)).await??;
    assert_eq!(s.relay.trace.borrow().finalized, 0);
    for link in [&s.controller, &s.host] {
        assert!(link.status().direct && !link.status().pinned);
    }
    s.exchange(b"mouse:move:17:45", b"display:2").await?;
    assert_eq!(s.relay.counts(), [0, 0]);
    assert!(s.controller.request(Command::Relay));
    s.wait_pinned().await?;
    let retry = *s.relay.trace.borrow();
    assert!(retry.accepted > old);
    assert_eq!(retry.finalized, retry.accepted);
    s.exchange(b"key-up:L", b"display:3").await
}

#[tokio::test]
async fn losing_a_finalized_pinned_relay_closes_instead_of_reviving_direct() -> ResultType<()> {
    let mut s = Session::open().await?;
    assert!(s.controller.request(Command::Relay));
    s.wait_pinned().await?;
    assert_ne!(s.relay.trace.borrow().finalized, 0);
    s.exchange(b"mouse:move:33:40", b"display:1").await?;
    s.relay.task.abort();
    let (a, b) = timeout(IO, async { tokio::join!(s.client.next(), s.server.next()) }).await?;
    assert!(
        a.is_none() && b.is_none(),
        "pinned relay loss must end both apps"
    );
    assert!(!s.controller.status().direct && !s.host.status().direct);
    assert_eq!(s.direct.counts(), [0, 0]);
    Ok(())
}

// 13 MiB, in individually framed records. This exceeds even 256 full-size
// delivery chunks, without depending on a single very large packet being legal.
const RECORDS: u8 = 26;
const RECORD_BYTES: usize = 512 * 1024;

async fn write_records(client: &mut Stream) -> ResultType<()> {
    for n in 0..RECORDS {
        client.send_raw(vec![n; RECORD_BYTES]).await?;
    }
    Ok(())
}

async fn fill_window(
    trace: &mut watch::Receiver<Trace>,
    writing: impl std::future::Future<Output = ResultType<()>>,
) -> ResultType<()> {
    // A full 4 MiB replay window has less than one free CHUNK. The caller
    // keeps the pinned write alive so no partially written record is cancelled.
    tokio::select! {
        result = writing => panic!("writer did not backpressure: {result:?}"),
        ready = trace.wait_for(|t| t.bytes + wire::CHUNK > 4 * 1024 * 1024) => {
            ready?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn paused_application_resumes_beyond_delivery_capacity_with_cumulative_ack() -> ResultType<()> {
    let mut s = Session::open().await?;
    timeout(Duration::from_secs(20), async {
        let writing = write_records(&mut s.client);
        tokio::pin!(writing);
        fill_window(&mut s.direct.trace, &mut writing).await?;
        assert!(timeout(Duration::from_millis(750), &mut writing).await.is_err());
        let paused = *s.direct.trace.borrow();
        // Nothing has read the server application yet. Acknowledging beyond
        // the pipe here would recycle the sender's credit into a full queue.
        assert!(paused.ack > 0 && paused.ack < paused.beyond_pipe.unwrap());
        let reading = async {
            for n in 0..RECORDS {
                expect(&mut s.server, &vec![n; RECORD_BYTES]).await?;
            }
            Ok::<_, hbb_common::anyhow::Error>(())
        };
        tokio::try_join!(writing, reading)?;
        let through = s.direct.trace.borrow().last_seq;
        assert!(through > 256);
        s.direct.trace.wait_for(|t| t.ack == through).await?;
        Ok::<_, hbb_common::anyhow::Error>(())
    })
    .await??;
    assert_eq!(s.relay.counts(), [0, 0]);
    s.exchange(b"file:end", b"file:accepted").await
}

#[tokio::test]
async fn explicit_interrupt_stops_a_full_window_despite_retained_link() -> ResultType<()> {
    let mut s = Session::open().await?;
    let retained = s.controller.clone();
    s.direct.fault.send(Fault::BlockData).unwrap();
    timeout(IO, async {
        let writing = write_records(&mut s.client);
        tokio::pin!(writing);
        fill_window(&mut s.direct.trace, &mut writing).await?;
        let full = *s.direct.trace.borrow();
        assert_eq!(full.ack, 0);
        assert!(full.blocked > 0);
        let reason = "operator ended session";
        timeout(Duration::from_secs(2), s.controller.interrupt(reason)).await??;
        // Restore DATA even if the proxy has already seen EOF. Neither a
        // retained observer nor renewed connectivity may revive queued input.
        s.direct.fault.send_replace(Fault::None);
        retained.commands.closed().await;
        assert!(writing.await.is_err());
        assert!(s.server.next().await.is_none());
        assert_eq!(s.host.peer_end().as_deref(), Some(reason));
        assert_eq!(s.direct.trace.borrow().bytes, full.bytes);
        Ok::<_, hbb_common::anyhow::Error>(())
    })
    .await??;
    assert!(!retained.request(Command::Relay));
    assert_eq!(s.relay.counts(), [0, 0], "replayed after interrupt");
    assert_eq!(s.direct.counts(), [0, 0]);
    Ok(())
}

#[tokio::test]
async fn both_silent_lanes_recover_before_the_progress_deadline() -> ResultType<()> {
    let mut s = Session::open().await?;
    s.direct.fault.send(Fault::PauseBoth).unwrap();
    s.relay.fault.send(Fault::PauseBoth).unwrap();
    timeout(Duration::from_secs(22), async {
        s.client.send_raw(b"key-down:I".to_vec()).await?;
        s.server.send_raw(b"display:1".to_vec()).await?;
        tokio::select! {
            _ = sleep(Duration::from_secs(14)) => {},
            result = s.server.next() => panic!("server ended or delivered early: {result:?}"),
            result = s.client.next() => panic!("client ended or delivered early: {result:?}"),
        }
        s.direct.fault.send(Fault::None).unwrap();
        s.relay.fault.send(Fault::None).unwrap();
        expect(&mut s.server, b"key-down:I").await?;
        expect(&mut s.client, b"display:1").await
    })
    .await??;
    s.exchange(b"key-up:I", b"display:2").await
}

#[tokio::test]
async fn healthy_heartbeats_and_repeated_failovers_cannot_extend_unacked_data() -> ResultType<()> {
    let mut s = Session::open().await?;
    for lane in [&s.direct, &s.relay] {
        lane.fault.send(Fault::BlockData).unwrap();
    }
    let start = Instant::now();
    timeout(Duration::from_secs(29), async {
        s.client.send_raw(b"key-down:J".to_vec()).await?;
        tokio::select! {
            _ = sleep(Duration::from_secs(24)) => {},
            result = s.client.next() => panic!("client ended early: {result:?}"),
            result = s.server.next() => panic!("server ended early: {result:?}"),
        }
        for lane in [&s.direct, &s.relay] {
            let t = *lane.trace.borrow();
            assert!(t.pongs.iter().all(|&n| n >= 10), "heartbeats stopped");
            assert!(t.blocked >= 2, "DATA was not retried on both lanes");
            assert_eq!(t.ack, 0);
        }
        let (client, server) = tokio::join!(s.client.next(), s.server.next());
        assert!(client.is_none() && server.is_none());
        Ok::<_, hbb_common::anyhow::Error>(())
    })
    .await??;
    assert!(start.elapsed() >= Duration::from_secs(25));
    Ok(())
}
