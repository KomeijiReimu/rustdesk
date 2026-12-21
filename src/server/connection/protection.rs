//! Per-connection intent and live status. The connection loop never joins a
//! driver, display or picture operation while handling an input or video event.
use super::{privacy_mode as mode, AuthConnType, Connection, Subscriber, AUTHED_CONNS};
use base::message_proto::{back_notification::PrivacyModeState as Legacy, option_message::BoolOption,
    Message, PrivacyStatus, TogglePrivacyMode};
use hbb_common::{log, tokio::{self, task, time::Instant}};
use std::{sync::{atomic::{AtomicBool, Ordering}, Arc}, time::Duration};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Work {
    #[default]
    Idle,
    Open,
    Check,
    Repair,
    WaitLogin,
    #[cfg(windows)]
    WaitUnlock,
    Close,
}

pub(super) enum Outcome {
    Verified(String, bool, bool),
    WaitLogin,
    #[cfg(windows)]
    WaitUnlock,
    WaitDesktop(bool, bool),
    Reopen,
    Retry,
    Deferred,
    Unsupported,
    Failed,
    Gone,
    Closed(bool),
    #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
    Picture(u64, bool, Result<(), &'static str>),
}

struct Running {
    started: Instant,
    cancelled: Arc<AtomicBool>,
    task: task::JoinHandle<Outcome>,
    closing: bool,
}

#[derive(Default)]
pub(super) struct State {
    login_handled: bool,
    intent: TogglePrivacyMode,
    manual: bool,
    next: Work,
    retries: usize,
    due: Option<Instant>,
    running: Option<Running>,
    last: Option<PrivacyStatus>,
    exit: mode::ExitSignal,
    off_reason: &'static str,
    legacy_open_pending: bool,
    #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
    picture: Option<Running>,
    picture_failed: bool,
    custom_picture: bool,
}

impl State {
    pub(super) fn exit_signal(&self) -> mode::ExitSignal {
        self.exit.clone()
    }

    fn take_exit(&self) -> Option<(mode::Exit, String)> {
        let mut exit = self.exit.lock().unwrap();
        // An opening worker checks this slot before replacing the old cover.
        // Don't leave a gap between consuming the exit and cancelling the job.
        if exit.is_some() {
            if let Some(job) = &self.running {
                job.cancelled.store(true, Ordering::Release);
            }
        }
        exit.take()
    }

    // Older clients persist the on/off reply as their preference. Inherited
    // protection was already advertised in PeerInfo, not requested by a toggle.
    fn legacy_reply(&mut self, state: &str, requested_on: bool) -> Option<Legacy> {
        let reply = match state {
            "starting" => {
                self.legacy_open_pending = true;
                return None;
            }
            "stopping" => {
                self.legacy_open_pending = false;
                return None;
            }
            "active" | "image_failed" if self.legacy_open_pending => Legacy::PrvOnSucceeded,
            "unsupported" if self.legacy_open_pending => Legacy::PrvNotSupported,
            "failed" if self.legacy_open_pending => Legacy::PrvOnFailed,
            "failed" if !requested_on => Legacy::PrvOffFailed,
            // An inherited or previously confirmed cover can be lost during
            // repair. Only a terminal failure without an owner is an exit.
            "failed" | "unsupported" if requested_on && self.last.as_ref().is_some_and(|s| !s.on) => {
                Legacy::PrvOffUnknown
            }
            "off" if self.off_reason == "lost" => Legacy::PrvOffUnknown,
            "off" if requested_on => Legacy::PrvOffByPeer,
            "off" => Legacy::PrvOffSucceeded,
            // Rejection of another request does not cancel already queued work.
            "denied" => return Some(Legacy::PrvOnFailedDenied),
            _ => return None,
        };
        self.legacy_open_pending = false;
        Some(reply)
    }

    fn wait_to_open(&mut self, work: Work) {
        // A delayed activation must not displace a controller that connected
        // while the desktop was unavailable. No startup retry was attempted.
        self.manual = false;
        self.next = work;
    }

    fn consume_login(&mut self, login: Option<&TogglePrivacyMode>) -> Option<TogglePrivacyMode> {
        if self.login_handled { return None; }
        let request = login.filter(|t| t.on)?;
        self.login_handled = true;
        Some(request.clone())
    }

