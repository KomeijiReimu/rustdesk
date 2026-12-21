use crate::ui_interface::get_option;
#[cfg(windows)]
use crate::{
    display_service,
    ipc::{connect, Data},
    platform::is_installed,
};
#[cfg(windows)]
use hbb_common::tokio;
use hbb_common::{anyhow::anyhow, bail, lazy_static, tokio::sync::oneshot, ResultType};
use serde_derive::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
};

#[cfg(windows)]
pub mod win_exclude_from_capture;
#[cfg(windows)]
mod win_input;
#[cfg(windows)]
pub mod win_mag;
#[cfg(windows)]
pub mod win_topmost_window;
#[cfg(any(windows, feature = "flutter", test))]
pub(crate) mod screen_image;
#[cfg(all(target_os = "linux", feature = "flutter"))]
pub(crate) mod linux;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(windows)]
mod win_virtual_display;
#[cfg(windows)]
pub use win_virtual_display::{check_privacy_mode, restore_reg_connectivity};

pub const INVALID_PRIVACY_MODE_CONN_ID: i32 = 0;
pub const OCCUPIED: &'static str = "Privacy occupied by another one.";
pub const TURN_OFF_OTHER_ID: &'static str =
    "Failed to turn off privacy mode that belongs to someone else.";
pub const NO_PHYSICAL_DISPLAYS: &'static str = "no_need_privacy_mode_no_physical_displays_tip";

pub const PRIVACY_MODE_IMPL_WIN_MAG: &str = "privacy_mode_impl_mag";
pub const PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE: &str =
    "privacy_mode_impl_exclude_from_capture";
pub const PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY: &str = "privacy_mode_impl_virtual_display";
pub const PRIVACY_MODE_IMPL_LINUX: &str = "privacy_mode_impl_linux";

// The platform lock can be held for seconds by the driver or window system.
// Admission and capture must see only committed ownership, never wait for it.
static DISPLAY_OWNER: Mutex<Option<(i32, String)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Local,
    Lost,
    Retry,
}

// Bound under PRIVACY_MODE, including the interval before capture commits.
// A replacement request gets a new slot even for the same owner and backend.
pub(crate) type ExitSignal = Arc<Mutex<Option<(Exit, String)>>>;
static EXIT_SIGNAL: Mutex<Option<(i32, ExitSignal)>> = Mutex::new(None);

// Switch preparation can fail before touching the old cover. Rebind its
// notifications atomically with respect to platform_exit, without waiting on
// the platform lock. An already unpublished generation stays retired.
pub(crate) fn follow_active_exit(owner: i32, next: ExitSignal) {
    let display = DISPLAY_OWNER.lock().unwrap();
    let mut binding = EXIT_SIGNAL.lock().unwrap();
    rebind_exit(display.as_ref().map(|s| s.0), &mut binding, owner, next);
}

fn rebind_exit(active: Option<i32>, binding: &mut Option<(i32, ExitSignal)>, owner: i32, next: ExitSignal) {
    if owner == 0 || active != Some(owner) { return; }
    if let Some((_, slot)) = binding.as_mut().filter(|s| s.0 == owner) {
        *slot = next;
    }
}

#[cfg(test)]
#[test]
fn failed_switch_keeps_the_current_cover_reachable_but_not_a_retired_one() {
    let old = ExitSignal::default();
    let next = ExitSignal::default();
    let mut binding = Some((7, old.clone()));
    rebind_exit(Some(7), &mut binding, 7, next.clone());
    // Setup fails without installing a replacement; the original cover exits.
    let (_, slot) = binding.take().unwrap();
    *slot.lock().unwrap() = Some((Exit::Local, "mag".into()));
    assert_eq!(next.lock().unwrap().take(), Some((Exit::Local, "mag".into())));
    assert!(old.lock().unwrap().is_none());
    rebind_exit(None, &mut binding, 7, ExitSignal::default());
    assert!(binding.is_none());
}

