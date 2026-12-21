use super::{win_input::Stop, PrivacyMode, INVALID_PRIVACY_MODE_CONN_ID};
use crate::{
    platform::windows::{
        desktop_changed, get_current_process_session_id, get_session_id_of_process, get_user_token,
    },
    privacy_mode::PrivacyModeState,
};
use hbb_common::{allow_err, anyhow, bail, log, ResultType};
use std::{
    ffi::CString,
    io::Error,
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        minwindef::{BOOL, FALSE, LPARAM, TRUE},
        ntdef::{HANDLE, NULL},
        windef::{HDC, HMONITOR, HWND, RECT},
    },
    um::{
        handleapi::CloseHandle,
        libloaderapi::{GetModuleHandleA, GetProcAddress},
        memoryapi::{VirtualAllocEx, WriteProcessMemory},
        processthreadsapi::{
            CreateProcessAsUserW, GetProcessId, QueueUserAPC, ResumeThread, TerminateProcess,
            PROCESS_INFORMATION, STARTUPINFOW,
        },
        synchapi::WaitForSingleObject,
        winbase::{
            WTSGetActiveConsoleSessionId, CREATE_SUSPENDED, DETACHED_PROCESS, WAIT_OBJECT_0,
        },
        winnt::{MEM_COMMIT, PAGE_READWRITE},
        winuser::*,
    },
};

pub(super) const PRIVACY_MODE_IMPL: &str = "privacy_mode_impl_mag";

pub const ORIGIN_PROCESS_EXE: &'static str = "C:\\Windows\\System32\\RuntimeBroker.exe";
pub const WIN_TOPMOST_INJECTED_PROCESS_EXE: &'static str = "RuntimeBroker_rustdesk.exe";
pub const INJECTED_PROCESS_EXE: &'static str = WIN_TOPMOST_INJECTED_PROCESS_EXE;
pub(super) const PRIVACY_WINDOW_CLASS: &'static str = "RustDeskPrivacyWindowClass";
pub(super) const PRIVACY_WINDOW_NAME: &'static str = "RustDeskPrivacyWindow";
const PRIVACY_WINDOW_WAIT_MILLIS: u128 = 1_000;
const PRIVACY_WINDOW_WAIT_EXTRA_MONITOR_MILLIS: u128 = 500;
const PRIVACY_WINDOW_POLL_INTERVAL_MILLIS: u64 = 25;
const WM_RUSTDESK_SHOW_WINDOWS: u32 = WM_APP + 3;
const WM_RUSTDESK_HIDE_WINDOWS: u32 = WM_APP + 4;
const PAINTED_OWNER: &[u8] = b"RustDesk.Privacy.PaintedOwner.2\0";

#[derive(Debug)]
enum OpenError {
    NoActiveConsole,
    DesktopNotReady,
    Interrupted,
    SessionNotReady { prelogin: bool, code: i32 },
    CoverageTimeout {
        pid: u32,
        detail: String,
        exited: bool,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoActiveConsole => f.write_str("No active console session"),
            Self::DesktopNotReady => f.write_str("Cannot confirm privacy coverage on the active desktop"),
            Self::Interrupted => f.write_str("Privacy mode entry interrupted locally"),
            Self::SessionNotReady { prelogin, code } => {
                write!(f, "Privacy desktop not ready (prelogin={prelogin}, error={code})")
            }
            Self::CoverageTimeout { detail, .. } => f.write_str(detail),
        }
    }
}

impl std::error::Error for OpenError {}

pub(crate) fn retryable_open_error(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<OpenError>(),
        Some(
            OpenError::NoActiveConsole
                | OpenError::DesktopNotReady
                | OpenError::SessionNotReady { .. }
                | OpenError::CoverageTimeout { exited: true, .. }
        )
    )
}

pub(crate) fn waiting_for_login(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<OpenError>(),
        Some(OpenError::SessionNotReady { prelogin: true, .. })
    )
}

pub(crate) fn waiting_for_desktop(err: &anyhow::Error) -> bool {
    // A username can precede both Explorer and the fallback shell. In that
    // interval the desktop helper reports ERROR_INVALID_PARAMETER (PID 0).
    matches!(
        err.downcast_ref::<OpenError>(),
        Some(OpenError::DesktopNotReady | OpenError::SessionNotReady { prelogin: false, code: 87 })
    )
}

