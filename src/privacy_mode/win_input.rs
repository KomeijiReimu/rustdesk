use hbb_common::{allow_err, bail, lazy_static, log, ResultType};
use std::{
    cell::Cell,
    io::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, Receiver, TryRecvError},
        Mutex,
    },
};
use winapi::{
    ctypes::c_int,
    shared::{
        minwindef::{DWORD, FALSE, HMODULE, LPARAM, LRESULT, UINT, WPARAM},
        ntdef::NULL,
        windef::HHOOK,
    },
    um::{libloaderapi::GetModuleHandleExA, processthreadsapi::GetCurrentThreadId, winuser::*},
};

const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 2;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;

const WM_USER_EXIT_HOOK: u32 = WM_USER + 1;
static ACTIVE: AtomicBool = AtomicBool::new(false);

struct HookThread {
    id: DWORD,
    stopped: Receiver<ResultType<Stop>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Requested,
    Local,
    Lost,
}

impl Stop {
    pub(super) fn finish(self, owner: i32, key: &str) -> bool {
        match self {
            Self::Requested => return true,
            Self::Local => super::platform_exit(owner, key, super::Exit::Local),
            Self::Lost => super::platform_exit(owner, key, super::Exit::Lost),
        }
        false
    }
}

lazy_static::lazy_static! {
    static ref HOOK_THREAD: Mutex<Option<HookThread>> = Mutex::new(None);
}

thread_local! {
    static LOCAL_CTRL: Cell<u8> = const { Cell::new(0) };
    static PHYSICAL_CTRL: Cell<u8> = const { Cell::new(0) };
    static LOCAL_EXIT: Cell<bool> = const { Cell::new(false) };
}

fn do_hook() -> ResultType<(HHOOK, HHOOK)> {
    unsafe {
        let mut hm_keyboard = 0 as HMODULE;
        if 0 == GetModuleHandleExA(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            DefWindowProcA as _,
            &mut hm_keyboard as _,
        ) {
            bail!(
                "Failed to GetModuleHandleExA, error: {}",
                Error::last_os_error()
            );
        }
        let mut hm_mouse = 0 as HMODULE;
        if 0 == GetModuleHandleExA(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            DefWindowProcA as _,
            &mut hm_mouse as _,
        ) {
            bail!(
                "Failed to GetModuleHandleExA, error: {}",
                Error::last_os_error()
            );
        }

        let hook_keyboard = SetWindowsHookExA(
            WH_KEYBOARD_LL,
            Some(privacy_mode_hook_keyboard),
            hm_keyboard,
            0,
        );
        if hook_keyboard.is_null() {
            bail!(
                "SetWindowsHookExA keyboard, error {}",
                Error::last_os_error()
            );
        }

        let hook_mouse = SetWindowsHookExA(WH_MOUSE_LL, Some(privacy_mode_hook_mouse), hm_mouse, 0);
        if hook_mouse.is_null() {
            let error = Error::last_os_error();
            if FALSE == UnhookWindowsHookEx(hook_keyboard) {
                // Fatal error
                log::error!(
                    " UnhookWindowsHookEx keyboard, error {}",
                    Error::last_os_error()
                );
            }
            bail!("SetWindowsHookExA mouse, error {}", error);
        }

        Ok((hook_keyboard, hook_mouse))
    }
}

fn remove_hooks((keyboard, mouse): (HHOOK, HHOOK)) -> ResultType<()> {
    unsafe {
        let keyboard_error = (UnhookWindowsHookEx(keyboard) == FALSE).then(Error::last_os_error);
        let mouse_error = (UnhookWindowsHookEx(mouse) == FALSE).then(Error::last_os_error);
        if let Some(error) = keyboard_error.or(mouse_error) {
            bail!("Failed UnhookWindowsHookEx: {error}");
        }
    }
    Ok(())
}