fn unpublish(id: i32) {
    let mut state = DISPLAY_OWNER.lock().unwrap();
    if id == INVALID_PRIVACY_MODE_CONN_ID || state.as_ref().is_some_and(|s| s.0 == id) {
        *state = None;
    }
    let mut signal = EXIT_SIGNAL.lock().unwrap();
    if id == 0 || signal.as_ref().is_some_and(|s| s.0 == id) {
        *signal = None;
    }
}

#[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
fn platform_exit(owner: i32, key: &str, exit: Exit) {
    use crate::server::{AuthConnType, AUTHED_CONNS};

    if owner == 0 { return; }
    // Publish the cause before a racing coverage probe can observe no owner.
    let mut display = DISPLAY_OWNER.lock().unwrap();
    if display.as_ref().is_some_and(|s| s.0 != owner || s.1 != key) { return; }
    *display = None;
    let mut signal = EXIT_SIGNAL.lock().unwrap();
    if !signal.as_ref().is_some_and(|s| s.0 == owner) { return; }
    let Some((_, slot)) = signal.take() else { return; };
    *slot.lock().unwrap() = Some((exit, key.to_owned()));
    drop(signal);
    drop(display);

    // Wake only the owner. The wake itself carries no authority to stop a
    // subsequent cover, even if the same connection reopens before delivery.
    let connections = AUTHED_CONNS.lock().unwrap();
    let remotes = connections.iter().filter(|c| c.conn_type == AuthConnType::Remote);
    if let Err(err) = notify_privacy_mode_exit(remotes.map(|c| (c.conn_id, &c.sender)), owner, key) {
        hbb_common::log::trace!("Privacy owner unavailable: {err}");
    }
}