pub(crate) fn entry_interrupted(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<OpenError>(), Some(OpenError::Interrupted))
}

fn entry_failure(error: anyhow::Error, stop: Stop) -> anyhow::Error {
    // Before first paint there is no owner to receive the normal local-exit
    // notification. An independent hook exit takes precedence over a retry.
    match stop {
        Stop::Requested => error,
        Stop::Local => OpenError::Interrupted.into(),
        Stop::Lost => anyhow::anyhow!("Privacy input hook stopped during setup"),
    }
}

fn token_error(code: i32, prelogin: Option<bool>) -> anyhow::Error {
    // The existing token helper reports ERROR_INVALID_PARAMETER when there
    // is no user shell yet. Never treat access denial as a login transition.
    if let (87 | 1008 | 1312, Some(prelogin)) = (code, prelogin) {
        return OpenError::SessionNotReady { prelogin, code }.into();
    }
    anyhow::anyhow!("Failed to get token of current user (error={code})")
}

fn session_prelogin(session_id: u32) -> Option<bool> {
    extern "C" {
        fn get_session_user_info(buffer: *mut u16, size_bytes: u32, session_id: u32) -> u32;
    }
    // A successful WTSUserName query includes the terminator; zero bytes
    // means the query failed, not that the user hasn't logged in.
    let mut first = 0u16;
    let bytes = unsafe { get_session_user_info(&mut first, size_of::<u16>() as _, session_id) };
    (bytes == size_of::<u16>() as u32).then_some(first == 0)
}

fn active_session() -> ResultType<u32> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == u32::MAX {
        bail!(OpenError::NoActiveConsole);
    }
    if session == 0 || get_current_process_session_id() != Some(session) {
        bail!("Privacy window session mismatch");
    }
    Ok(session)
}

struct WindowHandlers {
    hthread: u64,
    hprocess: u64,
}

impl Drop for WindowHandlers {
    fn drop(&mut self) {
        self.reset(false);
    }
}

impl WindowHandlers {
    fn reset(&mut self, wait_for_exit: bool) -> bool {
        let mut exited = false;
        unsafe {
            if self.hprocess != 0 {
                let terminated = TerminateProcess(self.hprocess as _, 0);
                exited = wait_for_exit
                    && terminated != FALSE
                    && WaitForSingleObject(self.hprocess as _, 1_000) == WAIT_OBJECT_0;
                CloseHandle(self.hprocess as _);
            }
            self.hprocess = 0;
            if self.hthread != 0 {
                CloseHandle(self.hthread as _);
            }
            self.hthread = 0;
        }
        exited
    }

    fn is_default(&self) -> bool {
        self.hthread == 0 && self.hprocess == 0
    }
}

pub struct PrivacyModeImpl {
    impl_key: String,
    conn_id: i32,
    handlers: WindowHandlers,
    hwnd: u64,
}

impl PrivacyMode for PrivacyModeImpl {
    fn is_async_privacy_mode(&self) -> bool {
        false
    }

    fn init(&self) -> ResultType<()> {
        Ok(())
    }

    fn clear(&mut self) {
        allow_err!(self.turn_off_privacy(self.conn_id, None));
    }

    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool> {
        self.turn_on_privacy_with_image(conn_id, false)
    }

    fn turn_on_privacy_with_image(
        &mut self,
        conn_id: i32,
        _image_pending: bool,
    ) -> ResultType<bool> {
        if self.check_on_conn_id(conn_id)? {
            log::debug!("Privacy mode of conn {} is already on", conn_id);
            return Ok(true);
        }

        let exe_file = std::env::current_exe()?;
        if let Some(cur_dir) = exe_file.parent() {
            if !cur_dir.join("WindowInjection.dll").exists() {
                return Ok(false);
            }
        } else {
            bail!(
                "Invalid exe parent for {}",
                exe_file.to_string_lossy().as_ref()
            );
        }

        if !self.handlers.is_default() && self.image_broker_pid().is_none() {
            self.stop();
        }
        if self.handlers.is_default() {
            self.start()?;
        }

        if let Err(e) = self.show_privacy_windows(conn_id) {
            return Err(self.open_failed(e));
        }
        Ok(true)
    }

