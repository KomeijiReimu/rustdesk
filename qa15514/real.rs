
// Appended to src/lan_route/live.rs only in the isolated QA checkout.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn qa15514_lease_app(
    relay: Stream, direct: Stream, host: bool, key: secretbox::Key,
) -> ResultType<(Stream, Link)> {
    let (app, io) = application(&relay, host, key, &[1; 32], &[2; 32])?;
    Ok((app, router::start_test(io, [2; 16], host, relay, Some(direct), false)))
}

#[cfg(all(test, target_os = "linux"))]
mod qa15514 {
    use super::*;
    use crate::lan_route::{network, receive, upgrade, Controller, Upgrade};
    use base::message_proto::LoginRequest;
    use hbb_common::{config::Config, tokio};
    use std::{
        collections::VecDeque,
        net::Ipv4Addr,
        os::unix::fs::MetadataExt,
        process::Command as Process,
        sync::{atomic::{AtomicUsize, Ordering}, Arc},
        time::{SystemTime, UNIX_EPOCH},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{tcp::{OwnedReadHalf, OwnedWriteHalf}, TcpListener, TcpStream},
        time::{sleep, sleep_until},
    };

    const IP: Ipv4Addr = Ipv4Addr::new(192, 168, 145, 14);
    const SERVER: &str = "127.0.0.1:21116";
    const SIZE: usize = 2 * wire::CHUNK + 317;

    // Never change filtering or settings outside this disposable namespace.
    fn isolated() -> ResultType<()> {
        let ns = std::fs::metadata("/run/netns/qa15514")?;
        let here = std::fs::metadata("/proc/self/ns/net")?;
        assert_eq!((ns.dev(), ns.ino()), (here.dev(), here.ino()));
        assert_eq!(network::interfaces(), [IP]);
        Ok(())
    }