#[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
fn notify_privacy_mode_exit<'a>(
    connections: impl IntoIterator<Item = (i32, &'a hbb_common::tokio::sync::mpsc::UnboundedSender<crate::ipc::Data>)>,
    owner_id: i32,
    key: &str,
) -> ResultType<()> {
    let Some((_, sender)) = connections.into_iter().find(|(id, _)| *id == owner_id && owner_id != 0) else {
        bail!("Privacy mode owner connection {} is unavailable.", owner_id);
    };
    sender.send(crate::ipc::Data::PrivacyModeState((owner_id, PrivacyModeState::PlatformExit, key.to_owned())))?;
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum PrivacyModeState {
    OffSucceeded,
    OffByPeer,
    OffUnknown,
    #[serde(skip)]
    PlatformExit,
}

pub trait PrivacyMode: Sync + Send {
    fn is_async_privacy_mode(&self) -> bool;

    fn init(&self) -> ResultType<()>;
    fn clear(&mut self);
    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool>;
    #[cfg(windows)]
    fn turn_on_privacy_with_image(
        &mut self,
        conn_id: i32,
        _image_pending: bool,
    ) -> ResultType<bool> {
        self.turn_on_privacy(conn_id)
    }
    // False means the local user or OS already stopped protection. Cleanup
    // succeeded, but an automatic repair must not turn it back on.
    fn turn_off_privacy(&mut self, conn_id: i32, state: Option<PrivacyModeState>)
        -> ResultType<bool>;

    fn pre_conn_id(&self) -> i32;

    fn transfer_owner(&mut self, conn_id: i32);

    fn get_impl_key(&self) -> &str;

    #[cfg(windows)]
    fn image_broker_pid(&self) -> Option<u32> {
        None
    }

    #[cfg(windows)]
    fn add_prepared_virtual_display(&mut self, _index: u32) -> ResultType<()> {
        bail!(
            "Prepared virtual displays are unsupported for {}",
            self.get_impl_key()
        );
    }

    #[inline]
    fn check_on_conn_id(&self, conn_id: i32) -> ResultType<bool> {
        let pre_conn_id = self.pre_conn_id();
        if pre_conn_id == conn_id {
            return Ok(true);
        }
        if pre_conn_id != INVALID_PRIVACY_MODE_CONN_ID {
            bail!(OCCUPIED);
        }
        Ok(false)
    }

    /// `INVALID_PRIVACY_MODE_CONN_ID` deliberately bypasses the ownership check, meaning
    /// "turn it off whoever owns it": shutdown (`ipc::Data::Close`), `reset_all`, and
    /// `TurnOnGuard`, which undoes a half-finished turn-on however far it got. A caller
    /// acting for one connection must pass that connection's own id, or it can turn off
    /// privacy mode belonging to another.
    #[inline]
    fn check_off_conn_id(&self, conn_id: i32) -> ResultType<()> {
        let pre_conn_id = self.pre_conn_id();
        if pre_conn_id != INVALID_PRIVACY_MODE_CONN_ID
            && conn_id != INVALID_PRIVACY_MODE_CONN_ID
            && pre_conn_id != conn_id
        {
            bail!(TURN_OFF_OTHER_ID)
        }
        Ok(())
    }
}

lazy_static::lazy_static! {
    pub static ref DEFAULT_PRIVACY_MODE_IMPL: String = {
        #[cfg(windows)]
        {
            if win_exclude_from_capture::is_supported() {
                PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE
            } else {
                if display_service::is_privacy_mode_mag_supported() {
                    PRIVACY_MODE_IMPL_WIN_MAG
                } else {
                    if is_installed() {
                        PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                    } else {
                        ""
                    }
                }
            }.to_owned()
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "macos")]
            {
                macos::PRIVACY_MODE_IMPL.to_owned()
            }
            #[cfg(all(target_os = "linux", feature = "flutter"))]
            {
                PRIVACY_MODE_IMPL_LINUX.to_owned()
            }
            #[cfg(not(any(target_os = "macos", all(target_os = "linux", feature = "flutter"))))]
            {
                "".to_owned()
            }
        }
    };

    static ref PRIVACY_MODE: Arc<Mutex<Option<Box<dyn PrivacyMode>>>> = {
        let mut cur_impl = get_option("privacy-mode-impl-key".to_owned());
        if !get_supported_privacy_mode_impl().iter().any(|(k, _)| k == &cur_impl) {
            cur_impl = DEFAULT_PRIVACY_MODE_IMPL.to_owned();
        }

        let privacy_mode = match PRIVACY_MODE_CREATOR.lock().unwrap().get(&(&cur_impl as &str)) {
            Some(creator) => Some(creator(&cur_impl)),
            None => None,
        };
        Arc::new(Mutex::new(privacy_mode))
    };
}

pub type PrivacyModeCreator = fn(impl_key: &str) -> Box<dyn PrivacyMode>;
lazy_static::lazy_static! {
    static ref PRIVACY_MODE_CREATOR: Arc<Mutex<HashMap<&'static str, PrivacyModeCreator>>> = {
        #[cfg(not(windows))]
        let mut map: HashMap<&'static str, PrivacyModeCreator> = HashMap::new();
        #[cfg(all(target_os = "linux", feature = "flutter"))]
        map.insert(PRIVACY_MODE_IMPL_LINUX, |_| Box::new(linux::PrivacyModeImpl));
        #[cfg(target_os = "macos")]
        {
            map.insert(macos::PRIVACY_MODE_IMPL, |impl_key: &str| {
                Box::new(macos::PrivacyModeImpl::new(impl_key))
            });
        }
        #[cfg(windows)]
        let mut map: HashMap<&'static str, PrivacyModeCreator> = HashMap::new();
        #[cfg(windows)]
        {
            if win_exclude_from_capture::is_supported() {
                map.insert(win_exclude_from_capture::PRIVACY_MODE_IMPL, |impl_key: &str| {
                    Box::new(win_exclude_from_capture::PrivacyModeImpl::new(impl_key))
                });
            } else {
                map.insert(win_mag::PRIVACY_MODE_IMPL, |impl_key: &str| {
                    Box::new(win_mag::PrivacyModeImpl::new(impl_key))
                });
            }

            map.insert(win_virtual_display::PRIVACY_MODE_IMPL, |impl_key: &str| {
                    Box::new(win_virtual_display::PrivacyModeImpl::new(impl_key))
                });
        }
        Arc::new(Mutex::new(map))
    };
}