    fn turn_off_privacy(
        &mut self,
        conn_id: i32,
        state: Option<PrivacyModeState>,
    ) -> ResultType<bool> {
        self.check_off_conn_id(conn_id)?;
        let unhook_result = super::win_input::unhook();
        let hide_result = match self.image_broker_pid() {
            Some(pid) => find_privacy_hwnds(pid)
                .and_then(|hwnds| set_privacy_windows_visible(&hwnds, None)),
            None => Ok(0),
        };
        if hide_result.is_err() {
            self.stop();
        }

        // Continue local state cleanup even after stop(); the broker has
        // been torn down, so keeping conn_id/hwnd would leave stale state.
        if self.conn_id != INVALID_PRIVACY_MODE_CONN_ID {
            // Only publish the off state after the hide message was posted.
            // Otherwise the peer may receive a success-like state and then a
            // failed turn-off response for the same request.
            if hide_result.is_ok() && unhook_result.is_ok() {
                if let Some(state) = state {
                    allow_err!(super::set_privacy_mode_state(
                        conn_id,
                        state,
                        PRIVACY_MODE_IMPL.to_string(),
                        1_000
                    ));
                }
            }
            self.conn_id = INVALID_PRIVACY_MODE_CONN_ID.to_owned();
            self.hwnd = 0;
        }

        hide_result?;
        unhook_result.map(|stop| stop.finish(conn_id, &self.impl_key))
    }

    #[inline]
    fn pre_conn_id(&self) -> i32 {
        self.conn_id
    }

    fn transfer_owner(&mut self, conn_id: i32) {
        self.conn_id = conn_id;
        if let Some(pid) = self.image_broker_pid() {
            allow_err!(find_privacy_hwnds(pid)
                .and_then(|hwnds| set_privacy_windows_visible(&hwnds, Some(conn_id))));
        }
    }

    #[inline]
    fn get_impl_key(&self) -> &str {
        &self.impl_key
    }

    fn image_broker_pid(&self) -> Option<u32> {
        // A window discovered by name alone is not proof that we own its renderer.
        if self.handlers.hprocess == 0
            || unsafe { WaitForSingleObject(self.handlers.hprocess as _, 0) } == WAIT_OBJECT_0
        {
            return None;
        }
        let pid = unsafe { GetProcessId(self.handlers.hprocess as _) };
        (pid != 0).then_some(pid)
    }
}

impl PrivacyModeImpl {
    pub fn new(impl_key: &str) -> Self {
        Self {
            impl_key: impl_key.to_owned(),
            conn_id: INVALID_PRIVACY_MODE_CONN_ID,
            handlers: WindowHandlers {
                hthread: 0,
                hprocess: 0,
            },
            hwnd: 0,
        }
    }

    #[inline]
    pub fn get_hwnd(&self) -> u64 {
        self.hwnd
    }

