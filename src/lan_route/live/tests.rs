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
}

struct Lane {
    fault: watch::Sender<Fault>,
    pongs: watch::Receiver<[bool; 2]>,
    forwarded: Arc<[AtomicUsize; 2]>,
    task: JoinHandle<ResultType<()>>,
}

impl Lane {
    async fn open(delay: Duration) -> ResultType<(Stream, Stream, Self)> {
        let (controller, mut left) = pair().await?;
        let (mut right, host) = pair().await?;
        let (fault, mut changes) = watch::channel(Fault::None);
        let (confirmed, pongs) = watch::channel([false; 2]);
        let forwarded = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let counts = forwarded.clone();
        let task = tokio::spawn(async move {
            let mut first_chunk = None;
            loop {
                let mode = *changes.borrow_and_update();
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
                if frame.kind == wire::PONG {
                    confirmed.send_modify(|seen| seen[usize::from(from_host)] = true);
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
                pongs,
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
                lane.pongs.wait_for(|seen| *seen == [true, true]).await?;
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