#[inline]
pub fn init() -> Option<ResultType<()>> {
    Some(PRIVACY_MODE.lock().unwrap().as_ref()?.init())
}

#[inline]
pub fn clear() -> Option<()> {
    let mut mode = PRIVACY_MODE.lock().unwrap();
    mode.as_mut()?.clear();
    unpublish(0);
    Some(())
}

#[inline]
pub fn switch(impl_key: &str) {
    let mut privacy_mode_lock = PRIVACY_MODE.lock().unwrap();
    if let Some(privacy_mode) = privacy_mode_lock.as_ref() {
        if privacy_mode.get_impl_key() == impl_key {
            return;
        }
    }

    if let Some(creator) = PRIVACY_MODE_CREATOR.lock().unwrap().get(impl_key) {
        *privacy_mode_lock = Some(creator(impl_key));
        unpublish(0);
    }
}

pub(crate) fn get_supported_impl(impl_key: &str) -> String {
    let supported_impls = get_supported_privacy_mode_impl();
    if supported_impls.iter().any(|(k, _)| k == &impl_key) {
        return impl_key.to_owned();
    };
    // TODO: Is it a good idea to use fallback here? Because user do not know the fallback.
    // fallback
    let mut cur_impl = get_option("privacy-mode-impl-key".to_owned());
    if !supported_impls
        .iter()
        .any(|(k, _)| k == &cur_impl)
    {
        // fallback
        cur_impl = DEFAULT_PRIVACY_MODE_IMPL.to_owned();
    }
    cur_impl
}

#[cfg(windows)]
pub(crate) fn release_prepared_display(index: u32) {
    if let Err(error) = crate::virtual_display_manager::plug_out_monitor(index as i32, false, false) {
        hbb_common::log::warn!("Cancelled privacy display cleanup failed: {error}");
    }
}

#[cfg(windows)]
pub fn prepare_virtual_display(
    impl_key: &str,
    conn_id: i32,
    cancelled: Arc<AtomicBool>,
) -> ResultType<Option<oneshot::Receiver<ResultType<Option<u32>>>>> {
    const LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
    if impl_key != PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
        || !crate::virtual_display_manager::is_amyuni_idd()
        || !crate::virtual_display_manager::is_virtual_display_supported()
        || get_privacy_mode_conn_id()
            .is_some_and(|owner| owner != INVALID_PRIVACY_MODE_CONN_ID && owner != conn_id)
    {
        return Ok(None);
    }
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("privacy-prepare".to_owned())
        .spawn(move || {
            let result =
                crate::virtual_display_manager::amyuni_idd::prepare_privacy_monitor(|| {
                    tx.is_closed() || cancelled.load(Ordering::Acquire)
                });
            match tx.send(result) {
                Err(Ok(Some(index))) => release_prepared_display(index),
                Err(Err(error)) => hbb_common::throttled_log!(
                    LOG_INTERVAL,
                    debug,
                    "Privacy mode preparation ended after cancellation: {}",
                    error
                ),
                _ => {}
            }
        })?;
    Ok(Some(rx))
}

pub(crate) async fn turn_on_privacy(
    impl_key: &str,
    conn_id: i32,
    cancelled: Arc<AtomicBool>,
    signal: ExitSignal,
    #[cfg(windows)] prepared_display: Option<u32>,
    #[cfg(windows)] image_pending: bool,
) -> Option<ResultType<bool>> {
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    {
        return Some(linux::activate(conn_id, cancelled, signal).await);
    }
    #[cfg(not(all(target_os = "linux", feature = "flutter")))]
    {
        turn_on_privacy_async(
            impl_key.to_string(),
            conn_id,
            cancelled,
            signal,
            #[cfg(windows)]
            prepared_display,
            #[cfg(windows)]
            image_pending,
        )
        .await
    }
}

