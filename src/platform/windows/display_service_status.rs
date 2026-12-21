use hbb_common::log;
use std::{
    sync::{Mutex, Once},
    thread,
    time::{Duration, Instant},
};

const REFRESH: Duration = Duration::from_secs(10);
const MAX_AGE: Duration = Duration::from_secs(20);

#[derive(Default)]
struct DisplayServiceStatus(Mutex<Option<Instant>>);

impl DisplayServiceStatus {
    fn refresh(&self, probe: impl FnOnce() -> bool) {
        // Never hold the snapshot lock across SCM calls. Age a positive result from
        // the start so a stalled query cannot publish a fresh-looking old answer.
        let started = Instant::now();
        let running = probe();
        *self.0.lock().unwrap() = running.then_some(started);
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_secs(1) {
            log::warn!("Windows display service query stalled: elapsed={elapsed:?}");
        } else {
            hbb_common::throttled_log!(
                Duration::from_secs(60),
                debug,
                "Windows display service query: elapsed={elapsed:?}"
            );
        }
    }

    fn available_at(&self, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap()
            .is_some_and(|started| now.duration_since(started) < MAX_AGE)
    }
}

static STATUS: DisplayServiceStatus = DisplayServiceStatus(Mutex::new(None));

pub(crate) fn start_display_service_probe() {
    static START: Once = Once::new();
    START.call_once(|| {
        // A stuck SCM call consumes only this one thread, never a Tokio worker
        // or a new thread for each reconnect or display refresh.
        if let Err(error) = thread::Builder::new()
            .name("display-service-probe".into())
            .spawn(|| loop {
                STATUS.refresh(super::is_self_service_running);
                thread::sleep(REFRESH);
            })
        {
            log::warn!("Failed to start Windows display service probe: {error}");
        }
    });
}

/// For advertising optional display capabilities only, never for authorization or activation.
pub(crate) fn self_service_available_for_display() -> bool {
    if crate::common::is_server_running() {
        STATUS.available_at(Instant::now())
    } else {
        // Standalone UI/CM processes don't run the server's probe.
        super::is_self_service_running()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn stalled_query_does_not_hold_up_display_capabilities() {
        let status = DisplayServiceStatus::default();
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        thread::scope(|scope| {
            let status = &status;
            scope.spawn(move || {
                status.refresh(|| {
                    entered.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                    true
                });
            });
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(!status.available_at(Instant::now()));
            release.send(()).unwrap();
        });
        assert!(status.available_at(Instant::now()));
        assert!(!status.available_at(Instant::now() + MAX_AGE));
        status.refresh(|| false);
        assert!(!status.available_at(Instant::now()));
    }
}