pub fn hook() -> ResultType<()> {
    let mut current = HOOK_THREAD.lock().unwrap();
    if current.is_some() {
        bail!("Already hooked");
    }
    let (ready, rx) = channel();
    let (done, stopped) = channel();
    std::thread::Builder::new().spawn(move || unsafe {
        // The off path can post immediately after the startup acknowledgement.
        let mut msg: MSG = std::mem::zeroed();
        PeekMessageA(&mut msg, NULL as _, 0, 0, PM_NOREMOVE);
        let hooks = match do_hook() {
            Ok(hooks) => hooks,
            Err(error) => {
                allow_err!(ready.send(Err(error)));
                return;
            }
        };
        let id = GetCurrentThreadId();
        ACTIVE.store(true, Ordering::Release);
        if ready.send(Ok(id)).is_err() {
            ACTIVE.store(false, Ordering::Release);
            allow_err!(remove_hooks(hooks));
            return;
        }
        let stop = loop {
            let result = GetMessageA(&mut msg, NULL as _, 0, 0);
            if result <= 0 || !is_active() {
                if result < 0 {
                    log::error!(
                        "Privacy hook message pump failed: {}",
                        Error::last_os_error()
                    );
                    break Stop::Lost;
                }
                break if LOCAL_EXIT.with(Cell::get) { Stop::Local } else { Stop::Lost };
            }
            if msg.message == WM_USER_EXIT_HOOK {
                break Stop::Requested;
            }
            TranslateMessage(&msg);
            DispatchMessageA(&msg);
        };
        // Signal first: the caller can already hold PRIVACY_MODE while rolling back.
        ACTIVE.store(false, Ordering::Release);
        allow_err!(done.send(remove_hooks(hooks).map(|_| stop)));
        if stop != Stop::Requested {
            let mut privacy = super::PRIVACY_MODE.lock().unwrap();
            if HOOK_THREAD.lock().unwrap().as_ref().map(|h| h.id) == Some(id) {
                if let Some(mode) = privacy
                    .as_mut()
                    .filter(|mode| mode.pre_conn_id() != super::INVALID_PRIVACY_MODE_CONN_ID)
                {
                    let owner = mode.pre_conn_id();
                    allow_err!(mode.turn_off_privacy(owner, None));
                    if mode.pre_conn_id() == 0 {
                        super::unpublish(owner);
                    }
                } else {
                    allow_err!(unhook());
                }
            }
        }
    })?;
    *current = Some(HookThread {
        id: rx.recv()??,
        stopped,
    });
    Ok(())
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

// Low-level hooks stay on the installing thread's desktop. The capture or
// verification thread may already have switched to a different desktop.
pub(super) fn covers_input_desktop() -> Option<bool> {
    let guard = HOOK_THREAD.lock().unwrap();
    let worker = guard.as_ref().filter(|_| is_active())?;
    Some(thread_desktop_receives_input(worker.id) && is_active())
}

fn thread_desktop_receives_input(id: DWORD) -> bool {
    // UOI_IO, not UOI_NAME: no desktop switch or access to the secure desktop.
    const INPUT_DESKTOP: c_int = 6;
    let mut selected = FALSE;
    unsafe {
        let desktop = GetThreadDesktop(id);
        !desktop.is_null() && GetUserObjectInformationW(
            desktop.cast(), INPUT_DESKTOP, (&mut selected as *mut i32).cast(),
            std::mem::size_of_val(&selected) as DWORD, std::ptr::null_mut(),
        ) != FALSE && selected != FALSE
    }
}

// Only a requested, acknowledged stop permits retrying an interrupted open.
pub(super) fn unhook() -> ResultType<Stop> {
    let mut current = HOOK_THREAD.lock().unwrap();
    let Some(worker) = current.as_ref() else {
        return Ok(Stop::Lost);
    };
    let result = match worker.stopped.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Disconnected) => Err(TryRecvError::Disconnected.into()),
        Err(TryRecvError::Empty) => {
            if unsafe { PostThreadMessageA(worker.id, WM_USER_EXIT_HOOK, 0, 0) } == FALSE {
                // Fail open even if Windows rejects the exit message (e.g. a full queue).
                ACTIVE.store(false, Ordering::Release);
                bail!(
                    "Failed to post message to exit hook, error {}",
                    Error::last_os_error()
                );
            }
            worker
                .stopped
                .recv()
                .unwrap_or_else(|error| Err(error.into()))
        }
    };
    *current = None;
    result
}