#[inline]
async fn turn_on_privacy_async(
    impl_key: String,
    conn_id: i32,
    cancelled: Arc<AtomicBool>,
    signal: ExitSignal,
    #[cfg(windows)] prepared_display: Option<u32>,
    #[cfg(windows)] image_pending: bool,
) -> Option<ResultType<bool>> {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let res = turn_on_privacy_sync(
            &impl_key,
            conn_id,
            &cancelled,
            signal,
            #[cfg(windows)]
            prepared_display,
            #[cfg(windows)]
            image_pending,
        );
        let _ = tx.send(res);
    });
    // The connection handles the deadline without detaching the platform
    // operation. A late result still needs ownership validation or rollback.
    match rx.await {
        Ok(res) => res,
        Err(e) => Some(Err(anyhow!(e.to_string()))),
    }
}

fn turn_on_privacy_sync(
    impl_key: &str,
    conn_id: i32,
    cancelled: &AtomicBool,
    signal: ExitSignal,
    #[cfg(windows)] prepared_display: Option<u32>,
    #[cfg(windows)] image_pending: bool,
) -> Option<ResultType<bool>> {
    // Check if privacy mode is already on or occupied by another one
    let mut privacy_mode_lock = PRIVACY_MODE.lock().unwrap();
    // A cancelled waiter must neither replace a successor nor strand the
    // display it prepared before acquiring the platform lock.
    if cancelled.load(Ordering::Acquire) {
        drop(privacy_mode_lock);
        #[cfg(windows)]
        if let Some(index) = prepared_display { release_prepared_display(index); }
        return Some(Ok(false));
    }

    // Check or switch privacy mode implementation
    // Windows has already resolved the requested mode and checked the live
    // service before preparing it. Do not re-select based on a stale probe.
    #[cfg(windows)]
    let impl_key = impl_key.to_owned();
    #[cfg(not(windows))]
    let impl_key = get_supported_impl(impl_key);

    let mut cur_impl_key = "".to_string();
    if let Some(privacy_mode) = privacy_mode_lock.as_ref() {
        cur_impl_key = privacy_mode.get_impl_key().to_string();
        let check_on_conn_id = privacy_mode.check_on_conn_id(conn_id);
        match check_on_conn_id.as_ref() {
            Ok(true) => {
                if cur_impl_key == impl_key {
                    // Same peer, same implementation.
                    *EXIT_SIGNAL.lock().unwrap() = Some((conn_id, signal));
                    return Some(Ok(true));
                } else {
                    // Same peer, switch to new implementation.
                }
            }
            Err(_) => return Some(check_on_conn_id),
            _ => {}
        }
    }

    if cur_impl_key != impl_key {
        if let Some(creator) = PRIVACY_MODE_CREATOR
            .lock()
            .unwrap()
            .get(&(&impl_key as &str))
        {
            if let Some(privacy_mode) = privacy_mode_lock.as_mut() {
                privacy_mode.clear();
                unpublish(conn_id);
            }

            *privacy_mode_lock = Some(creator(&impl_key));
        } else {
            return Some(Err(anyhow!("Unsupported privacy mode: {}", impl_key)));
        }
    }

    // Clearing the old backend can itself observe an emergency exit. Never
    // apply its pending cause to a newly opened cover.
    if signal.lock().unwrap().is_some() || cancelled.load(Ordering::Acquire) {
        drop(privacy_mode_lock);
        #[cfg(windows)]
        if let Some(index) = prepared_display { release_prepared_display(index); }
        return Some(Ok(false));
    }
    let privacy_mode = privacy_mode_lock.as_mut()?;
    #[cfg(windows)]
    if let Some(index) = prepared_display {
        if let Err(error) = privacy_mode.add_prepared_virtual_display(index) {
            return Some(Err(error));
        }
    }

    #[cfg(windows)]
    let result = privacy_mode.turn_on_privacy_with_image(conn_id, image_pending);
    #[cfg(not(windows))]
    let result = privacy_mode.turn_on_privacy(conn_id);
    if matches!(result, Ok(true)) {
        *EXIT_SIGNAL.lock().unwrap() = Some((conn_id, signal));
    }
    Some(result)
}