    pub fn start(&mut self) -> ResultType<()> {
        if self.handlers.hprocess != 0 {
            return Ok(());
        }

        log::info!("Start privacy mode window broker, check_update_broker_process");
        if let Err(e) = crate::platform::windows::check_update_broker_process() {
            log::warn!(
                "Failed to check update broker process. Privacy mode may not work properly. {}",
                e
            );
        }

        let exe_file = std::env::current_exe()?;
        let Some(cur_dir) = exe_file.parent() else {
            bail!("Cannot get parent of current exe file");
        };

        let dll_file = cur_dir.join("WindowInjection.dll");
        if !dll_file.exists() {
            bail!(
                "Failed to find required file {}",
                dll_file.to_string_lossy().as_ref()
            );
        }

        // A same-named window without our process handle may be an old
        // renderer. Do not adopt it or send it the user's image.
        if !find_privacy_hwnds(0)?.is_empty() {
            bail!("A privacy window from another process is still present");
        }

        // let cmdline = cur_dir.join("MiniBroker.exe").to_string_lossy().to_string();
        let cmdline = cur_dir
            .join(INJECTED_PROCESS_EXE)
            .to_string_lossy()
            .to_string();

        unsafe {
            // The path goes in as `lpApplicationName` too: given only a command line, Windows
            // treats every whitespace-delimited prefix as a candidate image, and the default
            // install path contains a space.
            let app_utf16: Vec<u16> = cmdline.encode_utf16().chain(Some(0).into_iter()).collect();
            let mut cmd_utf16: Vec<u16> = format!("\"{cmdline}\"")
                .encode_utf16()
                .chain(Some(0).into_iter())
                .collect();

            let mut start_info = STARTUPINFOW {
                cb: 0,
                lpReserved: NULL as _,
                lpDesktop: NULL as _,
                lpTitle: NULL as _,
                dwX: 0,
                dwY: 0,
                dwXSize: 0,
                dwYSize: 0,
                dwXCountChars: 0,
                dwYCountChars: 0,
                dwFillAttribute: 0,
                dwFlags: 0,
                wShowWindow: 0,
                cbReserved2: 0,
                lpReserved2: NULL as _,
                hStdInput: NULL as _,
                hStdOutput: NULL as _,
                hStdError: NULL as _,
            };
            let mut proc_info = PROCESS_INFORMATION {
                hProcess: NULL as _,
                hThread: NULL as _,
                dwProcessId: 0,
                dwThreadId: 0,
            };

            let session_id = active_session()?;
            let token = get_user_token(session_id, true);
            if token.is_null() {
                let code = Error::last_os_error().raw_os_error().unwrap_or_default();
                return Err(token_error(code, session_prelogin(session_id)));
            }

            let create_res = CreateProcessAsUserW(
                token,
                app_utf16.as_ptr() as _,
                cmd_utf16.as_mut_ptr() as _,
                NULL as _,
                NULL as _,
                FALSE,
                CREATE_SUSPENDED | DETACHED_PROCESS,
                NULL,
                NULL as _,
                &mut start_info,
                &mut proc_info,
            );
            CloseHandle(token);
            if 0 == create_res {
                bail!(
                    "Failed to create privacy window process {}, error {}",
                    cmdline,
                    Error::last_os_error()
                );
            };

            if let Err(e) = inject_dll(
                proc_info.hProcess,
                proc_info.hThread,
                dll_file.to_string_lossy().as_ref(),
            ) {
                TerminateProcess(proc_info.hProcess, 0);
                CloseHandle(proc_info.hThread);
                CloseHandle(proc_info.hProcess);
                return Err(e);
            }

            if 0xffffffff == ResumeThread(proc_info.hThread) {
                TerminateProcess(proc_info.hProcess, 0);
                CloseHandle(proc_info.hThread);
                CloseHandle(proc_info.hProcess);

                bail!(
                    "Failed to create privacy window process, error {}",
                    Error::last_os_error()
                );
            }

            self.handlers.hthread = proc_info.hThread as _;
            self.handlers.hprocess = proc_info.hProcess as _;
        }

        Ok(())
    }

    #[inline]
    pub fn stop(&mut self) {
        self.handlers.reset(false);
    }

    fn open_failed(&mut self, mut error: anyhow::Error) -> anyhow::Error {
        if let Some(OpenError::CoverageTimeout { pid, exited, .. }) = error.downcast_mut() {
            let owned = self.image_broker_pid() == Some(*pid);
            *exited = self.handlers.reset(owned);
        } else if retryable_open_error(&error) {
            if !self.handlers.reset(true) {
                return anyhow::anyhow!("Cannot confirm privacy window shutdown after a desktop change");
            }
        } else {
            self.stop();
        }
        error
    }

