//! A dedicated nested Mutter desktop can leave its portal running while the
//! native Xorg parent shows the notice. An ordinary Xwayland DISPLAY cannot.
use base::config::keys;
use dbus::{arg::PropMap, blocking::SyncConnection};
use hbb_common::{
    anyhow::{anyhow, ensure},
    config::Config,
    users::get_effective_uid,
    ResultType,
};
use scrap::wayland::pipewire::{RdpSessionInfo, RDP_SESSION_INFO};
use std::{
    env, fs,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, MutexGuard, TryLockError},
    time::Duration,
};
use x11rb::{
    connection::Connection,
    protocol::{res, xproto::*},
    rust_connection::RustConnection,
};

const PARENT: &str = "RUSTDESK_PRIVACY_XORG";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const BACKEND: &str = "org.freedesktop.impl.portal.desktop.gnome";
const MUTTER: [&str; 3] = [
    "org.gnome.Mutter.RemoteDesktop",
    "org.gnome.Mutter.ScreenCast",
    "org.gnome.Mutter.DisplayConfig",
];
const BUS: &str = "org.freedesktop.DBus";
const TIMEOUT: Duration = Duration::from_millis(120);

pub(crate) fn configured() -> bool {
    env::var_os(PARENT).is_some() && !crate::platform::is_x11()
}

pub(super) fn supported() -> bool {
    configured()
        && !scrap::is_x11()
        && crate::server::input_service::wayland_use_rdp_input()
        && !crate::platform::linux::drm_capture_enabled()
        && env::var_os("DISPLAY").is_none()
        && env::var_os("WAYLAND_SOCKET").is_none()
        && env::var_os("XAUTHORITY").is_some_and(|p| Path::new(&p).is_absolute())
        && env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
        && env::var(PARENT).is_ok_and(|s| parent_number(&s).is_some())
        && env::var("WAYLAND_DISPLAY").is_ok_and(|s| guest_name(&s))
        // A lock on the outer seat says nothing about the inner desktop.
        && !Config::get_bool_option(keys::OPTION_ALLOW_LOCK_ON_CONNECT)
        && !Config::get_bool_option(keys::OPTION_ENABLE_LOCK_ON_DISCONNECT)
}

fn parent_number(name: &str) -> Option<u16> {
    let n = name.strip_prefix("unix/:")?.parse::<u16>().ok()?;
    (name == format!("unix/:{n}")).then_some(n)
}

fn guest_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

pub(super) fn xorg_pid(conn: &RustConnection) -> ResultType<i32> {
    let peer = crate::ipc::peer_cred_from_fd(conn.stream().as_raw_fd())
        .ok_or_else(|| anyhow!("Missing X server identity"))?;
    ensure!(
        peer.pid > 0 && (peer.uid == 0 || peer.uid == get_effective_uid()),
        "Unexpected X server owner"
    );
    let exe = fs::read_link(format!("/proc/{}/exe", peer.pid))?;
    ensure!(
        exe.file_name() == Some("Xorg".as_ref()),
        "Expected native Xorg"
    );
    Ok(peer.pid)
}

fn portal_info() -> ResultType<MutexGuard<'static, Option<RdpSessionInfo>>> {
    // A fresh grant may wait on a human. Tolerate brief readers, but never
    // block the local emergency-exit watcher on the portal dialog.
    for _ in 0..10 {
        match RDP_SESSION_INFO.try_lock() {
            Ok(info) => return Ok(info),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
            Err(TryLockError::Poisoned(_)) => break,
        }
    }
    Err(anyhow!("Portal unavailable"))
}

fn owner(bus: &SyncConnection, name: &str) -> ResultType<String> {
    let proxy = bus.with_proxy(BUS, "/org/freedesktop/DBus", TIMEOUT);
    let (unique,): (String,) = proxy.method_call(BUS, "GetNameOwner", (name,))?;
    Ok(unique)
}

fn process(bus: &SyncConnection, unique: &str, name: &str) -> ResultType<u32> {
    let proxy = bus.with_proxy(BUS, "/org/freedesktop/DBus", TIMEOUT);
    let (pid,): (u32,) = proxy.method_call(BUS, "GetConnectionUnixProcessID", (unique,))?;
    let exe = fs::read_link(format!("/proc/{pid}/exe"))?;
    ensure!(
        exe.file_name() == Some(name.as_ref()),
        "Unexpected desktop service"
    );
    Ok(pid)
}

pub(super) struct Guest {
    pub(super) parent: String,
    bus: Arc<SyncConnection>,
    session: dbus::Path<'static>,
    portal: String,
    backend: String,
    mutter: String,
    pid: u32,
}

