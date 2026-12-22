
#[tokio::test]
async fn qa15514_slow_rescue() -> ResultType<()> {
    // Insert a delay line in front of the normal relay fixture. Both readers
    // stay live while frames are in flight. Equal one-way delay makes arrival
    // order also deadline order; bursts incur one delay, not one per packet.
    async fn delay_line(
        mut left: Stream,
        mut right: Stream,
        samples: &mut [Vec<Duration>; 2],
    ) -> ResultType<()> {
        use std::collections::{HashMap, VecDeque};
        let mut flight = VecDeque::<(Instant, bool, wire::Frame)>::new();
        let mut probes = HashMap::new();
        loop {
            let due = flight.front().map_or_else(Instant::now, |p| p.0);
            let (from_host, packet) = tokio::select! {
                biased;
                _ = sleep_until(due), if !flight.is_empty() => {
                    let (_, from_host, frame) = flight.pop_front().unwrap();
                    if frame.kind == wire::PONG {
                        let sent: Instant = probes.remove(&(!from_host, frame.data.clone()))
                            .ok_or_else(|| anyhow!("unmatched slow relay echo"))?;
                        samples[usize::from(from_host)].push(sent.elapsed());
                    }
                    let dst = if from_host { &mut left } else { &mut right };
                    dst.send_raw(frame.encode(&ID)).await?;
                    continue;
                }
                p = left.next() => (false, p),
                p = right.next() => (true, p),
            };
            let frame = wire::Frame::decode(packet.ok_or_else(|| anyhow!("relay EOF"))??, &ID)?;
            let now = Instant::now();
            if frame.kind == wire::PING {
                probes.insert((from_host, frame.data.clone()), now);
            }
            flight.push_back((now + Duration::from_millis(600), from_host, frame));
        }
    }

    timeout(Duration::from_secs(22), async {
        let (a, left) = pair().await?;
        let (right, b, relay) = Lane::open(Duration::ZERO).await?;
        let (c, d, direct) = Lane::open(Duration::ZERO).await?;
        let key = secretbox::gen_key();
        let (client, client_io) = application(&a, false, key.clone(), &[1; 32], &[2; 32])?;
        let (server, server_io) = application(&b, true, key, &[1; 32], &[2; 32])?;
        let mut s = Session {
            client,
            server,
            controller: router::start_test(client_io, ID, false, a, Some(c), false),
            host: router::start_test(server_io, ID, true, b, Some(d), false),
            direct,
            relay,
        };
        let exercise = async {
            s.relay.trace.wait_for(|t| t.pongs.iter().all(|&n| n >= 2)).await?;
            // The same responsive but non-fresh relay must fail the stricter
            // voluntary PIN check while direct is healthy.
            assert!(s.controller.request(Command::Relay));
            s.controller.status.wait_for(|v| v.state == "no_relay").await?;
            assert_eq!(s.relay.trace.borrow().accepted, 0);
            s.wait_route(true, true, IO).await?;
            s.exchange(b"key-down:M", b"display:1").await?;
            assert_eq!(s.relay.counts(), [0, 0]);

            let before = s.direct.counts();
            s.direct.fault.send(Fault::PauseBoth).unwrap();
            let stalled = Instant::now();
            let keys: [&[u8]; 2] = [b"mouse:move:14:53", b"key-up:M"];
            let replies: [&[u8]; 2] = [b"display:2", b"display:3"];
            for (key, reply) in keys.into_iter().zip(replies) {
                s.client.send_raw(key.to_vec()).await?;
                s.server.send_raw(reply.to_vec()).await?;
            }
            s.wait_route(false, true, IO).await?;
            for (key, reply) in keys.into_iter().zip(replies) {
                expect(&mut s.server, key).await?;
                expect(&mut s.client, reply).await?;
            }
            assert!(stalled.elapsed() < IO);
            assert_eq!(s.direct.counts(), before);
            assert!(!s.direct.task.is_finished());
            assert!(s.relay.counts().iter().all(|&n| n > 0));
            assert!(!s.controller.status().pinned && !s.host.status().pinned);
            // Drain the original direct packets; the next records must still
            // arrive exactly once on the same encrypted application streams.
            s.direct.fault.send(Fault::None).unwrap();
            while s.direct.counts().into_iter().zip(before).any(|(n, old)| n <= old) {
                sleep(Duration::from_millis(10)).await;
            }
            s.exchange(b"mouse:up", b"display:4").await?;
            assert!(!s.controller.ended() && !s.host.ended());
            Ok::<_, hbb_common::anyhow::Error>(())
        };
        let mut samples = [Vec::new(), Vec::new()];
        tokio::select! {
            result = delay_line(left, right, &mut samples) => result?,
            result = exercise => result?,
        }
        for mut rtts in samples {
            eprintln!("slow relay matched RTTs: {rtts:?}");
            assert!(rtts.len() >= 4);
            rtts.sort_unstable();
            assert!(rtts[0] >= Duration::from_millis(1150));
            assert!(rtts[rtts.len() / 2] < Duration::from_millis(1600));
        }
        Ok::<_, hbb_common::anyhow::Error>(())
    })
    .await??;
    println!("QA15514 PASS slow relay");
    Ok(())
}