    fn show_privacy_windows(&mut self, conn_id: i32) -> ResultType<()> {
        let pid = self.image_broker_pid()
            .ok_or_else(|| anyhow::anyhow!("Privacy window process unavailable"))?;
        let hwnds = wait_find_privacy_hwnds(pid, PRIVACY_WINDOW_WAIT_MILLIS, None)?;
        if hwnds.is_empty() {
            bail!("No privacy window created");
        }

        super::win_input::hook()?;
        let shown = set_privacy_windows_visible(&hwnds, Some(conn_id))
            .and_then(|_| wait_find_privacy_hwnds(pid, PRIVACY_WINDOW_WAIT_MILLIS, Some(conn_id)))
            .and_then(|visible| {
                if !super::win_input::is_active() {
                    bail!("Privacy input hook inactive");
                }
                visible
                    .first()
                    .copied()
                    .ok_or_else(|| anyhow::anyhow!("No visible privacy window created"))
            });
        match shown {
            Ok(hwnd) => {
                self.conn_id = conn_id;
                self.hwnd = hwnd as _;
                Ok(())
            }
            Err(e) => {
                let hidden = set_privacy_windows_visible(&hwnds, None);
                let stopped = super::win_input::unhook()?;
                Err(entry_failure(hidden.err().unwrap_or(e), stopped))
            }
        }
    }
}

impl Drop for PrivacyModeImpl {
    fn drop(&mut self) {
        if self.conn_id != INVALID_PRIVACY_MODE_CONN_ID {
            allow_err!(self.turn_off_privacy(self.conn_id, None));
        }
    }
}

unsafe fn inject_dll<'a>(hproc: HANDLE, hthread: HANDLE, dll_file: &'a str) -> ResultType<()> {
    let dll_file_utf16: Vec<u16> = dll_file.encode_utf16().chain(Some(0).into_iter()).collect();

    let buf = VirtualAllocEx(
        hproc,
        NULL as _,
        dll_file_utf16.len() * 2,
        MEM_COMMIT,
        PAGE_READWRITE,
    );
    if buf.is_null() {
        bail!("Failed VirtualAllocEx");
    }

    let mut written: usize = 0;
    if 0 == WriteProcessMemory(
        hproc,
        buf,
        dll_file_utf16.as_ptr() as _,
        dll_file_utf16.len() * 2,
        &mut written,
    ) {
        bail!("Failed WriteProcessMemory");
    }

    let kernel32_modulename = CString::new("kernel32")?;
    let hmodule = GetModuleHandleA(kernel32_modulename.as_ptr() as _);
    if hmodule.is_null() {
        bail!("Failed GetModuleHandleA");
    }

    let load_librarya_name = CString::new("LoadLibraryW")?;
    let load_librarya = GetProcAddress(hmodule, load_librarya_name.as_ptr() as _);
    if load_librarya.is_null() {
        bail!("Failed GetProcAddress of LoadLibraryW");
    }

    if 0 == QueueUserAPC(Some(std::mem::transmute(load_librarya)), hthread, buf as _) {
        bail!("Failed QueueUserAPC");
    }

    Ok(())
}

pub(crate) fn check_screen_coverage(pid: u32, owner: i32) -> ResultType<()> {
    if owner == INVALID_PRIVACY_MODE_CONN_ID {
        bail!("Privacy window owner unavailable");
    }
    wait_find_privacy_hwnds(pid, 0, Some(owner)).map(|_| ())
}

fn privacy_window_wait_millis(base_millis: u128, monitor_count: usize) -> u128 {
    if base_millis == 0 {
        return 0;
    }
    // Privacy Mode 1 creates one overlay per monitor. Keep the single-monitor
    // wait as the base and add time for each extra overlay before coverage
    // verification times out.
    base_millis
        + (monitor_count.saturating_sub(1) as u128) * PRIVACY_WINDOW_WAIT_EXTRA_MONITOR_MILLIS
}

