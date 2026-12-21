use hbb_common::{anyhow::ensure, libc, log, users, ResultType};
use std::{
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            net::{SocketAddr, UnixListener},
            process::CommandExt,
        },
    },
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const OWNER: &str = "--service-owner=";

// A desktop autostart and --server can race. The kernel releases the name when this tray
// exits, including after a crash. A tray on a different display is not a duplicate.
fn tray_lock(uid: u32, display: &str) -> io::Result<UnixListener> {
    use std::hash::{Hash, Hasher};
    let mut key = std::collections::hash_map::DefaultHasher::new();
    (crate::get_app_name(), uid, display).hash(&mut key);
    let addr = SocketAddr::from_abstract_name(format!("rustdesk-tray-{:x}", key.finish()))?;
    UnixListener::bind_addr(&addr)
}

pub(crate) fn start_tray() {
    let display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("DISPLAY").ok())
        .unwrap_or_default();
    match tray_lock(users::get_effective_uid(), &display) {
        Ok(_lock) => crate::tray::start_tray(),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {}
        Err(err) => log::warn!("cannot claim tray for this desktop: {err}"),
    }
}

pub(crate) fn spawn_tray() -> io::Result<()> {
    let parent = std::process::id();
    let mut cmd = Command::new(std::env::current_exe()?);
    // Bind this tray to the spawning server, not a reusable PID or a process name. Only
    // async-signal-safe operations are allowed between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let tray = cmd.arg("--tray").spawn()?;
    crate::server::CHILD_PROCESS.lock().unwrap().push(tray);
    Ok(())
}

#[derive(Clone, Copy, Default)]
enum Health {
    #[default]
    Unknown,
    Working,
    Suspect(Instant),
    Failed,
}

impl Health {
    fn observe(&mut self, ok: bool, now: Instant, confirmation: Duration) {
        // Never loop on a machine that boots offline or has no X11 display. A replacement
        // must demonstrate success itself before it can request another recovery.
        *self = match (*self, ok) {
            (_, true) => Self::Working,
            (Self::Working, false) => Self::Suspect(now),
            (Self::Suspect(first), false) if now.duration_since(first) >= confirmation => {
                Self::Failed
            }
            (current, false) => current,
        };
    }
}

static DNS: Mutex<Health> = Mutex::new(Health::Unknown);
static DISPLAY: Mutex<Health> = Mutex::new(Health::Unknown);

pub(crate) fn rendezvous_error(error: &str) {
    if error.contains("failed to lookup address information")
        || error.contains("Failed to look up host for")
    {
        DNS.lock()
            .unwrap()
            .observe(false, Instant::now(), Duration::from_secs(60));
    }
}

pub(crate) fn display_result(working: bool) {
    if crate::is_server() && scrap::is_x11() {
        DISPLAY
            .lock()
            .unwrap()
            .observe(working, Instant::now(), Duration::ZERO);
    }
}

fn needs_recovery(
    dns: Health,
    display: Health,
    uptime: Duration,
    legacy: bool,
    cm_closed: bool,
) -> bool {
    uptime > Duration::from_secs(60)
        && (matches!(dns, Health::Failed)
            || matches!(display, Health::Failed)
            || legacy && (cm_closed || uptime > Duration::from_secs(3600)))
}

pub(crate) fn watch_service(args: &[String]) -> ResultType<()> {
    let Some(owner) = args.iter().find_map(|arg| arg.strip_prefix(OWNER)) else {
        return Ok(()); // independently launched server
    };
    ensure!(
        owner.parse::<u32>()? == users::get_effective_uid(),
        "wrong server uid"
    );
    let legacy = args.iter().any(|arg| arg == "--legacy-idle-restart");
    std::thread::Builder::new()
        .name("service-watch".into())
        .spawn(move || monitor(legacy))?;
    Ok(())
}

fn monitor(legacy: bool) {
    let started = Instant::now();
    let mut had_cm = false;
    // Only the service holds the write end, from this exact launch. A crash or session
    // handover closes it even when sudo is the direct parent of --server.
    let mut pipe = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: 0,
        revents: 0,
    };
    loop {
        match unsafe { libc::poll(&mut pipe, 1, 1000) } {
            0 => {}
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
            -1 => {
                log::error!("lost service pipe: {}", io::Error::last_os_error());
                break;
            }
            _ => break,
        }
        if hbb_common::config::get_online_state() > 0 {
            *DNS.lock().unwrap() = Health::Working;
        }
        let dns = *DNS.lock().unwrap();
        let display = *DISPLAY.lock().unwrap();
        let cm = legacy && super::get_cm();
        if needs_recovery(dns, display, started.elapsed(), legacy, had_cm && !cm) {
            // Query the owning server directly. No cross-user IPC fallback, and a failed
            // count request can never be mistaken for zero persistent terminals.
            if cm
                || (!legacy && super::get_cm())
                || !idle(
                    crate::Connection::alive_conns().len(),
                    crate::terminal_service::get_terminal_session_count(true),
                )
            {
                continue;
            }
            log::info!("idle server handing recovery to service (legacy={legacy})");
            break;
        }
        had_cm = cm;
    }
    std::process::exit(0);
}

fn idle(connections: usize, terminals: usize) -> bool {
    connections == 0 && terminals == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_tray_per_user_and_display_until_exit() {
        let display = format!("test-{}", std::process::id());
        let tray = tray_lock(1000, &display).unwrap();
        assert_eq!(
            tray_lock(1000, &display).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        assert!(tray_lock(1001, &display).is_ok());
        assert!(tray_lock(1000, &format!("{display}-other")).is_ok());
        drop(tray);
        assert!(tray_lock(1000, &display).is_ok());
    }

    #[test]
    fn healthy_server_survives_hours_and_disconnects_unless_legacy_requested() {
        for (seconds, closed) in [(7200, false), (600, true)] {
            let uptime = Duration::from_secs(seconds);
            let healthy = Health::Working;
            assert!(!needs_recovery(healthy, healthy, uptime, false, closed));
            assert!(needs_recovery(healthy, healthy, uptime, true, closed));
        }
    }

    #[test]
    fn only_recover_confirmed_loss_after_connections_and_terminals_close() {
        let now = Instant::now();
        let minute = Duration::from_secs(60);
        let uptime = Duration::from_secs(7200);
        for delay in [minute, Duration::ZERO] {
            let restart = |health, conns, terms| {
                let (dns, display) = if delay.is_zero() {
                    (Health::Unknown, health)
                } else {
                    (health, Health::Unknown)
                };
                needs_recovery(dns, display, uptime, false, false) && idle(conns, terms)
            };
            let mut health = Health::Unknown;
            health.observe(false, now, delay);
            health.observe(false, now + minute, delay);
            assert!(!restart(health, 0, 0)); // booted offline or headless
            health.observe(true, now + minute, delay);
            health.observe(false, now + minute, delay);
            assert!(!restart(health, 0, 0));
            health.observe(false, now + minute + delay, delay);
            assert!(!restart(health, 0, 1));
            assert!(!restart(health, 1, 0));
            assert!(restart(health, 0, 0));
            health.observe(true, now + minute + delay, delay);
            assert!(!restart(health, 0, 0));
        }
    }
}