    fn inherit(&mut self, implementation: &str, login: Option<&TogglePrivacyMode>) {
        self.login_handled = true;
        // Even an opt-out advertises a request ID. Bind inherited updates to
        // it so a delayed exit for the old cover can't cancel a manual switch.
        self.intent = TogglePrivacyMode {
            request_id: login.map_or(0, |request| request.request_id),
            impl_key: implementation.to_owned(),
            on: true,
            ..Default::default()
        };
        self.next = Work::Check;
    }

    #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
    fn cancel_upload(&mut self) {
        if let Some(job) = self.picture.take() {
            // A blocking worker may already be past abort(). Invalidate it at
            // the final platform call too, including same-owner reopenings.
            job.cancelled.store(true, Ordering::Release);
            job.task.abort();
        }
    }

    fn cancel(&mut self) {
        self.exit = Default::default();
        self.off_reason = "";
        #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
        self.cancel_upload();
        if let Some(job) = &self.running {
            job.cancelled.store(true, Ordering::Release);
        }
        self.next = Work::Idle;
        self.due = None;
        self.retries = 0;
    }

    fn close(&mut self, id: i32) {
        // Release a committed cover immediately, even if the old task is still
        // probing the service. Do not acknowledge off until setup has unwound.
        let previous = self.running.take();
        let task = tokio::spawn(async move {
            let released = task::spawn_blocking(move || release(id)).await.unwrap_or(false);
            if let Some(previous) = previous {
                if let Err(err) = previous.task.await {
                    log::warn!("Privacy teardown after cancellation: {err}");
                    return Outcome::Closed(false);
                }
            }
            Outcome::Closed(released && mode::get_privacy_mode_conn_id() != Some(id))
        });
        self.running = Some(Running {
            started: Instant::now(), cancelled: Arc::new(AtomicBool::new(false)), task, closing: true,
        });
    }