fn wait_find_privacy_hwnds(pid: u32, msecs: u128, owner: Option<i32>) -> ResultType<Vec<HWND>> {
    let tm_begin = Instant::now();
    let require_visible = owner.is_some();
    loop {
        if pid == 0 || get_session_id_of_process(pid) != Some(active_session()?) {
            bail!("Privacy window process or session changed");
        }
        // Visible windows on the previous desktop do not establish coverage
        // during a lock or secure-desktop transition. Never switch desktops here.
        if desktop_changed() {
            bail!(OpenError::DesktopNotReady);
        }
        let monitor_rects = get_monitor_rects()?;
        if monitor_rects.is_empty() {
            bail!("No privacy monitor found");
        }
        let hwnds = find_privacy_hwnds(pid)?;
        let visible_hwnds = if let Some(owner) = owner {
            filter_visible_hwnds(&hwnds, owner)
        } else {
            Vec::new()
        };
        let covered_hwnds = if require_visible {
            visible_hwnds.as_slice()
        } else {
            hwnds.as_slice()
        };
        let covered = count_covered_monitors(covered_hwnds, &monitor_rects);
        // HIDE is posted asynchronously. A quick re-enable by the same owner
        // must not accept the previous activation's paint receipts.
        let ready = require_visible || hwnds.iter().all(|&hwnd| unsafe { IsWindowVisible(hwnd) == FALSE });
        if ready && covered == monitor_rects.len() {
            return Ok(if require_visible {
                visible_hwnds
            } else {
                hwnds
            });
        }

        if tm_begin.elapsed().as_millis() >= privacy_window_wait_millis(msecs, monitor_rects.len()) {
            let visible = if require_visible { "visible " } else { "hidden " };
            let detail = format!(
                "Expected {}privacy windows to cover {} monitors, covered {}, found {}",
                visible,
                monitor_rects.len(),
                covered,
                hwnds.len(),
            );
            // No window can also mean that injection failed. Never retry that case,
            // or a mixed set of windows that we cannot tear down as one broker.
            if let Some(pid) = overlay_process(&hwnds, require_visible) {
                bail!(OpenError::CoverageTimeout {
                    pid,
                    detail,
                    exited: false,
                });
            }
            bail!(detail);
        }

        std::thread::sleep(Duration::from_millis(PRIVACY_WINDOW_POLL_INTERVAL_MILLIS));
    }
}

fn overlay_process(hwnds: &[HWND], require_visible: bool) -> Option<u32> {
    let mut pid = None;
    for &hwnd in hwnds {
        unsafe {
            let mut owner = 0;
            let mut rect = std::mem::zeroed();
            let mut alpha = 0;
            let mut flags = 0;
            if GetWindowThreadProcessId(hwnd, &mut owner) == 0
                || owner == 0
                || pid.is_some_and(|id| id != owner)
                || GetWindowRect(hwnd, &mut rect) == FALSE
                || (require_visible
                    && IsWindowVisible(hwnd) != FALSE
                    && GetLayeredWindowAttributes(
                        hwnd,
                        std::ptr::null_mut(),
                        &mut alpha,
                        &mut flags,
                    ) == FALSE)
            {
                return None;
            }
            pid = Some(owner);
        }
    }
    pid
}

fn find_privacy_hwnds(pid: u32) -> ResultType<Vec<HWND>> {
    let class_name = CString::new(PRIVACY_WINDOW_CLASS)?;
    let wndname = CString::new(PRIVACY_WINDOW_NAME)?;
    let mut hwnds = Vec::new();
    unsafe {
        let mut after = NULL as _;
        loop {
            let hwnd = FindWindowExA(
                NULL as _,
                after,
                class_name.as_ptr() as _,
                wndname.as_ptr() as _,
            );
            if hwnd.is_null() {
                break;
            }
            let mut owner = 0;
            if pid == 0 || (GetWindowThreadProcessId(hwnd, &mut owner) != 0 && owner == pid) {
                hwnds.push(hwnd);
            }
            after = hwnd;
        }
    }
    Ok(hwnds)
}

fn filter_visible_hwnds(hwnds: &[HWND], owner: i32) -> Vec<HWND> {
    hwnds
        .iter()
        .copied()
        .filter(|hwnd| unsafe {
            // A newly shown overlay can still be transparent until its first paint.
            let mut alpha = 0;
            let mut flags = 0;
            let painted = GetPropA(*hwnd, PAINTED_OWNER.as_ptr() as _) as i32;
            painted != INVALID_PRIVACY_MODE_CONN_ID
                && painted == owner
                && IsWindowVisible(*hwnd) != FALSE
                && GetLayeredWindowAttributes(*hwnd, std::ptr::null_mut(), &mut alpha, &mut flags)
                    != FALSE
                && flags & LWA_ALPHA != 0
                && alpha == 255
        })
        .collect()
}