impl Guest {
    pub(super) fn open() -> ResultType<Self> {
        ensure!(supported(), "Unsupported nested desktop");
        let parent = env::var(PARENT)?;
        let (bus, session, portal) = {
            let info = portal_info()?;
            let info = info.as_ref().ok_or_else(|| anyhow!("No portal session"))?;
            let sender = info
                .privacy_grant()
                .ok_or_else(|| anyhow!("RemoteDesktop needs one monitor, keyboard and pointer"))?;
            (info.conn.clone(), info.session.clone(), sender.to_owned())
        };
        let backend = owner(&bus, BACKEND)?;
        let mutter = owner(&bus, MUTTER[0])?;
        let pid = process(&bus, &mutter, "mutter")?;
        process(&bus, &portal, "xdg-desktop-portal")?;
        process(&bus, &backend, "xdg-desktop-portal-gnome")?;
        let runtime = PathBuf::from(
            env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| anyhow!("Missing runtime directory"))?,
        );
        ensure!(runtime.is_absolute(), "Invalid runtime directory");
        let socket = UnixStream::connect(runtime.join(env::var("WAYLAND_DISPLAY")?))?;
        let peer = crate::ipc::peer_cred_from_fd(socket.as_raw_fd())
            .ok_or_else(|| anyhow!("No compositor identity"))?;
        ensure!(
            peer.uid != 0 && peer.uid == get_effective_uid() && u32::try_from(peer.pid)? == pid,
            "Wrong Wayland compositor"
        );
        let cmd = fs::read(format!("/proc/{pid}/cmdline"))?;
        ensure!(
            ["--wayland", "--nested", "--no-x11"]
                .iter()
                .all(|flag| cmd.split(|&b| b == 0).any(|arg| arg == flag.as_bytes())),
            "Not a dedicated nested Mutter session"
        );
        let guest = Self {
            parent,
            bus,
            session,
            portal,
            backend,
            mutter,
            pid,
        };
        guest.check_portal()?;
        Ok(guest)
    }

    pub(super) fn check_portal(&self) -> ResultType<()> {
        {
            let info = portal_info()?;
            ensure!(
                info.as_ref()
                    .is_some_and(|i| Arc::ptr_eq(&self.bus, &i.conn)
                        && self.session == i.session
                        && i.privacy_grant() == Some(self.portal.as_str())),
                "Portal session changed"
            );
        }
        ensure!(
            owner(&self.bus, PORTAL)? == self.portal && owner(&self.bus, BACKEND)? == self.backend,
            "Desktop portal changed"
        );
        for service in MUTTER {
            ensure!(
                owner(&self.bus, service)? == self.mutter,
                "Mutter service changed"
            );
        }
        let proxy = self
            .bus
            .with_proxy(self.portal.as_str(), self.session.clone(), TIMEOUT);
        let _: (PropMap,) = proxy.method_call(
            "org.freedesktop.DBus.Properties",
            "GetAll",
            ("org.freedesktop.portal.Session",),
        )?;
        Ok(())
    }

    pub(super) fn check_window(&self, conn: &RustConnection) -> ResultType<()> {
        let screen = &conn.setup().roots[0];
        let tree = conn.query_tree(screen.root)?.reply()?;
        let mut found = false;
        for child in tree.children {
            let attrs = conn.get_window_attributes(child)?.reply()?;
            if attrs.map_state != MapState::VIEWABLE || attrs.class != WindowClass::INPUT_OUTPUT {
                continue;
            }
            let g = conn.get_geometry(child)?.reply()?;
            ensure!(
                !found
                    && (g.x, g.y, g.border_width) == (0, 0, 0)
                    && (g.width, g.height) == (screen.width_in_pixels, screen.height_in_pixels),
                "Expected a single full-screen guest window"
            );
            let spec = res::ClientIdSpec {
                client: child,
                mask: res::ClientIdMask::LOCAL_CLIENT_PID,
            };
            let ids = res::query_client_ids(conn, &[spec])?.reply()?.ids;
            ensure!(
                matches!(ids.as_slice(), [id] if id.value == [self.pid]),
                "Guest window does not belong to the Wayland compositor"
            );
            found = true;
        }
        ensure!(found, "Missing nested desktop");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_local_parent_and_guest_names() {
        assert_eq!(parent_number("unix/:97"), Some(97));
        for name in [
            "",
            ":0",
            "localhost:0",
            "unix/:1.0",
            "unix/:-1",
            "unix/:65536",
        ] {
            assert_eq!(parent_number(name), None);
        }
        assert!(guest_name("guest-0"));
        for name in ["", ".", "..", "/run/wayland-0", "../other"] {
            assert!(!guest_name(name));
        }
    }
}