    fn filter(args: &[&str]) -> ResultType<String> {
        let out = Process::new("sudo").args(["-n", "iptables", "-w", "2"]).args(args).output()?;
        ensure!(out.status.success(), "iptables: {}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8(out.stdout)?)
    }

    fn udp(cut: bool) -> ResultType<()> {
        let ip = IP.to_string();
        if !cut {
            let stats = filter(&["-nvxL", "INPUT"])?;
            let drops: usize = stats.lines().find(|line| line.contains("DROP"))
                .and_then(|line| line.split_whitespace().next())
                .ok_or_else(|| anyhow!("missing UDP drop counter: {stats}"))?.parse()?;
            ensure!(drops > 0, "UDP cut intercepted no packets");
            println!("QA15514 dropped_udp={drops}");
        }
        // Local delivery to the dummy address traverses lo. INPUT drops are
        // silent to senders; OUTPUT rejection would simulate a socket error.
        filter(&[if cut { "-I" } else { "-D" }, "INPUT", "-p", "udp", "-s", &ip, "-d", &ip, "-j", "DROP"])?;
        Ok(())
    }

    // One local grant only. After the initial exchange the listener closes:
    // restoration must use the retained DTLS association, not a fresh login.
    async fn grant(listener: TcpListener, issuer: sign::SecretKey) -> ResultType<()> {
        let (mut socket, _) = listener.accept().await?;
        let (key, signer) = sign::gen_keypair();
        let expires = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 300;
        let mut cert = b"RDLP0001".to_vec();
        cert.extend(key.0);
        cert.extend(expires.to_be_bytes());
        let body = [b"RustDesk/LAN/cert/v1\0".as_slice(), &cert[8..]].concat();
        cert.extend_from_slice(&sign::sign(&body, &issuer)[..64]);
        socket.write_all(&cert).await?;
        let mut digest = [0; 32];
        socket.read_exact(&mut digest).await?;
        let allow = [b"RustDesk/LAN/allow/v1\0".as_slice(), &digest].concat();
        socket.write_all(&sign::sign(&allow, &signer)[..64]).await?;
        Ok(())
    }

    // A byte-only TCP relay: no knowledge of keys, framing or live-route ACKs.
    // Count ciphertext independently of Status to verify the selected path.
    async fn forward(mut rx: OwnedReadHalf, mut tx: OwnedWriteHalf, bytes: Arc<AtomicUsize>) -> ResultType<()> {
        let mut buf = vec![0; 128 * 1024];
        loop {
            let n = rx.read(&mut buf).await?;
            if n == 0 { return Ok(()); }
            sleep(Duration::from_millis(30)).await;
            bytes.fetch_add(n, Ordering::Relaxed);
            tx.write_all(&buf[..n]).await?;
        }
    }

    async fn relay() -> ResultType<(Stream, Stream, Arc<AtomicUsize>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let client = TcpStream::connect(addr).await?;
        let (left, _) = listener.accept().await?;
        let server = TcpStream::connect(addr).await?;
        let (right, _) = listener.accept().await?;
        for socket in [&left, &right, &client, &server] { socket.set_nodelay(true)?; }
        let (lr, lw) = left.into_split();
        let (rr, rw) = right.into_split();
        let bytes = Arc::new(AtomicUsize::new(0));
        tokio::spawn(forward(lr, rw, bytes.clone()));
        tokio::spawn(forward(rr, lw, bytes.clone()));
        let mut client = Stream::from(client, addr);
        let mut server = Stream::from(server, addr);
        let key = secretbox::gen_key();
        client.set_key(key.clone());
        server.set_key(key);
        Ok((client, server, bytes))
    }

    async fn open(client: &mut Stream, server: &mut Stream) -> ResultType<[Link; 2]> {
        let (root, issuer) = sign::gen_keypair();
        let key = crate::encode64(root.0);
        Config::set_option("key".into(), key.clone());
        Config::set_option("custom-rendezvous-server".into(), SERVER.into());
        let scope = Scope::new(SERVER);
        let host_policy = Policy::new(scope.clone(), &key, true).expect("host policy");
        let client_policy = Policy::new(scope.clone(), &key, false).expect("controller policy");
        assert!(host_policy.allows_direct().await && client_policy.allows_direct().await);
        let negotiation = Controller::new(client, &key, true, SERVER).expect("LAN challenge");
        let login = LoginRequest { lan_challenge: negotiation.challenge(), lan_quality: true, ..Default::default() };
        let listener = TcpListener::bind("127.0.0.1:21121").await?;
        let (mut delay, mut deferred) = (None, None);
        // Both production paths call Candidate::open and prove before COMMIT.
        let ((), host_path, client_path) = tokio::try_join!(
            grant(listener, issuer),
            upgrade(server, &scope, &login, true, &mut delay, &mut deferred, 5000),
            async {
                let offer = receive(client).await?;
                ensure!(offer.lan_route().retain_relay, "relay not retained");
                negotiation.answer(client, offer.lan_route().clone(), true).await
            }
        )?;
        let (Upgrade::Retained(a), Upgrade::Retained(b)) = (host_path, client_path) else {
            return Err(anyhow!("expected two retained WebRTC paths"));
        };
        let (Stream::WebRTC(h), Stream::WebRTC(c)) = (&a, &b) else { unreachable!() };
        let (local, remote) = h.lan_pair().await?;
        assert_eq!(c.lan_pair().await?, (remote, local));
        assert_eq!((*local.ip(), *remote.ip()), (IP, IP));
        assert_eq!(h.remote_dtls_fingerprint().await?, c.local_dtls_fingerprint().await?);
        assert!(a.is_secured() && b.is_secured());
        println!("QA15514 retained verified DTLS {local} <-> {remote}");

        let mut pending = VecDeque::new();
        let mut prelude = Message::new();
        prelude.set_test_delay(Default::default());
        client.send(&prelude).await?;
        let (host_link, client_link) = tokio::try_join!(
            host(server, host_policy, Some(a), &mut pending, false),
            async {
                let marker = receive(client).await?;
                controller(client, client_policy, Some(b), marker.live_route_start(), false).await
            }
        )?;
        assert_eq!(pending.pop_front(), Some(prelude));
        assert!(pending.is_empty() && client.is_secured() && server.is_secured());
        Ok([host_link, client_link])
    }

    struct Session {
        client: Stream,
        server: Stream,
        links: [Link; 2],
        tcp: Arc<AtomicUsize>,
    }

    impl Session {
        fn route(&self, direct: bool) {
            for link in &self.links {
                let s = link.status();
                assert!(s.direct == direct && s.relay_available && !s.pinned, "expected direct={direct}: {s:?}");
            }
        }

        async fn wait(&mut self, direct: bool, seconds: u64) -> ResultType<()> {
            timeout(Duration::from_secs(seconds), async {
                for link in &mut self.links {
                    link.status.wait_for(|s| s.direct == direct).await?;
                }
                Ok::<_, hbb_common::anyhow::Error>(())
            }).await.map_err(|_| anyhow!("route timeout: {:?} {:?}", self.links[0].status(), self.links[1].status()))??;
            self.route(direct);
            Ok(())
        }

        async fn send(&mut self, id: u8) -> ResultType<()> {
            self.client.send_raw(vec![id; SIZE]).await?;
            self.server.send_raw(vec![!id; SIZE]).await
        }

        async fn receipts(&mut self, id: u8) -> ResultType<()> {
            for (peer, tag) in [(&mut self.server, id), (&mut self.client, !id)] {
                let data = peer.next().await.ok_or_else(|| anyhow!("EOF at record {id}"))??;
                ensure!(data.len() == SIZE && data.iter().all(|v| *v == tag), "damaged or reordered record {id}");
                peer.send_raw(vec![tag, id]).await?;
            }
            for (peer, tag) in [(&mut self.client, id), (&mut self.server, !id)] {
                let ack = peer.next().await.ok_or_else(|| anyhow!("EOF waiting for receipt {id}"))??;
                ensure!(ack[..] == [tag, id], "duplicate data or wrong receipt {id}");
            }
            Ok(())
        }

        async fn exchange(&mut self, id: u8, direct: bool) -> ResultType<()> {
            self.route(direct);
            let before = self.tcp.load(Ordering::Relaxed);
            self.send(id).await?;
            self.receipts(id).await?;
            self.route(direct);
            let tcp = self.tcp.load(Ordering::Relaxed) - before;
            println!("QA15514 record={id} direct={direct} payload={} tcp_bytes={tcp} receipts=2", SIZE * 2);
            // Heartbeats still cross the standby relay while direct is active.
            assert!(if direct { tcp < SIZE / 2 } else { tcp >= 2 * SIZE });
            Ok(())
        }
    }

    #[tokio::test]
    async fn retained_dtls_continuity() -> ResultType<()> {
        isolated()?;
        let (mut client, mut server, tcp) = relay().await?;
        let links = timeout(Duration::from_secs(12), open(&mut client, &mut server)).await??;
        let mut s = Session { client, server, links, tcp };
        timeout(Duration::from_secs(75), async {
            s.exchange(1, true).await?;
            udp(true)?;
            let short = Instant::now();
            s.send(2).await?;
            tokio::select! {
                _ = s.server.next() => panic!("controller data escaped short cut"),
                _ = s.client.next() => panic!("host data escaped short cut"),
                _ = sleep_until(short + Duration::from_secs(1)) => (),
            }
            s.route(true);
            udp(false)?;
            s.receipts(2).await?;
            s.exchange(3, true).await?;
            println!("QA15514 short cut recovered on direct after {:?}", short.elapsed());

            // Allow fresh heartbeats on both paths before the independent long cut.
            sleep(Duration::from_secs(2)).await;
            s.route(true);
            udp(true)?;
            let long = Instant::now();
            s.send(4).await?;
            s.wait(false, 6).await?;
            let switched = long.elapsed();
            s.receipts(4).await?;
            s.exchange(5, false).await?;
            sleep_until(long + Duration::from_millis(6200)).await;
            s.route(false);
            udp(false)?;
            println!("QA15514 long cut={:?} fallback={switched:?} replay receipts=2", long.elapsed());
            s.wait(true, 55).await?;
            s.exchange(6, true).await?;
            println!("QA15514 PASS retained DTLS restored after {:?}; one barrier pair, six bidirectional records", long.elapsed());
            Ok(())
        }).await?
    }

    #[tokio::test]
    async fn relay_only_veto_reprobe_pin_and_auto() -> ResultType<()> {
        isolated()?;
        timeout(Duration::from_secs(60), async {
            let (root, issuer) = sign::gen_keypair();
            let key = crate::encode64(root.0);
            // policy::request connects to the configured port + 5. Use a
            // separate ephemeral listener so this test needs no ordering.
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = format!("127.0.0.1:{}", listener.local_addr()?.port() - 5);
            Config::set_option("key".into(), key.clone());
            Config::set_option("custom-rendezvous-server".into(), endpoint.clone());
            let scope = Scope::new(&endpoint);
            let host_policy = Policy::new(scope.clone(), &key, true).expect("host policy");
            let client_policy = Policy::new(scope, &key, false).expect("controller policy");
            assert!(host_policy.allows_direct().await && client_policy.allows_direct().await);

            let (mut client, mut server, tcp) = relay().await?;
            assert!(client.is_secured() && server.is_secured());
            let mut pending = VecDeque::new();
            let (host_link, client_link) = tokio::try_join!(
                host(&mut server, host_policy, None, &mut pending, false),
                async {
                    let marker = receive(&mut client).await?;
                    controller(&mut client, client_policy, None, marker.live_route_start(), false).await
                }
            )?;
            assert!(pending.is_empty() && client.is_secured() && server.is_secured());
            let mut s = Session { client, server, links: [host_link, client_link], tcp };
            s.exchange(11, false).await?;

            // Observe a real automatic policy request before withholding the
            // certificate. No request at all must not count as a successful veto.
            let (denied, _) = timeout(Duration::from_secs(15), listener.accept()).await??;
            drop(denied);
            let veto = Instant::now();
            sleep(Duration::from_secs(3)).await; // controller offer deadline: 2.5s
            s.exchange(12, false).await?;
            println!("QA15514 automatic reprobe denied; original relay receipts=2");

            // Keep the same listening socket across both one-shot grants. The
            // first Auto overrides backoff after the 7s probe rate limit.
            let socket = listener.into_std()?;
            let first = TcpListener::from_std(socket.try_clone()?)?;
            let second = TcpListener::from_std(socket)?;
            sleep_until(veto + Duration::from_secs(8)).await;
            s.route(false);
            assert!(s.links[1].request(super::Command::Auto));
            timeout(Duration::from_secs(5), grant(first, issuer.clone())).await??;
            s.wait(true, 9).await?;
            s.exchange(13, true).await?;
            println!("QA15514 first fresh grant switched relay-only session to direct");

            assert!(s.links[1].request(super::Command::Relay));
            for link in &mut s.links {
                timeout(Duration::from_secs(4), link.status.wait_for(|st| {
                    st.pinned && st.relay_available && !st.direct
                })).await??;
            }
            // Session::exchange expects an unpinned route. Watch both peers
            // while pinned, including a network hint, past the first 10s retry.
            let pinned = Instant::now();
            assert!(s.links[1].request(super::Command::Network));
            let [h, c] = &mut s.links;
            let left_pin = |st: &super::Status| !st.pinned || st.direct || !st.relay_available;
            tokio::select! {
                biased;
                _ = second.accept() => panic!("policy request while pinned"),
                _ = h.status.wait_for(left_pin) => panic!("host left pinned relay"),
                _ = c.status.wait_for(left_pin) => panic!("controller left pinned relay"),
                _ = sleep(Duration::from_secs(12)) => (),
            }
            let before = s.tcp.load(Ordering::Relaxed);
            s.send(14).await?;
            s.receipts(14).await?;
            let forwarded = s.tcp.load(Ordering::Relaxed) - before;
            assert!(forwarded >= 2 * SIZE);
            for link in &s.links {
                let st = link.status();
                assert!(st.pinned && st.relay_available && !st.direct, "lost pin: {st:?}");
            }
            println!("QA15514 pinned for {:?}; no probe, tcp_bytes={forwarded} receipts=2", pinned.elapsed());

            // The committed PIN discarded the host's old candidate. Returning
            // requires a new policy exchange, not just a changed status flag.
            assert!(s.links[1].request(super::Command::Auto));
            timeout(Duration::from_secs(9), grant(second, issuer)).await??;
            s.wait(true, 9).await?;
            s.exchange(15, true).await?;
            println!("QA15514 PASS relay-only veto, two fresh grants, pinned relay and Auto; one barrier pair");
            Ok(())
        }).await?
    }
    // The release's message types and route module are compiled separately.
    // Neither endpoint gets to parse the other's struct in memory. Exercise
    // the actual encrypted OFFER / ANSWER / proof / compare / COMMIT on both
    // mixed-version pairs. The transport library is the same gitlink on both.
    #[tokio::test]
    async fn previous_version_both_directions() -> ResultType<()> {
        use base::legacy::message as old;
        use crate::qa15513 as previous;
        isolated()?;
        timeout(Duration::from_secs(30), async {
            for old_host in [false, true] {
                let (mut client, mut server, tcp) = relay().await?;
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let endpoint = format!("127.0.0.1:{}", listener.local_addr()?.port() - 5);
                let (root, issuer) = sign::gen_keypair();
                let key = crate::encode64(root.0);
                Config::set_option("key".into(), key.clone());
                Config::set_option("custom-rendezvous-server".into(), endpoint.clone());
                let mut delay = None;
                if old_host {
                    let attempt = Controller::new(&client, &key, true, &endpoint).unwrap();
                    let mut login = Message::new();
                    let request = login.mut_login_request();
                    request.lan_quality = true;
                    request.lan_challenge = attempt.challenge();
                    request.live_route = true;
                    request.video_recovery = true;
                    request.lan_video_receipts = true;
                    request.session_id = 14;
                    client.send(&login).await?;
                    let login = previous::receive(&mut server).await?;
                    let request = login.login_request();
                    assert!(request.lan_video_receipts && request.session_id == 14);
                    let scope = previous::Scope::new(&endpoint);
                    let mut deferred = None;
                    let ((), chosen, answered) = tokio::try_join!(
                        grant(listener, issuer),
                        previous::upgrade(&mut server, &scope, request, &mut delay, &mut deferred, 5000),
                        async {
                            let offer = receive(&mut client).await?;
                            assert!(!offer.lan_route().retain_relay);
                            attempt.answer(&mut client, offer.lan_route().clone(), true).await
                        }
                    )?;
                    assert!(matches!(chosen, previous::Upgrade::Committed));
                    assert!(matches!(answered, Upgrade::Committed));
                    let mut reply = old::Message::new();
                    reply.mut_login_response().set_peer_info(Default::default());
                    reply.mut_login_response().lan_video_receipts = true;
                    server.send(&reply).await?;
                    let reply = receive(&mut client).await?;
                    let response = reply.login_response();
                    assert!(response.has_peer_info() && response.lan_video_receipts);
                    assert!(!response.live_route && !response.video_recovery);
                    let mut ack = Message::new();
                    ack.mut_misc().set_video_received(true);
                    client.send(&ack).await?;
                    assert!(previous::receive(&mut server).await?.misc().video_received());
                } else {
                    let attempt = previous::Controller::new(&client, &key, true, &endpoint).unwrap();
                    let mut login = old::Message::new();
                    let request = login.mut_login_request();
                    request.lan_quality = true;
                    request.lan_challenge = attempt.challenge();
                    request.lan_video_receipts = true;
                    request.session_id = 13;
                    client.send(&login).await?;
                    let login = receive(&mut server).await?;
                    let request = login.login_request();
                    assert!(request.lan_video_receipts && request.session_id == 13);
                    assert!(!request.live_route && !request.video_recovery && request.recovery_hint.is_empty());
                    let scope = Scope::new(&endpoint);
                    let mut deferred = None;
                    let ((), chosen, answered) = tokio::try_join!(
                        grant(listener, issuer),
                        upgrade(&mut server, &scope, request, request.live_route, &mut delay, &mut deferred, 5000),
                        async {
                            let offer = previous::receive(&mut client).await?;
                            attempt.answer(&mut client, offer.lan_route().clone()).await
                        }
                    )?;
                    assert!(matches!(chosen, Upgrade::Committed) && answered);
                    let mut reply = Message::new();
                    reply.mut_login_response().set_peer_info(Default::default());
                    reply.mut_login_response().lan_video_receipts = true;
                    reply.mut_login_response().recovery_hint = vec![7; 32].into();
                    server.send(&reply).await?;
                    let reply = previous::receive(&mut client).await?;
                    assert!(reply.login_response().has_peer_info() && reply.login_response().lan_video_receipts);
                    let mut ack = old::Message::new();
                    ack.mut_misc().set_video_received(true);
                    client.send(&ack).await?;
                    assert!(receive(&mut server).await?.misc().video_received());
                }
                assert!(server.is_secured() && client.is_secured());
                assert!(server.is_webrtc() && client.is_webrtc());
                let before = tcp.load(Ordering::Relaxed);
                client.send_raw(vec![71; SIZE]).await?;
                server.send_raw(vec![91; SIZE]).await?;
                assert_eq!(&server.next().await.unwrap()?[..], &vec![71; SIZE][..]);
                assert_eq!(&client.next().await.unwrap()?[..], &vec![91; SIZE][..]);
                assert_eq!(tcp.load(Ordering::Relaxed), before);
                println!("QA15514 PASS 1.5.5-13 old_host={old_host} mixed encrypted WebRTC, legacy video receipt, no live framing");
            }
            Ok(())
        }).await?
    }
}