fn check_image_request(cancelled: &AtomicBool) -> Result<(), &'static str> {
    if cancelled.load(Ordering::Acquire) {
        return Err("Privacy screen image cancelled");
    }
    Ok(())
}

pub(crate) fn send_screen_image(
    conn_id: i32,
    payload: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), &'static str> {
    check_image_request(cancelled)?;
    let pid = super::image_broker_pid(conn_id).ok_or("Privacy window unavailable")?;
    send_picture(conn_id, pid, payload, false, cancelled)
}

pub(crate) fn send_local_picture(
    conn_id: i32,
    pid: u32,
    payload: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), &'static str> {
    send_picture(conn_id, pid, payload, true, cancelled)
}

fn send_picture(
    conn_id: i32,
    pid: u32,
    payload: &[u8],
    local: bool,
    cancelled: &AtomicBool,
) -> Result<(), &'static str> {
    check_image_request(cancelled)?;
    let reset = if local { payload.is_empty() } else { payload == [255] };
    let invalid = !reset && !super::screen_image::valid_image(payload);
    if invalid && !local {
        return Err("Invalid privacy screen image");
    }
    check_image_request(cancelled)?;
    let windows = wait_find_privacy_hwnds(pid, PRIVACY_WINDOW_WAIT_MILLIS, Some(conn_id))
        .map_err(|_| "Privacy window unavailable")?;
    check_image_request(cancelled)?;
    // Bind the update to the SHOW owner as well as the process. The renderer
    // can outlive a connection and an in-flight update can cross a handoff.
    let mut packet = conn_id.to_le_bytes().to_vec();
    if !reset && !invalid {
        packet.extend_from_slice(payload);
    }
    let data = COPYDATASTRUCT {
        dwData: if local { 0x52535033 } else { 0x52535032 },
        cbData: packet.len() as _,
        lpData: packet.as_ptr() as _,
    };
    for hwnd in windows {
        let mut owner = 0;
        unsafe {
            if IsWindowVisible(hwnd) == FALSE || GetWindowThreadProcessId(hwnd, &mut owner) == 0 || owner != pid {
                continue;
            }
            // Recheck ownership at commit, but never hold the emergency exit lock during IPC.
            if super::image_broker_pid(conn_id) != Some(pid) {
                continue;
            }
            let mut result = 0;
            // A new activation may reuse both the connection and the broker.
            check_image_request(cancelled)?;
            if SendMessageTimeoutW(
                hwnd,
                WM_COPYDATA,
                0,
                &data as *const _ as LPARAM,
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                1_000,
                &mut result,
            ) == 0
            {
                return Err("Privacy screen image delivery failed");
            }
            return match result {
                1 if invalid => Err("Privacy screen image read failed"),
                1 | 4 => check_screen_coverage(pid, conn_id)
                    .map_err(|_| "Privacy window unavailable"),
                2 => Err("Privacy screen image decode failed"),
                3 => Err("Privacy screen image draw failed"),
                _ => Err("Privacy screen image update failed"),
            };
        }
    }
    Err("Privacy window unavailable")
}

fn set_privacy_windows_visible(hwnds: &[HWND], owner: Option<i32>) -> ResultType<usize> {
    if hwnds.is_empty() {
        return Ok(0);
    };
    let message = if owner.is_some() {
        WM_RUSTDESK_SHOW_WINDOWS
    } else {
        WM_RUSTDESK_HIDE_WINDOWS
    };
    let mut posted = 0;
    let mut first_error = None;
    for &hwnd in hwnds {
        unsafe {
            if FALSE == PostMessageA(hwnd, message, owner.unwrap_or_default() as _, 0) {
                if first_error.is_none() {
                    first_error = Some(Error::last_os_error());
                }
            } else {
                posted += 1;
            }
        }
    }
    if let Some(error) = first_error {
        bail!(
            "Failed to post privacy window visibility message to all privacy windows, posted {}/{}, first error {}",
            posted,
            hwnds.len(),
            error,
        );
    }
    Ok(posted)
}

