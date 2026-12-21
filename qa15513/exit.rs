
#[cfg(test)]
#[cfg(all(target_os = "linux", feature = "flutter"))]
mod qa_exit {
    use super::{
        active_display, follow_active_exit, platform_exit, unpublish, Exit, ExitSignal,
        PrivacyModeState, DISPLAY_OWNER, EXIT_SIGNAL, PRIVACY_MODE_IMPL_LINUX as KEY,
    };
    use crate::{
        ipc::Data,
        server::{AuthConnType, AuthedConn, AUTHED_CONNS},
    };
    use hbb_common::tokio::{self, sync::mpsc::{self, error::TryRecvError}, time::timeout};
    use std::{sync::Arc, time::Duration};

    const OWNER: i32 = 15513;
    const OTHER: i32 = 15514;

    struct Cleanup;

    impl Drop for Cleanup {
        fn drop(&mut self) {
            unpublish(OWNER);
            AUTHED_CONNS.lock().unwrap().clear();
        }
    }

    fn controller(conn_id: i32) -> mpsc::UnboundedReceiver<Data> {
        let (sender, receiver) = mpsc::unbounded_channel();
        AUTHED_CONNS.lock().unwrap().push(AuthedConn {
            conn_id,
            conn_type: AuthConnType::Remote,
            session_key: Default::default(), // Only fixture metadata needs the QA-only Default impl.
            sender,
            retiring: false,
            printer: false,
        });
        receiver
    }

    // Seed only the committed cover and its binding; don't start a platform backend.
    fn publish(slot: &ExitSignal) {
        *EXIT_SIGNAL.lock().unwrap() = Some((OWNER, slot.clone()));
        *DISPLAY_OWNER.lock().unwrap() = Some((OWNER, KEY.into()));
    }

    #[tokio::test]
    async fn qa15513_local_exit_after_failed_switch_wakes_only_owner_once() {
        assert!(AUTHED_CONNS.lock().unwrap().is_empty());
        assert!(DISPLAY_OWNER.lock().unwrap().is_none());
        assert!(EXIT_SIGNAL.lock().unwrap().is_none());
        let _cleanup = Cleanup;
        let mut other = controller(OTHER); // Catch routing to the first remote instead of the owner.
        let mut owner = controller(OWNER);

        let original = ExitSignal::default();
        let current = ExitSignal::default();
        publish(&original);
        // Preparation fails after request_protection rebinds, before cover replacement.
        follow_active_exit(OWNER, current.clone());
        let unrelated = ExitSignal::default();
        follow_active_exit(OTHER, unrelated.clone());
        platform_exit(OTHER, KEY, Exit::Local);
        platform_exit(OWNER, "wrong-backend", Exit::Local);
        assert_eq!(active_display(), (OWNER, KEY.into()));
        assert!(current.lock().unwrap().is_none());
        assert!(matches!(owner.try_recv(), Err(TryRecvError::Empty)));

        platform_exit(OWNER, KEY, Exit::Local);
        assert!(DISPLAY_OWNER.lock().unwrap().is_none());
        assert!(EXIT_SIGNAL.lock().unwrap().is_none());
        // As when worker completion beats the wake, consume the cause first.
        let cause = current.lock().unwrap().take();
        assert_eq!(cause, Some((Exit::Local, KEY.into())));
        let fresh = ExitSignal::default();
        follow_active_exit(OWNER, fresh.clone());
        assert!(EXIT_SIGNAL.lock().unwrap().is_none());
        platform_exit(OWNER, KEY, Exit::Local);
        assert!(current.lock().unwrap().is_none());
        assert!(original.lock().unwrap().is_none());
        assert!(unrelated.lock().unwrap().is_none());
        assert!(fresh.lock().unwrap().is_none());

        // Reopen with identical routing data before receiving the queued wake.
        // At the channel boundary it must be PlatformExit, not an OFF command.
        publish(&fresh);
        let wake = timeout(Duration::from_secs(1), owner.recv())
            .await
            .expect("missing owner wake");
        assert!(matches!(
            wake,
            Some(Data::PrivacyModeState((OWNER, PrivacyModeState::PlatformExit, key))) if key == KEY
        ));
        assert!(matches!(owner.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(other.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(active_display(), (OWNER, KEY.into()));
        assert!(fresh.lock().unwrap().is_none());
        assert!(matches!(
            EXIT_SIGNAL.lock().unwrap().as_ref(),
            Some((OWNER, slot)) if Arc::ptr_eq(slot, &fresh)
        ));
        println!("QA15513 exit: local=1 owner_wakes=1 other_wakes=0 fresh_signal=empty");
    }
}
