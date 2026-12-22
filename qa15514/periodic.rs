
#[tokio::test]
#[ignore = "wall-clock periodic faults; run separately in the isolated Linux job"]
async fn qa15514_periodic_faults() -> ResultType<()> {
    timeout(Duration::from_secs(175), async {
        let mut s = Session::open().await?;
        s.exchange(b"key-down:A", b"display:A:1").await?;
        let epoch = Instant::now();
        s.direct.fault.send(Fault::PauseBoth).unwrap();
        s.client.send_raw(b"key-up:A".to_vec()).await?;
        s.server.send_raw(b"display:A:2".to_vec()).await?;
        tokio::select! {
            _ = sleep_until(epoch + Duration::from_millis(300)) => {}
            r = s.server.next() => panic!("unexpected transient input: {r:?}"),
            r = s.client.next() => panic!("unexpected transient display: {r:?}"),
        }
        assert!(s.controller.status().direct && s.host.status().direct);
        s.direct.fault.send(Fault::None).unwrap();
        timeout(IO, expect(&mut s.server, b"key-up:A")).await??;
        timeout(IO, expect(&mut s.client, b"display:A:2")).await??;
        assert_eq!(s.relay.counts(), [0, 0]);

        for (key, at, mode, cooldown) in [
            ('B', 60, Fault::PauseController, 10u64),
            ('C', 120, Fault::PauseBoth, 30),
        ] {
            let relay_before = s.relay.counts();
            let due = epoch + Duration::from_secs(at);
            let mut n = 0;
            while Instant::now() < due {
                assert!(s.controller.status().direct && s.host.status().direct);
                s.exchange(
                    format!("mouse:{key}:{n}").as_bytes(),
                    format!("display:{key}:{n}").as_bytes(),
                )
                .await?;
                n += 1;
                sleep_until(due.min(Instant::now() + Duration::from_secs(1))).await;
            }
            s.exchange(
                format!("key-down:{key}").as_bytes(),
                format!("display:{key}:down").as_bytes(),
            )
            .await?;
            assert_eq!(s.relay.counts(), relay_before);
            let release = format!("key-up:{key}");
            let upload: Vec<u8> = (0..2 * wire::CHUNK + 31)
                .map(|i| (i % 251) as u8 ^ key as u8)
                .collect();
            let download: Vec<u8> = upload.iter().map(|&b| !b).collect();
            let direct_before = s.direct.counts();
            let start = Instant::now();
            let resume = start + Duration::from_secs(6);
            s.direct.fault.send(mode).unwrap();
            s.client.send_raw(release.as_bytes().to_vec()).await?;
            s.client.send_raw(upload.clone()).await?;
            s.server.send_raw(download.clone()).await?;
            if mode == Fault::PauseController {
                timeout(Duration::from_secs(2), expect(&mut s.client, &download)).await??;
            }
            assert!(timeout(Duration::from_secs(1), s.server.next())
                .await
                .is_err());
            let switched = tokio::time::timeout_at(resume, async {
                s.wait_route(false, true, IO).await?;
                let switched = Instant::now();
                expect(&mut s.server, release.as_bytes()).await?;
                expect(&mut s.server, &upload).await?;
                if mode == Fault::PauseBoth {
                    expect(&mut s.client, &download).await?;
                }
                // Both file receipts must cross the relay before direct can drain.
                s.exchange(
                    format!("ack:download:{key}").as_bytes(),
                    format!("ack:upload:{key}").as_bytes(),
                )
                .await?;
                let through = s.relay.trace.borrow().last_seq;
                s.relay.trace.wait_for(|t| t.ack >= through).await?;
                Ok::<_, hbb_common::anyhow::Error>(switched)
            })
            .await
            .map_err(|_| anyhow!("{mode:?}: relay recovery exceeded 6s"))??;
            assert_eq!(s.direct.counts()[0], direct_before[0]);
            assert_eq!(s.direct.counts()[1] > direct_before[1], mode == Fault::PauseController);
            sleep_until(resume).await;
            s.direct.fault.send(Fault::None).unwrap();

            // Allow one second for peer agreement and observation. Neither peer
            // may jump back early, even with the old direct DATA flowing again.
            tokio::select! {
                _ = sleep_until(switched + Duration::from_secs(cooldown - 1)) => {}
                _ = s.controller.status.wait_for(|v| v.direct) => panic!("controller left relay early"),
                _ = s.host.status.wait_for(|v| v.direct) => panic!("host left relay early"),
                _ = s.server.next() => panic!("stale upload/input or EOF"),
                _ = s.client.next() => panic!("stale download or EOF"),
            }
            for (old, new) in direct_before.into_iter().zip(s.direct.counts()) {
                assert!(new > old, "direct DATA never drained on {mode:?}");
            }
            let echoes = || {
                [
                    s.direct.trace.borrow().pongs[1],
                    s.relay.trace.borrow().pongs[1],
                ]
            };
            let before = echoes();
            s.wait_route(true, true, Duration::from_secs(12)).await?;
            for (old, new) in before.into_iter().zip(echoes()) {
                assert!(
                    new >= old + super::super::quality::SIZES.len(),
                    "missing comparison echoes on {mode:?}"
                );
            }
            s.exchange(
                format!("fence:{key}").as_bytes(),
                format!("reply:{key}").as_bytes(),
            )
            .await?;
            assert!(!s.controller.ended() && !s.host.ended());
            eprintln!(
                "{mode:?}: relay after {:?}, direct after {:?}",
                switched - start,
                start.elapsed()
            );
        }
        Ok::<_, hbb_common::anyhow::Error>(())
    })
    .await??;
    println!("QA15514 PASS periodic faults");
    Ok(())
}