    pub(super) async fn completed(&mut self) -> Outcome {
        async fn wait(job: Option<&mut task::JoinHandle<Outcome>>) -> Outcome {
            match job {
                None => std::future::pending().await,
                Some(job) => job.await.unwrap_or_else(|err| {
                    log::warn!("Privacy task failed: {err}");
                    Outcome::Failed
                }),
            }
        }
        let running = self.running.as_mut().map(|r| &mut r.task);
        #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
        {
            return tokio::select! {
                outcome = wait(running) => outcome,
                outcome = wait(self.picture.as_mut().map(|job| &mut job.task)) => {
                    self.picture = None;
                    match outcome {
                        Outcome::Picture(..) => outcome,
                        _ => Outcome::Picture(0, false, Err("Privacy screen image delivery failed")),
                    }
                }
            };
        }
        #[cfg(not(any(windows, all(target_os = "linux", feature = "flutter"))))]
        wait(running).await
    }
}

impl Drop for State {
    fn drop(&mut self) { self.cancel(); }
}

pub(super) fn release(id: i32) -> bool {
    match mode::turn_off_privacy(id, None) {
        Some(Err(error)) => {
            hbb_common::throttled_log!(Duration::from_secs(10), warn, "Privacy cleanup: {error}");
            false
        }
        _ => true,
    }
}

fn can_open(id: i32, manual: bool) -> bool {
    let conns = AUTHED_CONNS.lock().unwrap();
    let mut remotes = conns.iter().filter(|c| c.conn_type == AuthConnType::Remote);
    remotes.clone().any(|c| c.conn_id == id && !c.sender.is_closed())
        && (manual || remotes.all(|c| c.conn_id == id))
}

fn verify(id: i32, key: String) -> Outcome {
    let (screen, input) = mode::coverage(id, &key);
    if mode::get_privacy_mode_conn_id() == Some(id) {
        Outcome::Verified(key, screen, input)
    } else {
        Outcome::Gone
    }
}

// Serialize display changes, not the network loops. A close only needs the
// platform owner lock, never a pending service or driver probe.
static CHANGES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[cfg(windows)]
pub(super) async fn restore_idle_displays() {
    fn idle() -> bool {
        !mode::is_in_privacy_mode()
            && !AUTHED_CONNS.lock().unwrap().iter().any(|c| c.conn_type == AuthConnType::Remote)
    }

    let Ok(permit) = CHANGES.acquire().await else { return; };
    if let Err(error) = task::spawn_blocking(move || {
        // A successor can register while this job waits or restores resolutions.
        // Keep its cover from starting until the last wildcard unplug is done.
        let _permit = permit;
        if !idle() { return; }
        super::display_service::restore_resolutions();
        if idle() {
            if let Err(error) = crate::virtual_display_manager::reset_all() {
                log::warn!("Failed to reset idle virtual displays: {error}");
            }
        }
    }).await {
        log::warn!("Display cleanup worker failed: {error}");
    }
}

async fn run(id: i32, work: Work, request: TogglePrivacyMode, manual: bool, display: usize,
    cancelled: Arc<AtomicBool>, exit: mode::ExitSignal) -> Outcome {
    if work == Work::Check {
        return task::spawn_blocking(move || verify(id, request.impl_key)).await.unwrap_or(Outcome::Failed);
    }
    #[cfg(windows)]
    if work == Work::WaitLogin && task::spawn_blocking(crate::platform::is_prelogin).await.unwrap_or(true) {
        return Outcome::WaitLogin;
    }
    #[cfg(windows)]
    if work == Work::WaitUnlock {
        // Check once per connection tick without starting another broker or
        // holding CHANGES while the secure desktop is selected.
        match task::spawn_blocking(crate::platform::windows::desktop_changed).await {
            Ok(true) => return Outcome::WaitUnlock,
            Ok(false) => {}
            Err(_) => return Outcome::Failed,
        }
    }
    let Ok(_permit) = CHANGES.acquire().await else { return Outcome::Failed; };
    if cancelled.load(Ordering::Acquire) { return Outcome::Gone; }
    if !can_open(id, manual) { return Outcome::Deferred; }
    if work == Work::Repair {
        return task::spawn_blocking(move || {
            // A transient desktop change can resolve during the backoff. Don't
            // remove a working cover or reopen after a local exit or handoff.
            let current = verify(id, request.impl_key);
            let Outcome::Verified(_, screen, input) = current else { return current; };
            if screen && input {
                return current;
            }
            #[cfg(windows)]
            if mode::wait_for_privacy_desktop() { return Outcome::WaitDesktop(screen, input); }
            if cancelled.load(Ordering::Acquire) { return Outcome::Gone; }
            match mode::turn_off_owned(id, None, true) {
                Some(Ok(true)) => Outcome::Reopen,
                None | Some(Ok(false)) => Outcome::Gone,
                Some(Err(_)) => Outcome::Failed,
            }
        }).await.unwrap_or(Outcome::Failed);
    }
    if !mode::is_privacy_mode_supported() { return Outcome::Unsupported; }
    let key = request.impl_key;
    #[cfg(windows)]
    let (key, prepared) = {
        let permission = cancelled.clone();
        let prepare = task::spawn_blocking(move || {
            let selected = if key == mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY {
                key
            } else { mode::get_supported_impl(&key) };
            if selected == mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                && (!crate::platform::is_installed() || !crate::platform::windows::is_self_service_running()) {
                hbb_common::bail!("Virtual display service not running");
            }
            let rx = if permission.load(Ordering::Acquire) { None }
                else { mode::prepare_virtual_display(&selected, id, permission)? };
            Ok::<_, hbb_common::anyhow::Error>((selected, rx))
        }).await;
        match prepare {
            Ok(Ok((selected, Some(rx)))) => match rx.await {
                Ok(Ok(index)) => (selected, index),
                _ => return Outcome::Retry,
            },
            Ok(Ok((selected, None))) => (selected, None),
            _ => return Outcome::Failed,
        }
    };
    if cancelled.load(Ordering::Acquire) || !can_open(id, manual) {
        #[cfg(windows)]
        if let Some(index) = prepared {
            if let Err(e) = task::spawn_blocking(move || mode::release_prepared_display(index)).await {
                log::warn!("Privacy display cleanup task failed: {e}");
            }
        }
        return Outcome::Deferred;
    }
    let result = mode::turn_on_privacy(&key, id, cancelled.clone(), exit.clone(),
        #[cfg(windows)] prepared,
        #[cfg(windows)] request.image_pending,
    ).await;
    task::spawn_blocking(move || {
        match result {
            Some(Ok(true)) => {
                if cancelled.load(Ordering::Acquire) {
                    return if release(id) { Outcome::Gone } else { Outcome::Failed };
                }
                let err = mode::check_privacy_mode_err(id, display, 5_000);
                if err.is_empty() {
                    let outcome = match mode::commit_display(id, manual, &cancelled) {
                        mode::Commit::Active(key) => return verify(id, key),
                        mode::Commit::Contended => Outcome::Deferred,
                        mode::Commit::Lost => Outcome::Gone,
                    };
                    return if release(id) { outcome } else { Outcome::Failed };
                }
                release(id);
                hbb_common::throttled_log!(Duration::from_secs(10), warn, "Privacy capture failed: {err}");
                Outcome::Failed
            }
            Some(Err(err)) => {
                #[cfg(windows)]
                if mode::win_topmost_window::entry_interrupted(&err) {
                    *exit.lock().unwrap() = Some((mode::Exit::Local, key));
                    return Outcome::Gone;
                }
                hbb_common::throttled_log!(Duration::from_secs(10), warn, "Privacy activation failed: {err}");
                #[cfg(windows)]
                {
                    if mode::win_topmost_window::waiting_for_login(&err) { return Outcome::WaitLogin; }
                    if mode::win_topmost_window::waiting_for_desktop(&err) { return Outcome::WaitUnlock; }
                    if mode::win_topmost_window::retryable_open_error(&err) { return Outcome::Retry; }
                }
                Outcome::Failed
            }
            _ => Outcome::Unsupported,
        }
    }).await.unwrap_or(Outcome::Failed)
}

fn verified_state(screen: bool, input: bool, image_failed: bool) -> &'static str {
    match (screen, input, image_failed) {
        (true, true, false) => "active",
        (true, true, true) => "image_failed",
        _ => "partial",
    }
}