// Only physical modifiers seen by this hook count towards emergency exit.
fn local_escape(ctrl: &Cell<u8>, message: UINT, key: DWORD) -> bool {
    let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
    let bit = match key as i32 {
        VK_LCONTROL | VK_CONTROL => 1,
        VK_RCONTROL => 2,
        VK_LSHIFT | VK_SHIFT => 4,
        VK_RSHIFT => 8,
        _ => return down && key == b'P' as DWORD && ctrl.get() & 3 != 0 && ctrl.get() & 12 != 0,
    };
    ctrl.set(if down {
        ctrl.get() | bit
    } else {
        ctrl.get() & !bit
    });
    false
}

#[no_mangle]
pub extern "system" fn privacy_mode_hook_keyboard(
    code: c_int,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if code < 0 || !is_active() {
        unsafe {
            return CallNextHookEx(NULL as _, code, w_param, l_param);
        }
    }

    let ks = l_param as PKBDLLHOOKSTRUCT;
    let w_param2 = w_param as UINT;

    unsafe {
        if (*ks).dwExtraInfo != enigo::ENIGO_INPUT_EXTRA_VALUE {
            // Keep the emergency escape usable for accessibility input, but
            // only attribute it to a physical chord when all three keys were physical.
            let physical = (*ks).flags & LLKHF_INJECTED == 0
                && PHYSICAL_CTRL.with(|ctrl| local_escape(ctrl, w_param2, (*ks).vkCode));
            if LOCAL_CTRL.with(|ctrl| local_escape(ctrl, w_param2, (*ks).vkCode)) {
                // Never wait on the privacy lock in a low-level hook callback.
                LOCAL_EXIT.with(|exit| exit.set(physical));
                ACTIVE.store(false, Ordering::Release);
                PostQuitMessage(0);
            }
            // Pass releases for keys that may have been held before entry.
            if matches!(w_param2, WM_KEYDOWN | WM_SYSKEYDOWN) {
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(NULL as _, code, w_param, l_param) }
}

#[no_mangle]
pub extern "system" fn privacy_mode_hook_mouse(
    code: c_int,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if code < 0 || !is_active() {
        unsafe {
            return CallNextHookEx(NULL as _, code, w_param, l_param);
        }
    }

    let ms = l_param as *const MSLLHOOKSTRUCT;
    unsafe {
        if (*ms).dwExtraInfo != enigo::ENIGO_INPUT_EXTRA_VALUE {
            return 1;
        }
    }
    unsafe { CallNextHookEx(NULL as _, code, w_param, l_param) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_hook_thread_does_not_verify_input_protection() {
        assert!(!thread_desktop_receives_input(u32::MAX));
    }

    #[test]
    fn print_is_not_emergency_exit() {
        let ctrl = Cell::new(0);
        let p = b'P' as DWORD;
        assert!(!local_escape(&ctrl, WM_KEYDOWN, p));
        for key in [VK_LCONTROL, VK_RCONTROL] {
            assert!(!local_escape(&ctrl, WM_KEYDOWN, key as DWORD));
            assert!(!local_escape(&ctrl, WM_KEYDOWN, p));
            assert!(!local_escape(&ctrl, WM_KEYDOWN, VK_RSHIFT as DWORD));
            assert!(local_escape(&ctrl, WM_KEYDOWN, p));
            assert!(!local_escape(&ctrl, WM_KEYUP, VK_RSHIFT as DWORD));
            assert!(!local_escape(&ctrl, WM_KEYUP, p));
            assert!(!local_escape(&ctrl, WM_KEYUP, key as DWORD));
            assert!(!local_escape(&ctrl, WM_KEYDOWN, p));
        }
    }
}