fn get_monitor_rects() -> ResultType<Vec<RECT>> {
    let mut rects = Vec::new();
    unsafe {
        if FALSE
            == EnumDisplayMonitors(
                NULL as _,
                NULL as _,
                Some(enum_monitor_rect_proc),
                &mut rects as *mut Vec<RECT> as LPARAM,
            )
        {
            bail!(
                "Failed EnumDisplayMonitors, error {}",
                Error::last_os_error()
            );
        }
    }
    Ok(rects)
}

unsafe extern "system" fn enum_monitor_rect_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let rects = &mut *(lparam as *mut Vec<RECT>);
    let mut monitor_info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as _,
        rcMonitor: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rcWork: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dwFlags: 0,
    };
    if FALSE == GetMonitorInfoA(hmon, &mut monitor_info) {
        return FALSE;
    }
    rects.push(monitor_info.rcMonitor);
    TRUE
}

fn count_covered_monitors(hwnds: &[HWND], monitor_rects: &[RECT]) -> usize {
    let mut unmatched = monitor_rects.to_vec();
    for &hwnd in hwnds {
        let mut window = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(hwnd, &mut window) } == FALSE {
            hbb_common::throttled_log!(Duration::from_secs(30), warn,
                "Failed GetWindowRect for privacy window, error {}", Error::last_os_error());
            continue;
        }
        if let Some(index) = unmatched.iter().position(|monitor| rect_covers(&window, monitor)) {
            unmatched.swap_remove(index);
        }
    }
    monitor_rects.len() - unmatched.len()
}

fn rect_covers(window_rect: &RECT, monitor_rect: &RECT) -> bool {
    window_rect.left <= monitor_rect.left
        && window_rect.top <= monitor_rect.top
        && window_rect.right >= monitor_rect.right
        && window_rect.bottom >= monitor_rect.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_denial_or_unknown_session_is_not_a_login_retry() {
        for code in [87, 1008, 1312] {
            let waiting = token_error(code, Some(true));
            assert!(retryable_open_error(&waiting));
            assert!(waiting_for_login(&waiting));
            assert!(!waiting_for_desktop(&waiting));
            let starting = token_error(code, Some(false));
            assert!(retryable_open_error(&starting));
            assert!(!waiting_for_login(&starting));
            assert_eq!(waiting_for_desktop(&starting), code == 87);
            assert!(!retryable_open_error(&token_error(code, None)));
        }
        for code in [0, 5, 1314] {
            assert!(!retryable_open_error(&token_error(code, Some(true))));
        }
    }

    #[test]
    fn local_exit_before_first_paint_overrides_a_concurrent_desktop_retry() {
        let stopped = entry_failure(OpenError::DesktopNotReady.into(), Stop::Local);
        assert!(entry_interrupted(&stopped));
        assert!(!retryable_open_error(&stopped));
        let failure = entry_failure(OpenError::DesktopNotReady.into(), Stop::Lost);
        assert!(!entry_interrupted(&failure));
        assert!(!retryable_open_error(&failure));
        let locked = entry_failure(OpenError::DesktopNotReady.into(), Stop::Requested);
        assert!(!entry_interrupted(&locked));
        assert!(waiting_for_desktop(&locked));
    }

    #[test]
    fn desktop_transition_or_confirmed_broker_exit_permit_retry() {
        assert!(retryable_open_error(&OpenError::NoActiveConsole.into()));
        let locked = anyhow::Error::from(OpenError::DesktopNotReady);
        assert!(retryable_open_error(&locked));
        assert!(waiting_for_desktop(&locked));
        assert!(!waiting_for_login(&locked));
        assert!(!waiting_for_desktop(&OpenError::NoActiveConsole.into()));
        assert!(!waiting_for_desktop(&token_error(5, Some(false))));
        assert!(!waiting_for_desktop(&token_error(1008, Some(true))));
        for exited in [false, true] {
            let error = OpenError::CoverageTimeout {
                pid: 123,
                detail: "coverage timeout".into(),
                exited,
            };
            assert_eq!(retryable_open_error(&error.into()), exited);
        }
        for message in [
            "coverage timeout",
            "access denied",
            "unsupported",
            "occupied",
        ] {
            assert!(!retryable_open_error(&anyhow::anyhow!(message)));
        }
    }
}
