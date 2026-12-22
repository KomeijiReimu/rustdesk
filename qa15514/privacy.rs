
// Appended to privacy_mode.rs in the isolated Linux test process. The QA
// checkout must also skip the registry's lazy platform discovery on first use.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod qa15514_privacy {
    use super::{
        ExitSignal, PrivacyMode, PrivacyModeState, DISPLAY_OWNER, EXIT_SIGNAL,
        INVALID_PRIVACY_MODE_CONN_ID, PRIVACY_MODE,
    };
    use hbb_common::{anyhow::anyhow, ResultType};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    pub(crate) const KEY: &str = "qa15514_memory";

    struct Memory {
        owner: i32,
        off: Arc<AtomicUsize>,
    }

    impl PrivacyMode for Memory {
        fn is_async_privacy_mode(&self) -> bool {
            false
        }

        fn init(&self) -> ResultType<()> {
            Ok(())
        }

        fn clear(&mut self) {
            self.owner = INVALID_PRIVACY_MODE_CONN_ID;
        }

        fn turn_on_privacy(&mut self, _: i32) -> ResultType<bool> {
            Err(anyhow!("unexpected privacy activation"))
        }

        fn turn_off_privacy(&mut self, id: i32, _: Option<PrivacyModeState>) -> ResultType<bool> {
            self.off.fetch_add(1, Ordering::SeqCst);
            if id != self.owner || id == INVALID_PRIVACY_MODE_CONN_ID {
                return Err(anyhow!("release did not target the privacy owner"));
            }
            self.clear();
            Ok(true)
        }

        fn pre_conn_id(&self) -> i32 {
            self.owner
        }

        fn transfer_owner(&mut self, id: i32) {
            self.owner = id;
        }

        fn get_impl_key(&self) -> &str {
            KEY
        }
    }

    pub(crate) struct Guard {
        backend: Option<Box<dyn PrivacyMode>>,
        display: Option<(i32, String)>,
        signal: Option<(i32, ExitSignal)>,
        off: Arc<AtomicUsize>,
    }

    impl Guard {
        pub(crate) fn install(owner: i32) -> Self {
            let off = Arc::new(AtomicUsize::new(0));
            let memory = Box::new(Memory { owner, off: off.clone() });
            let mut backend = PRIVACY_MODE.lock().unwrap();
            let mut display = DISPLAY_OWNER.lock().unwrap();
            let mut signal = EXIT_SIGNAL.lock().unwrap();
            // Simulate only the already-prepared backend. Publication must go
            // through commit_display and find the live authenticated owner.
            Self {
                backend: backend.replace(memory),
                display: display.take(),
                signal: signal.take(),
                off,
            }
        }

        pub(crate) fn off_calls(&self) -> usize {
            self.off.load(Ordering::SeqCst)
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let mut backend = PRIVACY_MODE.lock().unwrap_or_else(|e| e.into_inner());
            let mut display = DISPLAY_OWNER.lock().unwrap_or_else(|e| e.into_inner());
            let mut signal = EXIT_SIGNAL.lock().unwrap_or_else(|e| e.into_inner());
            *backend = self.backend.take();
            *display = self.display.take();
            *signal = self.signal.take();
        }
    }
}
