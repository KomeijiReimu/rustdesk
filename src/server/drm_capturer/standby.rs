use super::{connector_key, display_info_of, DrmDisplayInfo, ProbeState, DRM_STATE};
use crate::server::{
    video_service::OPTION_REFRESH, GenericService, Service, CLICK_TIME, MOUSE_MOVE_TIME,
};
use hbb_common::{anyhow::Error, ResultType};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

fn connector_path(display: &DrmDisplayInfo) -> Option<PathBuf> {
    let card = display.device.strip_prefix("/dev/dri/card")?;
    if card.is_empty()
        || !card.bytes().all(|b| b.is_ascii_digit())
        || display.name.is_empty()
        || display.name.contains('/')
    {
        return None;
    }
    Some(Path::new("/sys/class/drm").join(format!("card{card}-{}", display.name)))
}

fn asleep(path: &Path) -> bool {
    let matches = |name: &str, value: &str| {
        std::fs::read_to_string(path.join(name)).is_ok_and(|s| s.trim() == value)
    };
    matches("dpms", "Off") && matches("enabled", "disabled") && matches("status", "connected")
}

pub(super) fn locked_and_asleep() -> bool {
    let displays = match &*DRM_STATE.lock().unwrap() {
        ProbeState::Available(_, list) if !list.is_empty() => list.clone(),
        _ => return false,
    };
    displays
        .iter()
        .all(|d| connector_path(d).is_some_and(|p| asleep(&p)))
        && crate::platform::linux::is_locked()
}

fn last_input() -> (i64, i64) {
    (
        CLICK_TIME.load(Ordering::Relaxed),
        MOUSE_MOVE_TIME.load(Ordering::Relaxed),
    )
}

#[derive(Debug)]
struct Standby {
    path: PathBuf,
    input: (i64, i64),
}

impl fmt::Display for Standby {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DRM output asleep")
    }
}

impl std::error::Error for Standby {}

impl Standby {
    fn should_wait(&self, sp: &GenericService) -> bool {
        sp.ok()
            && !sp.has_pending_snapshot()
            && !sp.is_option_true(OPTION_REFRESH)
            && last_input() == self.input
            && asleep(&self.path)
    }
}

// Only a DRM stream that was already delivering frames may pause. A stale
// display index, an initial handshake failure or a PipeWire error must retry.
pub(super) fn stream_lost(idx: i32, connector: Option<&str>) -> Option<io::Error> {
    let input = last_input();
    let display = display_info_of(idx)?;
    if connector? != connector_key(&display) {
        return None;
    }
    let path = connector_path(&display)?;
    (asleep(&path) && crate::platform::linux::is_locked())
        .then(|| io::Error::other(Standby { path, input }))
}

// Wait on the video service thread *after* run() released the old encoder,
// capturer and buffers and before the next wake-capable DRM handshake.
pub(in crate::server) fn wait(sp: &GenericService, err: Error) -> ResultType<()> {
    let Some(pause) = err
        .downcast_ref::<io::Error>()
        .and_then(io::Error::get_ref)
        .and_then(|e| e.downcast_ref::<Standby>())
    else {
        return Err(err);
    };
    hbb_common::throttled_log!(
        Duration::from_secs(10),
        info,
        "drm: {} locked and asleep, pausing capture",
        sp.name()
    );
    while pause.should_wait(sp) {
        std::thread::sleep(Duration::from_millis(250));
    }
    hbb_common::throttled_log!(
        Duration::from_secs(10),
        info,
        "drm: {} leaving standby",
        sp.name()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ConnInner;
    use std::fs;

    #[test]
    fn only_a_connected_unlit_output_can_wait() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&path).unwrap();
        fs::write(path.join("dpms"), "Off\n").unwrap();
        fs::write(path.join("enabled"), "disabled\n").unwrap();
        assert!(!asleep(&path));
        fs::write(path.join("status"), "disconnected\n").unwrap();
        assert!(!asleep(&path));
        fs::write(path.join("status"), "connected\n").unwrap();
        assert!(asleep(&path));
        fs::write(path.join("dpms"), "On\n").unwrap();
        assert!(!asleep(&path));
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn existing_viewer_waits_until_refresh_or_another_viewer() {
        let sp = GenericService::new("monitor0".into(), true);
        sp.on_subscribe(ConnInner::new(1, None, None));
        sp.snapshot(|_| Ok(())).unwrap();
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&path).unwrap();
        fs::write(path.join("dpms"), "Off").unwrap();
        fs::write(path.join("enabled"), "disabled").unwrap();
        fs::write(path.join("status"), "connected").unwrap();
        let pause = Standby {
            path,
            input: last_input(),
        };
        assert!(pause.should_wait(&sp));
        sp.set_option_bool(OPTION_REFRESH, true);
        assert!(!pause.should_wait(&sp));
        sp.set_option_bool(OPTION_REFRESH, false);
        sp.on_subscribe(ConnInner::new(2, None, None));
        assert!(!pause.should_wait(&sp));
        fs::remove_dir_all(&pause.path).unwrap();
        wait(&sp, io::Error::other(pause).into()).unwrap();
        assert!(wait(&sp, io::Error::from(io::ErrorKind::ConnectionReset).into()).is_err());
    }
}
