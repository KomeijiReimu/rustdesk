
// Test the production retirement selection, stream and admission gate with
// synthetic registry entries. No desktop server, password store or real users.
#[cfg(test)]
#[tokio::test]
async fn qa15513_overlapping_tcp_reconnect() {
    use hbb_common::{protobuf::Message as _, tokio};
    use crate::lan_route::tests::pair;
    assert_eq!(std::env::var("RUNNER_ENVIRONMENT").unwrap(), "github-hosted");
    assert!(AUTHED_CONNS.lock().unwrap().is_empty());
    let key = SessionKey { peer_id: "loopback".into(), name: "fixture".into(), session_id: 7 };
    let other = SessionKey { session_id: 42, ..key.clone() };
    for n in 0..4 {
        let (mut previous, mut prior_peer) = pair().await.unwrap();
        let (mut new, mut peer) = pair().await.unwrap();
        new.set_max_packet_length(super::MAX_UNAUTHORIZED_MESSAGE);
        let (sender, rx) = mpsc::unbounded_channel();
        let owner = 1000 + n * 2;
        let next = owner + 1;
        let admission = || privacy_mode::with_remote_admission(next, None, || true);
        let lookup = |key| retiring_owner(&AUTHED_CONNS.lock().unwrap(), owner, next, key);
        AUTHED_CONNS.lock().unwrap().push(AuthedConn {
            conn_id: owner, conn_type: AuthConnType::Remote, session_key: key.clone(),
            sender, retiring: false, printer: false,
        });
        privacy_mode::qa_publish(Some((owner, "loopback".into())));
        assert!(lookup(&key).is_none() && admission().is_none());
        let mut close = Message::new();
        close.mut_misc().set_close_reason(String::new());
        prior_peer.send(&close).await.unwrap();
        let packet = previous.next().await.unwrap().unwrap();
        assert_eq!(Message::parse_from_bytes(&packet).unwrap(), close);
        AUTHED_CONNS.lock().unwrap()[0].retiring = true;
        assert!(lookup(&other).is_none());
        let wait = Retirement { owner, started: Instant::now(), sender: lookup(&key).unwrap() };
        let mut ping = Message::new();
        ping.mut_test_delay().from_client = true;
        peer.send(&ping).await.unwrap();
        let Incoming::Packet(Some(Ok(bytes))) = incoming(&mut new, Some(&wait)).await else { panic!("missing keepalive") };
        assert_eq!(Message::parse_from_bytes(&bytes).unwrap(), ping);
        assert!(admission().is_none());
        if n == 1 {
            peer.send(&close).await.unwrap();
            let Incoming::Packet(Some(Ok(bytes))) = incoming(&mut new, Some(&wait)).await else { panic!("missed cancel") };
            assert_eq!(Message::parse_from_bytes(&bytes).unwrap(), close);
            assert!(admission().is_none());
            privacy_mode::qa_publish(None);
            AUTHED_CONNS.lock().unwrap().clear();
            continue;
        }
        let cleanup = async move {
            tokio::time::sleep(Duration::from_millis(425)).await;
            let successor = (n == 2).then(|| (9000, "other".to_string()));
            privacy_mode::qa_publish(successor);
            AUTHED_CONNS.lock().unwrap().clear();
            drop(rx);
            drop(previous);
        };
        let (event, ()) = tokio::join!(incoming(&mut new, Some(&wait)), cleanup);
        assert!(matches!(event, Incoming::Retired(true)));
        assert!(wait.started.elapsed() >= Duration::from_millis(425));
        assert_eq!(admission(), (n != 2).then_some(true));
        privacy_mode::qa_publish(None);
    }
    println!("PASS 425ms TCP overlap: retiring peer, cancellation, competing owner and repeat reconnect");
}
