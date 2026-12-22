
// Hold the final record and all later records in the same direction on one
// ordered path. The reverse direction and the second path remain independent.
#[tokio::test]
async fn qa15514_decision_during_rescue() -> ResultType<()> {
    for pin in [false, true] {
        timeout(Duration::from_secs(46), async {
            let (ctrl, mut left) = pair().await?;
            let (mut right, host_end, target) = Lane::open(if pin {
                Duration::from_millis(25)
            } else { Duration::ZERO }).await?;
            let (a, b, other) = Lane::open(if pin {
                Duration::ZERO
            } else { Duration::from_millis(25) }).await?;
            let (a, b, relay, c, d, direct) = if pin {
                (ctrl, host_end, target, a, b, other)
            } else {
                (a, b, other, ctrl, host_end, target)
            };
            let key = secretbox::gen_key();
            let (client, io) = application(&a, false, key.clone(), &[1; 32], &[2; 32])?;
            let (server, host_io) = application(&b, true, key, &[1; 32], &[2; 32])?;
            let mut s = Session {
                client, server, relay, direct,
                controller: router::start_test(io, ID, false, a, Some(c), false),
                host: router::start_test(host_io, ID, true, b, Some(d), false),
            };
            let (blocked, mut seq) = watch::channel(0u64);
            let (release, mut released) = watch::channel(false);
            let proxy = async {
                let mut held = None;
                loop {
                    tokio::select! {
                        change = released.changed(), if held.is_some() => {
                            change?;
                            right.send_raw(held.take().unwrap()).await?;
                        }
                        packet = left.next(), if held.is_none() => {
                            let packet = packet.ok_or_else(|| anyhow!("target controller EOF"))??;
                            let frame = wire::Frame::decode(packet.clone(), &ID)?;
                            if frame.kind == (if pin { wire::COMMIT } else { wire::FINALIZE })
                                && !*released.borrow() {
                                held = Some(packet.to_vec());
                                blocked.send_replace(frame.seq);
                            } else {
                                right.send_raw(packet.to_vec()).await?;
                            }
                        }
                        packet = right.next() => {
                            let packet = packet.ok_or_else(|| anyhow!("target host EOF"))??;
                            left.send_raw(packet.to_vec()).await?;
                        }
                    }
                }
                #[allow(unreachable_code)]
                Ok::<_, hbb_common::anyhow::Error>(())
            };
            let drive = async {
                for lane in [&mut s.relay, &mut s.direct] {
                    lane.trace.wait_for(|t| t.pongs.iter().all(|&n| n > 0)).await?;
                }
                s.exchange(b"key-down:Q", b"screen:1").await?;
                if pin {
                    assert!(s.controller.request(Command::Relay));
                    seq.wait_for(|id| *id > 0).await?;
                    assert!(!s.host.status().pinned && !s.controller.status().pinned);
                    // Hard failure of the unrelated old path cannot undo a
                    // pending PIN whose target is the very same rescue lane.
                    s.direct.task.abort();
                    s.wait_route(false, true, Duration::from_secs(2)).await?;
                    release.send_replace(true);
                    s.wait_pinned().await?;
                    assert_eq!(s.relay.trace.borrow().finalized, *seq.borrow());
                } else {
                    s.direct.fault.send_replace(Fault::PauseBoth);
                    s.wait_route(false, true, IO).await?;
                    s.direct.fault.send_replace(Fault::None);
                    seq.wait_for(|id| *id > 0).await?;
                    assert!(s.controller.status().direct && !s.host.status().direct);
                    s.client.send_raw(b"key-up:Q".to_vec()).await?;
                    s.wait_route(false, true, IO).await?;
                    expect(&mut s.server, b"key-up:Q").await?;
                    // RESCUE and the replay share the ordered relay. Ensure
                    // the peer cancelled before letting FINALIZE through.
                    s.host.status.wait_for(|v| v.state != "switching").await?;
                    let stale = *seq.borrow();
                    release.send_replace(true);
                    s.direct.trace.wait_for(|t| t.finalized == stale).await?;
                    let n = s.direct.trace.borrow().pongs[0];
                    s.direct.trace.wait_for(|t| t.pongs[0] > n).await?;
                    assert!(!s.controller.status().direct && !s.host.status().direct);
                }
                s.exchange(if pin { b"key-up:Q" } else { b"mouse:42" }, b"screen:2").await?;
                assert!(!s.controller.ended() && !s.host.ended());
                println!("QA15514 PASS rescue decision pin={pin}");
                Ok::<_, hbb_common::anyhow::Error>(())
            };
            tokio::select! {
                result = proxy => result,
                result = drive => result,
            }
        }).await??;
    }
    Ok(())
}