#[cfg(not(target_os = "ios"))]
pub(crate) enum Commit {
    Active(String),
    Lost,
    Contended,
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn commit_display(
    owner_id: i32,
    allow_takeover: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Commit {
    use crate::server::{AuthConnType, AUTHED_CONNS};

    let privacy_mode_lock = PRIVACY_MODE.lock().unwrap();
    // Ownership can change while the caller validates the capturer.
    let Some(mode) = privacy_mode_lock.as_ref() else { return Commit::Lost; };
    if mode.pre_conn_id() != owner_id {
        return Commit::Lost;
    }
    let mut display = DISPLAY_OWNER.lock().unwrap();
    let connections = AUTHED_CONNS.lock().unwrap();
    let mut remotes = connections.iter().filter(|c| c.conn_type == AuthConnType::Remote);
    if cancelled.load(std::sync::atomic::Ordering::Acquire)
        || !remotes.clone().any(|c| c.conn_id == owner_id && !c.sender.is_closed())
    {
        return Commit::Lost;
    }
    if !allow_takeover && remotes.any(|c| c.conn_id != owner_id) {
        return Commit::Contended;
    }
    *display = Some((owner_id, mode.get_impl_key().into()));
    for connection in connections.iter() {
        if connection.conn_type != AuthConnType::Remote || connection.conn_id == owner_id {
            continue;
        }
        if let Err(err) = connection.sender.send(crate::ipc::Data::Close) {
            hbb_common::log::debug!(
                "Failed to close connection {} for privacy mode: {}",
                connection.conn_id,
                err
            );
        }
    }
    Commit::Active(mode.get_impl_key().to_owned())
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn active_display() -> (i32, String) {
    DISPLAY_OWNER.lock().unwrap().clone().unwrap_or_default()
}

// A legacy login can enable its own shield before subscription. A takeover
// must still own the exact shield it inherited, never fall back to public.
#[cfg(not(target_os = "ios"))]
pub(crate) fn with_remote_admission<T>(
    id: i32,
    inherited: Option<&str>,
    admit: impl FnOnce() -> T,
) -> Option<T> {
    let published = DISPLAY_OWNER.lock().unwrap();
    match (published.as_ref(), inherited) {
        (None, None) => Some(admit()),
        (Some((owner, _)), None) if *owner == id => Some(admit()),
        (Some((owner, active)), Some(key)) if *owner == id && active == key => {
            Some(admit())
        }
        _ => None,
    }
}

// Keep the same lock order as a privacy activation. A confirmation is for
// the sessions shown in the prompt, not whoever happens to be online later.
#[cfg(not(target_os = "ios"))]
pub(crate) fn disconnect_other_remotes(
    id: i32,
    expected_owner: i32,
    expected_impl: &str,
    expected: &[i32],
    target: Option<i32>,
    ready: hbb_common::tokio::sync::mpsc::UnboundedSender<(oneshot::Sender<()>, bool)>,
) -> Option<Vec<hbb_common::tokio::sync::mpsc::UnboundedSender<crate::ipc::Data>>> {
    use crate::server::{AuthConnType, AUTHED_CONNS};

    let privacy = DISPLAY_OWNER.lock().unwrap();
    let owner = privacy.as_ref().map_or(0, |mode| mode.0);
    if id == 0 || owner != expected_owner || expected.is_empty()
        || (owner != 0 && privacy.as_ref()?.1 != expected_impl)
        || target.is_some_and(|t| owner != 0 || t == 0 || expected.iter().filter(|&&other| other == t).count() != 1)
    {
        return None;
    }
    let connections = AUTHED_CONNS.lock().unwrap();
    let others = connections.iter().filter(|c| c.conn_type == AuthConnType::Remote && c.conn_id != id);
    if !others.clone().map(|c| c.conn_id).eq(expected.iter().copied())
        || others.clone().any(|c| c.sender.is_closed())
    {
        return None;
    }
    let mut closing = Vec::new();
    for other in others.filter(|c| target.is_none() || target == Some(c.conn_id)) {
        other.sender.send(crate::ipc::Data::EndRemoteControl(ready.clone())).ok()?;
        closing.push(other.sender.clone());
    }
    Some(closing)
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn transfer_private_display(owner: i32, key: &str, successor: i32, signal: ExitSignal) -> bool {
    let Ok(mut privacy) = PRIVACY_MODE.try_lock() else { return false };
    let Some(mode) = privacy.as_mut() else { return false };
    if owner == 0 || successor == 0 || mode.pre_conn_id() != owner || mode.get_impl_key() != key {
        return false;
    }
    if active_display() != (owner, key.to_owned()) { return false; }
    mode.transfer_owner(successor);
    *EXIT_SIGNAL.lock().unwrap() = Some((successor, signal));
    *DISPLAY_OWNER.lock().unwrap() = Some((successor, key.to_owned()));
    true
}

#[inline]
pub fn turn_off_privacy(conn_id: i32, state: Option<PrivacyModeState>) -> Option<ResultType<()>> {
    turn_off_owned(conn_id, state, false).map(|r| r.map(|_| ()))
}

// A local exit must win even if it races a queued repair on the same owner.
pub(crate) fn turn_off_owned(conn_id: i32, state: Option<PrivacyModeState>, repairing: bool) -> Option<ResultType<bool>> {
    let mut guard = PRIVACY_MODE.lock().unwrap();
    let mode = guard.as_mut()?;
    if repairing && (mode.pre_conn_id() != conn_id || get_privacy_mode_conn_id() != Some(conn_id)) {
        return None;
    }
    if conn_id != 0 && mode.pre_conn_id() == 0 {
        unpublish(conn_id);
        return Some(Ok(false));
    }
    let result = mode.turn_off_privacy(conn_id, state);
    if mode.pre_conn_id() == 0 {
        unpublish(conn_id);
    }
    Some(result)
}

#[inline]
pub fn check_on_conn_id(conn_id: i32) -> Option<ResultType<bool>> {
    Some(
        PRIVACY_MODE
            .lock()
            .unwrap()
            .as_ref()?
            .check_on_conn_id(conn_id),
    )
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn set_privacy_mode_state(
    conn_id: i32,
    state: PrivacyModeState,
    impl_key: String,
    ms_timeout: u64,
) -> ResultType<()> {
    let mut c = connect(ms_timeout, "_cm").await?;
    c.send(&Data::PrivacyModeState((conn_id, state, impl_key)))
        .await
}

pub fn get_supported_privacy_mode_impl() -> Vec<(&'static str, &'static str)> {
    #[cfg(target_os = "windows")]
    {
        let mut vec_impls = Vec::new();

        if win_exclude_from_capture::is_supported() {
            vec_impls.push((
                PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE,
                "privacy_mode_impl_mag_tip",
            ));
        } else {
            if display_service::is_privacy_mode_mag_supported() {
                vec_impls.push((PRIVACY_MODE_IMPL_WIN_MAG, "privacy_mode_impl_mag_tip"));
            }
        }

        if is_installed() && crate::platform::windows::self_service_available_for_display() {
            vec_impls.push((
                PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY,
                "privacy_mode_impl_virtual_display_tip",
            ));
        }

        vec_impls
    }
    #[cfg(target_os = "macos")]
    {
        // No translation is intended for privacy_mode_impl_macos_tip as it is a 
        // placeholder for macOS specific privacy mode implementation which currently
        // doesn't provide multiple modes like Windows does.
        vec![(macos::PRIVACY_MODE_IMPL, "privacy_mode_impl_macos_tip")]
    }
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    {
        if linux::supported() {
            return vec![(PRIVACY_MODE_IMPL_LINUX, "Press Ctrl+Shift+P on this computer to exit privacy mode.")];
        }
        Vec::new()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", all(target_os = "linux", feature = "flutter"))))]
    {
        Vec::new()
    }
}

#[inline]
pub fn get_cur_impl_key() -> Option<String> {
    PRIVACY_MODE
        .lock()
        .unwrap()
        .as_ref()
        .map(|pm| pm.get_impl_key().to_owned())
}

#[inline]
pub fn is_current_privacy_mode_impl(impl_key: &str) -> bool {
    if let Some((_, active)) = DISPLAY_OWNER.lock().unwrap().as_ref() {
        return active == impl_key;
    }
    PRIVACY_MODE.try_lock().is_ok_and(|mode| {
        mode.as_ref().is_some_and(|pm| pm.get_impl_key() == impl_key)
    })
}

#[inline]
#[cfg(not(windows))]
pub fn check_privacy_mode_err(
    _privacy_mode_id: i32,
    _display_idx: usize,
    _timeout_millis: u64,
) -> String {
    "".to_owned()
}

#[inline]
#[cfg(windows)]
pub fn check_privacy_mode_err(
    privacy_mode_id: i32,
    display_idx: usize,
    timeout_millis: u64,
) -> String {
    // win magnifier implementation requires a test of creating a capturer.
    if is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG) {
        crate::video_service::test_create_capturer(privacy_mode_id, display_idx, timeout_millis)
    } else {
        "".to_owned()
    }
}

#[inline]
pub fn is_privacy_mode_supported() -> bool {
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    if !linux::supported() && !is_in_privacy_mode() {
        return false;
    }
    !DEFAULT_PRIVACY_MODE_IMPL.is_empty()
}

#[cfg(windows)]
pub(crate) fn image_broker_pid(conn_id: i32) -> Option<u32> {
    let guard = PRIVACY_MODE.try_lock().ok()?;
    let mode = guard.as_ref()?;
    if conn_id == INVALID_PRIVACY_MODE_CONN_ID || mode.pre_conn_id() != conn_id {
        return None;
    }
    mode.image_broker_pid()
}

#[inline]
pub fn get_privacy_mode_conn_id() -> Option<i32> {
    DISPLAY_OWNER.lock().unwrap().as_ref().map(|s| s.0)
}

#[inline]
pub fn is_in_privacy_mode() -> bool {
    get_privacy_mode_conn_id().is_some()
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn coverage(id: i32, key: &str) -> (bool, bool) {
    if get_privacy_mode_conn_id() != Some(id) {
        return (false, false);
    }
    #[cfg(windows)]
    {
        let screen = if key == PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY {
            win_virtual_display::check_current_displays().is_ok()
        } else {
            image_broker_pid(id).is_some_and(|pid| win_topmost_window::check_screen_coverage(pid, id).is_ok())
        };
        return (screen, win_input::covers_input_desktop() == Some(true));
    }
    #[cfg(target_os = "macos")]
    return macos::coverage();
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    {
        let verified = key == PRIVACY_MODE_IMPL_LINUX && linux::verified(id);
        return (verified, verified);
    }
    #[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", feature = "flutter"))))]
    (false, false)
}

#[cfg(windows)]
pub(crate) fn wait_for_privacy_desktop() -> bool {
    // Missing hooks can be repaired. Existing hooks on a temporarily inactive
    // desktop should be left in place until the user returns to that desktop.
    crate::platform::windows::desktop_changed() || win_input::covers_input_desktop() == Some(false)
}
