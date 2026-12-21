
// Only the Windows display I/O is substituted. Use the actual admission path,
// owner, registry, semaphore and cleanup worker in this isolated test process.
#[cfg(test)]
mod qa_display {
    use super::*;
    use super::super::{AuthedConn, SessionKey};
    use std::sync::atomic::AtomicUsize;

    static RESTORED: AtomicUsize = AtomicUsize::new(0);
    static UNPLUGGED: AtomicUsize = AtomicUsize::new(0);
    static RECONNECT: AtomicBool = AtomicBool::new(false);

    fn admit() {
        mode::with_remote_admission(13, None, || {
            AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                conn_id: 13, conn_type: AuthConnType::Remote,
                session_key: SessionKey { peer_id: "loopback".into(), name: String::new(), session_id: 13 },
                sender: tokio::sync::mpsc::unbounded_channel().0,
                retiring: false, printer: false,
            });
        }).unwrap();
    }

    pub(super) fn restore_resolutions() {
        assert!(CHANGES.try_acquire().is_err());
        RESTORED.fetch_add(1, Ordering::SeqCst);
        if RECONNECT.load(Ordering::SeqCst) { admit(); }
    }

    pub(super) fn reset_all() -> hbb_common::ResultType<()> {
        assert!(CHANGES.try_acquire().is_err());
        UNPLUGGED.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    #[tokio::test]
    async fn qa15513_reconnect_preserves_new_cover() {
        assert!(AUTHED_CONNS.lock().unwrap().is_empty());
        let counts = || (RESTORED.load(Ordering::SeqCst), UNPLUGGED.load(Ordering::SeqCst));
        let guard = CHANGES.acquire().await.unwrap();
        let mut cleanup = tokio::spawn(restore_idle_displays());
        assert!(tokio::time::timeout(Duration::from_millis(80), &mut cleanup).await.is_err());
        admit();
        drop(guard);
        cleanup.await.unwrap();
        assert_eq!(counts(), (0, 0));
        AUTHED_CONNS.lock().unwrap().clear();
        mode::qa_publish(Some((13, "handoff".into())));
        restore_idle_displays().await;
        assert_eq!(counts(), (0, 0));
        mode::qa_publish(None);
        RECONNECT.store(true, Ordering::SeqCst);
        restore_idle_displays().await;
        assert_eq!(counts(), (1, 0));
        assert_eq!(AUTHED_CONNS.lock().unwrap().len(), 1);
        AUTHED_CONNS.lock().unwrap().clear();
        RECONNECT.store(false, Ordering::SeqCst);
        restore_idle_displays().await;
        assert_eq!(counts(), (2, 1));
        assert!(CHANGES.try_acquire().is_ok());
        println!("Display teardown: queued reconnect, inherited owner and reconnect during restore preserved; idle reset once");
    }
}
