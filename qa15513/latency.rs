
#[cfg(test)]
#[tokio::test]
async fn qa15513_delayed_driver_allows_connection_work() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let slow = tokio::task::spawn_blocking(move || {
        let _guard = mode::qa_driver_guard();
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(5));
        Outcome::Gone
    });
    let mut state = State::default();
    state.running = Some(Running { task: slow, cancelled: Arc::new(AtomicBool::new(false)),
        started: Instant::now(), closing: false });
    rx.await.unwrap();
    let start = Instant::now();
    for _ in 0..100 {
        tokio::select! {
            _ = state.completed() => panic!("driver finished before connection work"),
            _ = tokio::task::yield_now() => {
                assert_eq!(mode::active_display().0, 0);
                assert!(mode::get_privacy_mode_conn_id().is_none());
                assert!(mode::with_remote_admission(12, None, || true).unwrap());
            }
        }
    }
    println!("100 connection-loop ownership and admission checks during 5 second driver wait took {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(matches!(state.completed().await, Outcome::Gone));
}