impl Connection<'_> {
    pub(super) fn wants_login_protection(&self) -> bool {
        self.lr.restore_privacy.as_ref().is_some_and(|t| t.on)
            && self.privacy_mode && self.peer_keyboard_enabled() && self.is_authed_remote_conn()
            && !self.options_in_login.as_ref().is_some_and(|o| o.disable_keyboard.enum_value() == Ok(BoolOption::Yes))
    }

    pub(super) fn schedule_login_privacy(&mut self) {
        if !self.is_authed_remote_conn() { return; }
        let Some(request) = self.protection.consume_login(self.lr.restore_privacy.as_ref()) else { return; };
        self.request_protection(request, true);
    }

    pub(super) fn resume_inherited_protection(&mut self) {
        let Some(inherited) = self.inherited_privacy.as_ref() else { return; };
        self.protection.inherit(&inherited.implementation, self.lr.restore_privacy.as_ref());
        self.drive_protection();
    }

    pub(super) fn cancel_protection_work(&mut self) {
        self.protection.cancel();
        self.clear_protection_pictures();
    }

    fn clear_protection_pictures(&mut self) {
        self.protection.custom_picture = false;
        self.protection.picture_failed = false;
        #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
        self.cancel_privacy_upload();
        #[cfg(windows)]
        self.cancel_local_picture();
    }

    pub(super) fn revoke_protection(&mut self) {
        if self.protection.next == Work::Close { return; }
        if self.protection.next != Work::Idle || mode::get_privacy_mode_conn_id() == Some(self.inner.id) {
            self.request_protection(TogglePrivacyMode {
                request_id: self.protection.intent.request_id,
                ..Default::default()
            }, false);
            self.protection.off_reason = "revoked";
        } else if self.is_authed_remote_conn() && !self.closed {
            // A Windows desktop picker may still be open. Restoring the
            // permission must not implicitly restore the revoked login intent.
            if let Some(request) = self.protection.consume_login(self.lr.restore_privacy.as_ref()) {
                self.protection.off_reason = "revoked";
                self.send_protection_status(&request, "off", false, false);
            }
        }
    }

    pub(super) fn request_protection(&mut self, mut t: TogglePrivacyMode, automatic: bool) {
        if !self.is_authed_remote_conn() || self.closed { return; }
        if t.impl_key.len() > 128 { t.impl_key.clear(); }
        self.protection.login_handled = true;
        let mut allowed = self.peer_keyboard_enabled() && self.privacy_mode
            && !self.options_in_login.as_ref().is_some_and(|o| o.disable_keyboard.enum_value() == Ok(BoolOption::Yes));
        #[cfg(all(target_os = "linux", feature = "flutter"))]
        if mode::linux::guest_desktop() {
            allowed &= self.services_subed && !self.lock_after_session_end;
        }
        if !automatic && !self.services_subed && t.on { allowed = false; }
        if t.on && !allowed {
            // In particular, don't supersede a Close queued by a permission revoke.
            self.send_protection_status(&t, "denied", false, false);
            return;
        }
        self.cancel_protection_work();
        if t.on {
            mode::follow_active_exit(self.inner.id, self.protection.exit_signal());
        }
        self.protection.intent = t;
        self.protection.manual = !automatic;
        self.protection.next = if self.protection.intent.on { Work::Open } else { Work::Close };
        self.report_protection(if self.protection.intent.on { "starting" } else { "stopping" }, false, false);
        self.drive_protection();
    }

    fn report_protection(&mut self, state: &str, screen: bool, input: bool) {
        let request = self.protection.intent.clone();
        self.send_protection_status(&request, state, screen, input);
    }

    fn send_protection_status(&mut self, request: &TogglePrivacyMode, state: &str, screen: bool, input: bool) {
        let (owner, implementation) = mode::active_display();
        let on = owner == self.inner.id && owner != 0;
        let status = PrivacyStatus {
            request_id: request.request_id, state: state.into(),
            impl_key: if on { implementation } else { request.impl_key.clone() },
            screen: on && screen, input: on && input, on,
            reason: if state == "off" && !on { self.protection.off_reason.into() } else { String::new() },
            ..Default::default()
        };
        if self.protection.last.as_ref() == Some(&status) { return; }
        hbb_common::throttled_log!(Duration::from_millis(200), debug,
            "Remote #{}: privacy state={} on={} screen={} input={} reason={}",
            self.inner.id, state, on, status.screen, status.input, status.reason);
        self.protection.last = Some(status.clone());
        let message = if self.lr.restore_privacy.is_some() {
            let mut msg = Message::new();
            msg.set_privacy_status(status);
            msg
        } else {
            let Some(legacy) = self.protection.legacy_reply(state, request.on) else { return; };
            crate::common::make_privacy_mode_msg(legacy, status.impl_key)
        };
        self.inner.send(message.into());
    }

    pub(super) fn drive_protection(&mut self) {
        if self.closed || self.protection.next == Work::Idle { return; }
        if self.protection.next == Work::Close && !self.protection.running.as_ref().is_some_and(|r| r.closing) {
            self.protection.close(self.inner.id);
            return;
        }
        if let Some(job) = &self.protection.running {
            // A first virtual display can legitimately need 20s of driver
            // stabilization. A deadline is not a cancellation or a confirmation.
            if job.started.elapsed() >= Duration::from_secs(10) && !job.cancelled.load(Ordering::Acquire) {
                self.report_protection("unknown", false, false);
            }
            return;
        }
        if self.protection.due.is_some_and(|at| Instant::now() < at) { return; }
        let id = self.inner.id;
        let work = self.protection.next;
        if work != Work::Close && (!self.privacy_mode || !self.peer_keyboard_enabled()) {
            self.revoke_protection();
            return;
        }
        if work == Work::Open && !self.protection.manual && !can_open(id, false) {
            self.report_protection("deferred", false, false);
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run(id, work, self.protection.intent.clone(),
            self.protection.manual && work == Work::Open, self.display_idx, cancelled.clone(),
            self.protection.exit_signal()));
        self.protection.running = Some(Running { started: Instant::now(), cancelled, task, closing: false });
    }

    fn retry_protection(&mut self, work: Work) {
        const DELAYS: [u64; 4] = [1, 2, 4, 8];
        if let Some(seconds) = DELAYS.get(self.protection.retries) {
            self.protection.next = work;
            self.protection.retries += 1;
            self.protection.due = Some(Instant::now() + Duration::from_secs(*seconds));
        } else {
            self.protection.next = Work::Idle;
            self.protection_failed("failed");
        }
    }

    fn protection_failed(&mut self, failure: &str) {
        if self.protection.off_reason == "lost" && mode::get_privacy_mode_conn_id() != Some(self.inner.id) {
            self.report_protection("off", false, false);
            self.protection.intent.on = false;
        } else {
            self.report_protection(failure, false, false);
        }
    }

    pub(super) fn finish_protection(&mut self, result: Outcome) {
        #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
        if let Outcome::Picture(id, reset, outcome) = result {
            self.picture_result(id, reset, outcome);
            return;
        }
        let Some(job) = self.protection.running.take() else { return; };
        if job.cancelled.load(Ordering::Acquire) || self.closed {
            self.drive_protection();
            return;
        }
        // The platform may have unpublished while this job was finishing.
        // Consume its cause here if the owner-channel wake is still queued.
        if let Some((exit, key)) = self.protection.take_exit() {
            self.finish_platform_exit(exit, key);
            return;
        }
        let work = self.protection.next;
        self.protection.next = Work::Idle;
        self.protection.due = None;
        match result {
            Outcome::Verified(key, screen, input) => {
                if mode::get_privacy_mode_conn_id() != Some(self.inner.id) {
                    self.report_protection("unknown", false, false);
                    return;
                }
                self.protection.intent.impl_key = key;
                self.protection.off_reason = "";
                self.protection.manual = false;
                #[cfg(windows)]
                if screen && (work != Work::Check || self.local_picture.is_none())
                    && self.protection.intent.impl_key != mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY {
                    self.request_local_picture();
                }
                let failed = self.protection.picture_failed;
                #[cfg(windows)]
                let failed = failed || !self.protection.custom_picture && self.local_picture_failed();
                #[cfg(all(target_os = "linux", feature = "flutter"))]
                let failed = failed || mode::linux::local_picture_failed(self.inner.id);
                self.report_protection(verified_state(screen, input, failed), screen, input);
                if screen && input {
                    self.protection.retries = 0;
                    self.protection.next = Work::Check;
                } else {
                    self.retry_protection(Work::Repair);
                }
            }
            Outcome::WaitLogin => {
                self.protection.wait_to_open(Work::WaitLogin);
                self.report_protection("login", false, false);
            }
            #[cfg(windows)]
            Outcome::WaitUnlock => {
                self.protection.wait_to_open(Work::WaitUnlock);
                self.report_protection("deferred", false, false);
            }
            Outcome::WaitDesktop(screen, input) => {
                // Skipping repair while the secure desktop is selected is not
                // a failed attempt. Continue observing until it switches back.
                self.protection.retries = self.protection.retries.saturating_sub(1);
                self.protection.next = Work::Check;
                self.report_protection("partial", screen, input);
            }
            Outcome::Reopen => {
                self.clear_protection_pictures();
                self.protection.off_reason = "lost";
                self.protection.next = Work::Open;
                self.report_protection("retrying", false, false);
                self.drive_protection();
            }
            Outcome::Deferred => {
                self.protection.next = Work::Open;
                self.protection.manual = false;
                self.report_protection("deferred", false, false);
            }
            Outcome::Retry => {
                self.report_protection("retrying", false, false);
                self.retry_protection(Work::Open);
            }
            Outcome::Unsupported => self.protection_failed("unsupported"),
            Outcome::Failed | Outcome::Closed(false) => self.protection_failed("failed"),
            Outcome::Gone if work == Work::Check && self.protection.last.as_ref().is_some_and(|s| s.on) => {
                // Unpublication can race the platform's reason notification.
                // Keep this request valid for one tick, without claiming coverage.
                self.clear_protection_pictures();
                self.protection.next = Work::Check;
                self.report_protection("unknown", false, false);
            }
            Outcome::Closed(true) | Outcome::Gone => {
                self.clear_protection_pictures();
                if matches!(work, Work::Check | Work::Repair) {
                    self.protection.off_reason = "lost";
                }
                self.report_protection("off", false, false);
                self.protection.intent.on = false;
            }
            #[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
            Outcome::Picture(..) => unreachable!(),
        }
    }

    pub(super) fn protection_ended(&mut self, state: mode::PrivacyModeState, key: String) {
        if mode::get_privacy_mode_conn_id() == Some(self.inner.id) || !self.protection.intent.on { return; }
        if let Some((exit, key)) = self.protection.take_exit() {
            self.finish_platform_exit(exit, key);
        } else if !matches!(state, mode::PrivacyModeState::PlatformExit) {
            self.end_protection(key, matches!(state, mode::PrivacyModeState::OffUnknown), "");
        }
    }

    fn finish_platform_exit(&mut self, exit: mode::Exit, key: String) {
        let reason = if exit == mode::Exit::Local { "local" } else { "lost" };
        self.end_protection(key, exit == mode::Exit::Retry, reason);
    }

    fn end_protection(&mut self, key: String, retry: bool, reason: &'static str) {
        let retry = retry
            && self.privacy_mode && self.peer_keyboard_enabled();
        let retries = self.protection.retries;
        self.cancel_protection_work();
        self.protection.off_reason = reason;
        self.protection.intent.impl_key = key;
        self.protection.manual = false;
        if retry {
            self.protection.retries = retries;
            self.report_protection("retrying", false, false);
            self.retry_protection(Work::Open);
        } else {
            // The platform, not a client's OFF request, ended this protection.
            self.report_protection("off", false, false);
            self.protection.intent.on = false;
        }
    }
}

