
#[cfg(all(test, target_os = "linux"))]
mod qa15514_lease {
    use super::{
        super::{
            raii::AuthedConnID, session_control, AuthConnType, AuthedConn, SessionKey, AUTHED_CONNS,
        },
        Lease, ACTIVE,
    };
    use crate::{
        lan_route::{live::qa15514_lease_app, tests::pair},
        privacy_mode::{
            active_display, commit_display, get_privacy_mode_conn_id, qa15514_privacy, Commit,
        },
    };
    use hbb_common::{
        anyhow::anyhow,
        sodiumoxide::crypto::secretbox,
        tokio::{
            self,
            sync::mpsc,
            time::{sleep, timeout, Duration},
        },
        ResultType, Stream,
    };
    use std::{
        cell::Cell,
        sync::atomic::{AtomicBool, Ordering},
    };

    const ID: i32 = 15514;
    const SIZE: usize = 96 * 1024;

    // Seed only the authenticated registry. AuthedConnID::new/drop would also
    // manage wake locks, displays and capture. Run in a dedicated test process.
    struct Registration;
    impl Drop for Registration {
        fn drop(&mut self) {
            AUTHED_CONNS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|c| c.conn_id != ID);
        }
    }

    async fn forward(
        mut a: Stream,
        mut b: Stream,
        delay: Duration,
        bytes: &Cell<usize>,
    ) -> ResultType<()> {
        loop {
            let (from_a, packet) = tokio::select! {
                packet = a.next() => (true, packet),
                packet = b.next() => (false, packet),
            };
            let packet = packet.ok_or_else(|| anyhow!("unexpected lane EOF"))??;
            if !delay.is_zero() {
                sleep(delay).await;
            }
            let target = if from_a { &mut b } else { &mut a };
            target.send_raw(packet.to_vec()).await?;
            bytes.set(bytes.get() + packet.len());
        }
    }

    #[tokio::test]
    async fn qa15514_live_lease() -> ResultType<()> {
        timeout(Duration::from_secs(50), async {
            let key = SessionKey {
                peer_id: "qa".into(),
                name: String::new(),
                session_id: 1,
            };
            let (sender, rx) = mpsc::unbounded_channel();
            assert!(AUTHED_CONNS.lock().unwrap().is_empty());
            AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                conn_id: ID,
                conn_type: AuthConnType::Remote,
                session_key: key.clone(),
                sender,
                retiring: false,
                recovery: None,
                printer: false,
            });
            let registration = Registration;
            let entries = Cell::new(0);
            let exits = Cell::new(0);
            let mut lease = Lease::default();
            assert_eq!(ACTIVE.load(Ordering::SeqCst), 0);
            assert!(lease.admit(false, true, || true, async {
                entries.set(entries.get() + 1);
                true
            }).await);

            let privacy = qa15514_privacy::Guard::install(ID);
            assert!(matches!(
                commit_display(ID, false, &AtomicBool::new(false)),
                Commit::Active(implementation) if implementation == qa15514_privacy::KEY
            ));
            let check_privacy = || {
                assert_eq!(active_display(), (ID, qa15514_privacy::KEY.to_owned()));
                assert_eq!(privacy.off_calls(), 0);
            };
            check_privacy();

            let (a, ra) = pair().await?;
            let (rb, b) = pair().await?;
            let (c, da) = pair().await?;
            let (db, d) = pair().await?;
            let app_key = secretbox::gen_key();
            let (mut client, controller) = qa15514_lease_app(a, c, false, app_key.clone())?;
            let (mut server, host) = qa15514_lease_app(b, d, true, app_key)?;
            assert!(client.is_secured() && server.is_secured());

            // Drive the same receive boundary as Connection::_start, not its
            // login, message dispatch, platform cleanup or lock configuration.
            // Only actual application EOF can reach the simulated exit policy.
            let serve = async {
                let _owner = registration;
                let mut next = 1u8;
                loop {
                    let event = session_control::incoming(&mut server, None).await;
                    assert!(host.peer_end().is_none(), "unexpected terminal STOP");
                    let packet = match event {
                        session_control::Incoming::Packet(Some(packet)) => packet?,
                        session_control::Incoming::Packet(None) => break,
                        session_control::Incoming::Retired(_) => panic!("unexpected retirement"),
                    };
                    assert!(packet.len() == SIZE && packet.iter().all(|&b| b == next));
                    server.send_raw(vec![next + 10; SIZE]).await?;
                    next += 1;
                }
                lease.retire(false, true, async {
                    check_privacy();
                    exits.set(exits.get() + 1);
                    true
                }).await;
                assert!(!rx.is_closed() && AuthedConnID::session_reconnected(ID - 1, &key));
                assert!(super::super::protection::release(ID));
                assert_eq!(get_privacy_mode_conn_id(), None);
                assert_eq!(active_display(), (0, String::new()));
                assert_eq!(privacy.off_calls(), 1);
                Ok::<_, hbb_common::anyhow::Error>(next - 1)
            };
            tokio::pin!(serve);

            let relay_bytes = Cell::new(0);
            let direct_bytes = Cell::new(0);
            let mut direct = Box::pin(forward(da, db, Duration::ZERO, &direct_bytes));
            let drive = async {
                let links = [&controller, &host];
                let check = |id: u8, direct: bool, forwarded: usize| {
                    for link in links {
                        let s = link.status();
                        assert!(
                            !link.ended() && s.direct == direct && s.relay_available && !s.pinned,
                            "record {id} direct={direct}: {s:?}"
                        );
                    }
                    assert!(forwarded >= 2 * SIZE, "record {id}: {forwarded} lane bytes");
                    // The registry holds the sole sender. Bound the matching
                    // remote ID from both sides using the host's reconnect test.
                    assert!(!rx.is_closed());
                    assert!(!AUTHED_CONNS.lock().unwrap().iter().any(|c| c.retiring));
                    assert!(AuthedConnID::session_reconnected(ID - 1, &key));
                    assert!(!AuthedConnID::session_reconnected(ID, &key));
                    assert_eq!(ACTIVE.load(Ordering::SeqCst), 1);
                    assert_eq!((entries.get(), exits.get()), (1, 0));
                    check_privacy();
                    println!("QA15514 record={id} direct={direct} bytes={forwarded} lease=1 exits=0 privacy=published off=0");
                };
                for id in 1u8..=3 {
                    let use_direct = id != 2;
                    let bytes = if use_direct { &direct_bytes } else { &relay_bytes };
                    let stage = async {
                        // Resume the same sockets and wait for measured return.
                        if id == 3 {
                            while !links.iter().all(|l| l.status().direct) {
                                sleep(Duration::from_millis(20)).await;
                            }
                        }
                        let before = bytes.get();
                        exchange(&mut client, id).await?;
                        check(id, use_direct, bytes.get() - before);
                        Ok::<_, hbb_common::anyhow::Error>(())
                    };
                    if use_direct {
                        tokio::select! {
                            result = &mut direct => panic!("direct proxy ended: {result:?}"),
                            result = stage => result?,
                        }
                    } else {
                        // Do not poll either direction: this record must be
                        // replayed over relay before the direct pump resumes.
                        stage.await?;
                    }
                }
                drop(direct); // Real socket failure, not a relay preference.
                let before = relay_bytes.get();
                exchange(&mut client, 4).await?;
                check(4, false, relay_bytes.get() - before);
                Ok::<_, hbb_common::anyhow::Error>(())
            };
            tokio::select! {
                biased;
                result = &mut serve => panic!("premature host exit: {result:?}"),
                result = forward(ra, rb, Duration::from_millis(25), &relay_bytes) =>
                    panic!("relay proxy ended: {result:?}"),
                result = drive => result?,
            }
            // Dropping the last proxy above is the positive disconnect control.
            assert_eq!(serve.await?, 4);
            assert!(client.next().await.is_none());
            assert!(rx.is_closed() && !AuthedConnID::session_reconnected(ID - 1, &key));
            assert_eq!(ACTIVE.load(Ordering::SeqCst), 0);
            assert_eq!((entries.get(), exits.get()), (1, 1));
            assert_eq!(privacy.off_calls(), 1);
            println!("QA15514 privacy owner cleared after EOF, off=1");
            println!("QA15514 PASS both lanes lost: application EOF, registry released, exit locks=1");
            Ok(())
        }).await?
    }

    async fn exchange(client: &mut Stream, id: u8) -> ResultType<()> {
        client.send_raw(vec![id; SIZE]).await?;
        let reply = client.next().await.ok_or_else(|| anyhow!("client EOF at record {id}"))??;
        assert!(reply.len() == SIZE && reply.iter().all(|&b| b == id + 10));
        Ok(())
    }
}
