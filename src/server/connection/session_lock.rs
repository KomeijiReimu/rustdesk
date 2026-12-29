use base::config::keys;
#[cfg(target_os = "linux")]
use hbb_common::sh::CMD_LOGINCTL;
use hbb_common::{config::Config, tokio};
use std::{
    future::Future,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

// Authentication precedes admission and the old connection can outlive its last
// frame. Count actual admissions, not AUTHED_CONNS entries or peer/session IDs.
static TRANSITION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
pub(super) struct Lease {
    active: bool,
    suppress_auto_login: bool,
}

impl Lease {
    pub(super) async fn enter(&mut self, handoff: bool, suppress_supported: bool) -> bool {
        self.admit(
            handoff,
            suppress_supported,
            || Config::get_bool_option(keys::OPTION_ALLOW_LOCK_ON_CONNECT),
            ensure_locked(None, false),
        )
        .await
    }

    async fn admit(
        &mut self,
        handoff: bool,
        suppress_supported: bool,
        lock_on_connect: impl FnOnce() -> bool,
        confirm: impl Future<Output = bool>,
    ) -> bool {
        let Ok(_permit) = TRANSITION.acquire().await else {
            return false;
        };
        let lock = lock_on_connect();
        if lock && !suppress_supported {
            return false;
        }
        if self.active {
            return true;
        }
        if lock && !handoff && ACTIVE.load(Ordering::SeqCst) == 0 && !confirm.await {
            return false;
        }
        ACTIVE.fetch_add(1, Ordering::SeqCst);
        self.active = true;
        self.suppress_auto_login = lock;
        true
    }

    pub(super) fn suppress_auto_login(&self) -> bool {
        // The outer seat's lock says nothing about the nested desktop receiving input.
        #[cfg(all(target_os = "linux", feature = "flutter"))]
        if crate::privacy_mode::linux::guest_desktop() {
            return true;
        }
        self.suppress_auto_login || Config::get_bool_option(keys::OPTION_ALLOW_LOCK_ON_CONNECT)
    }

    pub(super) fn lock_on_handoff_failure(&self) -> bool {
        self.active && Config::get_bool_option(keys::OPTION_ENABLE_LOCK_ON_DISCONNECT)
    }

    pub(super) async fn leave(
        &mut self,
        handoff: bool,
        inherited_lock: bool,
        conn_id: i32,
        already_requested: bool,
    ) {
        if !self.active && !inherited_lock {
            return;
        }
        let required = inherited_lock || self.lock_on_handoff_failure();
        self.retire(
            handoff,
            required,
            ensure_locked(Some(conn_id), already_requested),
        )
        .await;
    }

    async fn retire(&mut self, handoff: bool, required: bool, confirm: impl Future<Output = bool>) {
        let Ok(_permit) = TRANSITION.acquire().await else {
            return;
        };
        self.release();
        if required && !handoff && ACTIVE.load(Ordering::SeqCst) == 0 {
            confirm.await;
        }
    }

    fn release(&mut self) {
        if std::mem::take(&mut self.active) {
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Cancellation must not exempt the next controller from the first-entry lock.
        self.release();
    }
}

#[cfg(any(windows, target_os = "macos"))]
async fn is_locked() -> bool {
    matches!(
        tokio::task::spawn_blocking(crate::platform::is_logon_screen).await,
        Ok(true)
    )
}

#[cfg(target_os = "linux")]
async fn lock_command(program: &str, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command.kill_on_drop(true).args(args);
    let output = tokio::time::timeout(Duration::from_millis(400), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(target_os = "linux")]
async fn active_session() -> Option<String> {
    let seat = lock_command(
        &CMD_LOGINCTL,
        &["show-seat", "seat0", "-p", "ActiveSession"],
    )
    .await?;
    let id = seat.trim().strip_prefix("ActiveSession=")?;
    (!id.is_empty() && !id.contains(char::is_whitespace)).then(|| id.to_owned())
}

#[cfg(target_os = "linux")]
fn locked_or_greeter(id: &str, properties: &str) -> bool {
    let value = |name: &str| {
        let mut values = properties
            .lines()
            .filter_map(|line| line.strip_prefix(name));
        let first = values.next()?;
        values.next().is_none().then_some(first)
    };
    value("Id=") == Some(id)
        && value("Seat=") == Some("seat0")
        && value("Remote=") == Some("no")
        && value("State=") == Some("active")
        && (value("Class=") == Some("greeter") || value("LockedHint=") == Some("yes"))
}

#[cfg(target_os = "linux")]
async fn is_locked() -> bool {
    let Some(id) = active_session().await else {
        return false;
    };
    let mut args = vec!["show-session"];
    for field in ["Id", "Seat", "Remote", "State", "Class", "LockedHint"] {
        args.extend(["-p", field]);
    }
    args.extend(["--", &id]);
    lock_command(&CMD_LOGINCTL, &args)
        .await
        .is_some_and(|properties| locked_or_greeter(&id, &properties))
}

#[cfg(target_os = "linux")]
async fn request_linux_lock() {
    // The server's own logind session need not be the desktop being shared.
    if let Some(id) = active_session().await {
        if lock_command(&CMD_LOGINCTL, &["lock-session", "--", &id])
            .await
            .is_some()
        {
            return;
        }
    }
    if lock_command("xdg-screensaver", &["lock"]).await.is_none() {
        hbb_common::log::trace!("Could not request desktop lock via logind or xdg-screensaver");
    }
}

async fn ensure_locked(_conn_id: Option<i32>, already_requested: bool) -> bool {
    let confirmed = tokio::time::timeout(Duration::from_secs(3), async {
        // Give the controller's shortcut time to take effect. Its dispatch
        // alone cannot discharge an independent host lock requirement.
        if already_requested {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let initial = tokio::time::timeout(Duration::from_millis(500), is_locked()).await;
        if matches!(initial, Ok(true)) {
            return true;
        }
        #[cfg(target_os = "macos")]
        if let Some(id) = _conn_id {
            crate::privacy_mode::macos::turn_off_before_lock(id);
        }
        #[cfg(target_os = "linux")]
        request_linux_lock().await;
        #[cfg(any(windows, target_os = "macos"))]
        super::lock_screen().await;
        for _attempt in 0..12 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if is_locked().await {
                return true;
            }
            // Linux desktops may ignore logind. Try the shortcut only if the
            // controller hasn't already sent it. macOS has no second API.
            #[cfg(any(windows, target_os = "linux"))]
            if !already_requested && _attempt == 5 {
                super::lock_screen().await;
            }
        }
        false
    })
    .await;
    if matches!(confirmed, Ok(true)) {
        return true;
    }
    hbb_common::throttled_log!(
        Duration::from_secs(60),
        warn,
        "Could not confirm desktop lock"
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, future::ready};

    #[tokio::test]
    async fn lock_only_on_first_admission_last_exit_or_failed_transfer() {
        let locks = Cell::new(0);
        let confirm = || async {
            tokio::task::yield_now().await;
            locks.set(locks.get() + 1);
            true
        };
        let mut first = Lease::default();
        let mut second = Lease::default();
        assert!(!first.admit(true, false, || true, ready(true)).await);
        assert!(!first.admit(false, true, || true, ready(false)).await);
        let admitted = tokio::join!(
            first.admit(false, true, || true, confirm()),
            second.admit(false, true, || true, confirm()),
        );
        assert_eq!(admitted, (true, true));
        assert!(second.suppress_auto_login());
        assert_eq!(locks.get(), 1);
        tokio::join!(
            first.retire(false, true, confirm()),
            second.retire(false, true, confirm()),
        );
        assert_eq!(locks.get(), 2);

        assert!(first.admit(false, false, || false, confirm()).await);
        let (started, wait) = tokio::sync::oneshot::channel();
        tokio::join!(
            first.retire(false, true, async {
                started.send(()).unwrap();
                confirm().await
            }),
            async {
                wait.await.unwrap();
                assert!(second.admit(false, false, || false, confirm()).await);
                assert_eq!(locks.get(), 3);
            },
        );
        second.retire(true, true, confirm()).await;
        assert!(first.admit(true, true, || true, confirm()).await);
        Lease::default().retire(false, true, confirm()).await;
        assert_eq!(locks.get(), 3);
        drop(first);
        Lease::default().retire(false, true, confirm()).await;
        assert_eq!(locks.get(), 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_active_local_seat_can_confirm_a_lock_or_greeter() {
        let seat = "Id=c1\nSeat=seat0\nRemote=no\nState=active\n";
        let greeter = format!("{seat}Class=greeter\nLockedHint=no");
        assert!(locked_or_greeter("c1", &greeter));
        assert!(locked_or_greeter("c1", &format!("{seat}LockedHint=yes")));
        assert!(!locked_or_greeter("c1", &format!("{seat}Class=user")));
        assert!(!locked_or_greeter("c2", &greeter));
        for invalid in ["Remote=no", "State=active", "Seat=seat0"] {
            assert!(!locked_or_greeter("c1", &greeter.replace(invalid, "")));
        }
    }
}