#[cfg(any(windows, all(target_os = "linux", feature = "flutter")))]
impl Connection<'_> {
    pub(super) fn cancel_privacy_upload(&mut self) {
        self.privacy_image = Default::default();
        self.protection.cancel_upload();
    }

    pub(super) fn deliver_picture(&mut self, id: u64, payload: Vec<u8>) {
        let reset = payload == [255];
        if self.protection.picture.is_some() {
            self.picture_result(id, reset, Err("Privacy screen image delivery in progress"));
            return;
        }
        let owner = self.inner.id;
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = cancelled.clone();
        let task = task::spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            let result = mode::linux::send_screen_image(owner, &payload, &token);
            #[cfg(windows)]
            let result = mode::win_topmost_window::send_screen_image(owner, &payload, &token);
            Outcome::Picture(id, reset, result)
        });
        self.protection.picture = Some(Running { started: Instant::now(), cancelled, task, closing: false });
    }

    fn picture_result(&mut self, id: u64, reset: bool, outcome: Result<(), &'static str>) {
        self.protection.picture_failed = outcome.is_err();
        if outcome.is_ok() {
            self.protection.custom_picture = !reset;
            #[cfg(windows)]
            if reset { self.request_local_picture(); }
        }
        let mut reply = Message::new();
        reply.set_privacy_screen_image(base::message_proto::PrivacyScreenImage {
            id, reply: true, error: outcome.err().unwrap_or_default().into(), ..Default::default()
        });
        self.inner.send(reply.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_exit_cannot_follow_a_replacement_request() {
        let mut state = State::default();
        let previous = state.exit_signal();
        state.cancel();
        *previous.lock().unwrap() = Some((mode::Exit::Local, "mag".into()));
        assert_eq!(state.take_exit(), None);
        *state.exit_signal().lock().unwrap() = Some((mode::Exit::Local, "mag".into()));
        assert_eq!(state.take_exit(), Some((mode::Exit::Local, "mag".into())));
        assert_eq!(state.take_exit(), None);
    }

    #[tokio::test]
    async fn exit_during_switch_cancels_preparation_before_consuming_the_signal() {
        let mut state = State::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        state.running = Some(Running {
            started: Instant::now(), cancelled: cancelled.clone(), closing: false,
            task: tokio::spawn(async { Outcome::Failed }),
        });
        let signal = state.exit_signal();
        *signal.lock().unwrap() = Some((mode::Exit::Local, "mag".into()));
        assert_eq!(state.take_exit(), Some((mode::Exit::Local, "mag".into())));
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn legacy_repair_reports_only_terminal_loss_of_the_cover() {
        let mut state = State::default();
        state.inherit("existing", None);
        state.last = Some(PrivacyStatus { on: true, ..Default::default() });
        assert_eq!(state.legacy_reply("failed", true), None);
        state.last = Some(PrivacyStatus::default());
        assert_eq!(state.legacy_reply("retrying", true), None);
        assert_eq!(state.legacy_reply("failed", true), Some(Legacy::PrvOffUnknown));
        assert_eq!(state.legacy_reply("starting", true), None);
        assert_eq!(state.legacy_reply("active", true), Some(Legacy::PrvOnSucceeded));
        assert_eq!(state.legacy_reply("unsupported", true), Some(Legacy::PrvOffUnknown));
        state.off_reason = "lost";
        assert_eq!(state.legacy_reply("off", true), Some(Legacy::PrvOffUnknown));
        state.off_reason = "local";
        assert_eq!(state.legacy_reply("off", true), Some(Legacy::PrvOffByPeer));
        state.off_reason = "revoked";
        assert_eq!(state.legacy_reply("off", false), Some(Legacy::PrvOffSucceeded));
    }

    #[test]
    fn legacy_probes_do_not_rewrite_preferences_or_repeat_switch_replies() {
        let mut state = State::default();
        state.inherit("existing", None);
        for check in ["active", "unknown", "partial", "retrying", "active", "image_failed"] {
            assert_eq!(state.legacy_reply(check, true), None);
        }
        assert_eq!(state.legacy_reply("off", true), Some(Legacy::PrvOffByPeer));
        assert_eq!(state.legacy_reply("starting", true), None);
        assert_eq!(state.legacy_reply("off", true), Some(Legacy::PrvOffByPeer));
        for check in ["starting", "login", "deferred", "unknown", "partial"] {
            assert_eq!(state.legacy_reply(check, true), None);
        }
        assert_eq!(state.legacy_reply("active", true), Some(Legacy::PrvOnSucceeded));
        assert_eq!(state.legacy_reply("partial", true), None);
        assert_eq!(state.legacy_reply("active", true), None);
        assert_eq!(state.legacy_reply("starting", true), None);
        assert_eq!(state.legacy_reply("failed", true), Some(Legacy::PrvOnFailed));
        assert_eq!(state.legacy_reply("starting", true), None);
        assert_eq!(state.legacy_reply("stopping", false), None);
        assert_eq!(state.legacy_reply("active", true), None);
        assert_eq!(state.legacy_reply("off", false), Some(Legacy::PrvOffSucceeded));
    }

    #[cfg(windows)]
    #[test]
    fn secure_desktop_wait_outlasts_the_retry_budget_and_can_be_cancelled() {
        let mut state = State::default();
        state.intent = TogglePrivacyMode { request_id: 17, on: true, ..Default::default() };
        state.manual = true;
        state.retries = 2;
        for _ in 0..90 {
            state.wait_to_open(Work::WaitUnlock);
            assert!(state.next == Work::WaitUnlock && !state.manual);
            assert_eq!(state.retries, 2);
            assert_eq!(state.intent.request_id, 17);
        }
        state.cancel();
        assert!(state.next == Work::Idle);
    }

    #[test]
    fn revocation_while_waiting_for_a_desktop_consumes_login_once() {
        let mut state = State::default();
        let login = TogglePrivacyMode { on: true, request_id: 73, ..Default::default() };
        assert_eq!(state.consume_login(Some(&login)).unwrap().request_id, 73);
        assert!(state.consume_login(Some(&login)).is_none());
        assert!(State::default().consume_login(Some(&login)).is_some());
    }

    #[test]
    fn inherited_cover_uses_the_successors_login_id_even_when_auto_start_is_off() {
        let mut state = State::default();
        let opt_out = TogglePrivacyMode { request_id: 42, ..Default::default() };
        state.inherit("existing", Some(&opt_out));
        assert_eq!(state.intent.request_id, 42);
        assert!(state.intent.on && state.login_handled && state.next == Work::Check);
        assert_eq!(state.intent.impl_key, "existing");
        state.inherit("existing", None);
        assert_eq!(state.intent.request_id, 0);
    }

    #[test]
    fn protection_requires_both_screen_and_input() {
        for (screen, input) in [(false, false), (true, false), (false, true)] {
            assert_eq!(verified_state(screen, input, false), "partial");
        }
        assert_eq!(verified_state(true, true, true), "image_failed");
        assert_eq!(verified_state(true, true, false), "active");
    }

    #[tokio::test]
    async fn delayed_cover_does_not_hold_the_connection_loop_and_can_be_cancelled() {
        let mut state = State::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        state.running = Some(Running { started: Instant::now(), cancelled: cancelled.clone(), closing: false,
            task: tokio::spawn(async move { rx.await.unwrap() }) });
        tokio::select! {
            _ = state.completed() => panic!("unexpected early completion"),
            _ = tokio::task::yield_now() => state.cancel(),
        }
        assert!(cancelled.load(Ordering::Acquire));
        assert!(tx.send(Outcome::Gone).is_ok());
        assert!(matches!(state.completed().await, Outcome::Gone));
    }

    #[tokio::test]
    async fn off_waits_for_the_cancelled_setup_without_blocking_the_caller() {
        let mut state = State::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.running = Some(Running {
            started: Instant::now(), cancelled: Arc::new(AtomicBool::new(false)), closing: false,
            task: tokio::spawn(async move { rx.await.unwrap() }),
        });
        state.cancel();
        state.close(i32::MAX);
        assert!(tokio::time::timeout(Duration::from_millis(25), state.completed()).await.is_err());
        assert!(tx.send(Outcome::Gone).is_ok());
        assert!(matches!(state.completed().await, Outcome::Closed(true)));
    }
}
