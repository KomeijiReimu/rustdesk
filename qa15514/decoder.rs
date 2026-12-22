
    // Exercise the real Remote event handlers and decoder worker FIFOs. No
    // video device or codec is needed: all initial frames must be discarded.
    #[tokio::test]
    async fn qa15514_reset_across_live_switch() {
        use crate::lan_route::{live::{qa15514_lease_app, Command}, tests::pair};
        use hbb_common::sodiumoxide::crypto::secretbox;
        timeout(18000, async {
            let (mut remote, _, _) = remote_and_peer().await;
            let (a, b) = pair().await.unwrap();
            let (c, d) = pair().await.unwrap();
            let key = secretbox::gen_key();
            let (mut peer, ctrl) = qa15514_lease_app(a, c, false, key.clone()).unwrap();
            let (mut far, host) = qa15514_lease_app(b, d, true, key).unwrap();
            remote.is_connected = true;
            remote.first_frame = true;
            remote.lan_video_receipts = true;
            remote.video_recovery = true;
            let mut paused = Vec::new();
            for display in 0..2usize {
                let (video_sender, rx) = std::sync::mpsc::channel();
                let queue = Arc::new(RwLock::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE)));
                let discard = Arc::new(RwLock::new(false));
                remote.video_threads.insert(display, VideoThread {
                    video_sender, video_queue: queue.clone(), discard_queue: discard.clone(),
                    diagnostics: Default::default(), decode_fps: Default::default(),
                    frame_count: Default::default(), fps_control: Default::default(),
                });
                let mut msg = Message::new();
                msg.mut_video_frame().display = display as i32;
                far.send(&msg).await.unwrap();
                let data = peer.next().await.unwrap().unwrap();
                assert!(remote.handle_msg_from_peer(&data, &mut peer).await);
                assert_eq!(queue.read().unwrap().len(), 1);
                paused.push((display, rx, queue, discard));
            }
            assert!(!remote.lan_credits.writable());
            assert!(ctrl.status().direct && host.status().direct);
            let mut reset = Message::new();
            reset.set_video_reset(1);
            for _ in 0..2 {
                far.send(&reset).await.unwrap();
                let bytes = peer.next().await.unwrap().unwrap();
                assert!(remote.handle_msg_from_peer(&bytes, &mut peer).await);
            }
            assert!(!arrives(&mut far).await);
            for (display, rx, queue, discard) in paused {
                assert!(queue.read().unwrap().is_empty() && *discard.read().unwrap());
                client::start_video_thread(
                    remote.handler.clone(), display, rx, queue, Default::default(),
                    remote.chroma.clone(), discard, Default::default(),
                    |_, _, _, _| panic!("stale frame rendered"),
                );
                for epoch in [0, 1] {
                    let event = remote.receiver.recv().await.unwrap();
                    assert!(matches!(&event, Data::LanVideoConsumed(id) if *id == epoch));
                    assert!(remote.handle_msg_from_ui(event, &mut peer).await);
                    if display == 0 || epoch == 0 {
                        assert!(!remote.lan_credits.writable());
                        assert!(!arrives(&mut far).await);
                    }
                }
                if display == 0 {
                    assert!(ctrl.request(Command::Relay));
                    while !(ctrl.status().pinned && host.status().pinned) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    assert!(!ctrl.status().direct && !host.status().direct);
                }
            }
            assert!(remote.lan_credits.writable());
            let reply = Message::parse_from_bytes(&far.next().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply.video_resumed(), 1);
            assert!(remote.receiver.is_empty() && !arrives(&mut far).await);
            // A delayed old credit is still inert. A new discard returns one
            // credit on the new path and must not re-ack the old reset.
            assert!(remote.handle_msg_from_ui(Data::LanVideoConsumed(0), &mut peer).await);
            assert!(!arrives(&mut far).await);
            let mut fresh = Message::new();
            fresh.mut_video_frame().display = 1;
            far.send(&fresh).await.unwrap();
            let data = peer.next().await.unwrap().unwrap();
            assert!(remote.handle_msg_from_peer(&data, &mut peer).await);
            let event = remote.receiver.recv().await.unwrap();
            assert!(matches!(&event, Data::LanVideoConsumed(1)));
            assert!(remote.handle_msg_from_ui(event, &mut peer).await);
            let receipt = Message::parse_from_bytes(&far.next().await.unwrap().unwrap()).unwrap();
            assert!(receipt.misc().video_received());
            assert!(!ctrl.ended() && !host.ended());
            println!("QA15514 PASS decoder FIFO: 2 displays, pinned during reset, 1 resume, fresh credit");
        }).await.unwrap();
    }
