mod guest;
mod image;
mod input;
mod screen;

use super::{PrivacyMode, PrivacyModeState, PRIVACY_MODE, PRIVACY_MODE_IMPL_LINUX};
use crate::{ipc::Data, server::AUTHED_CONNS};
pub(crate) use guest::configured as guest_desktop;
use hbb_common::{
    anyhow::{anyhow, ensure},
    log, tokio, ResultType,
};
use scrap::{Frame, PixelBuffer, Pixfmt, TraitCapturer};
use std::{
    io,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

pub(super) struct PrivacyModeImpl;

// Only the current lease holds a strong reference between frames. A capturer
// for a previous activation cannot keep its grabs alive or read a successor.
static ACTIVE: Mutex<Option<Lease>> = Mutex::new(None);
// Each monitor holds one permit during its XSHM read. Installation and teardown
// own all permits, including when setup is cancelled before ACTIVE is published.
const ROOT_READERS: u32 = 65_536;
type Root = tokio::sync::SemaphorePermit<'static>;
static ROOT_CAPTURE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(ROOT_READERS as usize);

pub(crate) fn try_root_capture() -> Option<tokio::sync::SemaphorePermit<'static>> {
    ROOT_CAPTURE.try_acquire().ok()
}

#[cfg(test)]
#[test]
fn cancelled_setup_cannot_request_capture_exclusion() {
    let mut requested = false;
    let result = Display::open(&|| Err(anyhow!("cancelled")), || {
        requested = true;
        Err(anyhow!("unexpected grant request"))
    });
    assert!(result.is_err() && !requested);
}

pub(crate) fn allows_input(id: i32) -> bool {
    if ROOT_CAPTURE.available_permits() != 0 {
        return true;
    }
    ACTIVE
        .lock()
        .unwrap()
        .as_ref()
        .map_or(true, |lease| lease.owner == id)
}

struct Lease {
    owner: i32,
    display: Arc<Display>,
}

struct Display {
    input: Mutex<input::Input>,
    screen: Mutex<screen::Screen>,
    guest: Option<guest::Guest>,
    size: (usize, usize),
    last_check: Mutex<Instant>,
    picture_changed: AtomicBool,
    picture_failed: AtomicBool,
}

pub(super) fn supported() -> bool {
    if guest_desktop() {
        return guest::supported();
    }
    scrap::is_x11()
        && crate::platform::is_x11()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var("XDG_SESSION_TYPE").map_or(true, |s| s == "x11")
        && std::env::var("DISPLAY").is_ok_and(|s| {
            s.split_once(':')
                .is_some_and(|(host, _)| matches!(host, "" | "unix" | "unix/"))
        })
}

fn local_picture() -> Option<(u8, Vec<u8>)> {
    match image::local() {
        Ok(image) => image,
        Err(error) => {
            log::trace!("Cannot read the local privacy picture: {error}");
            None
        }
    }
}

pub(crate) fn preview() -> Vec<u8> {
    let Some((fit, mut bytes)) = local_picture() else {
        return Vec::new();
    };
    bytes.insert(0, fit);
    bytes
}

impl Display {
    fn open(
        check: &dyn Fn() -> ResultType<()>,
        acquire: impl FnOnce() -> ResultType<Root>,
    ) -> ResultType<Self> {
        check()?;
        ensure!(supported(), "Unsupported privacy desktop");
        let guest = guest_desktop().then(guest::Guest::open).transpose()?;
        check()?;
        let (mut screen, parent) = match &guest {
            Some(guest) => {
                let (screen, pid) = screen::Screen::shield(guest, check, acquire)?;
                (screen, Some((guest.parent.as_str(), pid)))
            }
            None => (screen::Screen::open(check, acquire)?, None),
        };
        let size = screen.size();
        check()?;
        let mut input = input::Input::open_on(parent, check)?;
        if let Some(guest) = &guest {
            screen.check_guest(guest)?;
            guest.check_portal()?;
        }
        check()?;
        screen.check()?;
        ensure!(!input.check()?, "Privacy mode cancelled locally");
        Ok(Self {
            screen: Mutex::new(screen),
            input: Mutex::new(input),
            guest,
            size,
            last_check: Mutex::new(Instant::now()),
            picture_changed: AtomicBool::new(false),
            picture_failed: AtomicBool::new(false),
        })
    }

    fn check(&self, last_portal_check: &mut Instant) -> ResultType<bool> {
        if self.input.lock().unwrap().check()? {
            return Ok(true);
        }
        let mut screen = self.screen.lock().unwrap();
        screen.check()?;
        if let Some(guest) = &self.guest {
            screen.check_guest(guest)?;
            drop(screen);
            if last_portal_check.elapsed() >= Duration::from_millis(500) {
                guest.check_portal()?;
                *last_portal_check = Instant::now();
            }
        }
        *self.last_check.lock().unwrap() = Instant::now();
        Ok(false)
    }
}

// Only the watchdog consumes X events (including the local exit shortcut).
// Treat its joint input/overlay check as evidence only while it is fresh.
pub(super) fn verified(owner: i32) -> bool {
    ACTIVE.lock().unwrap().as_ref().is_some_and(|lease| {
        lease.owner == owner && lease.display.last_check.lock().unwrap().elapsed() < Duration::from_secs(2)
    })
}

pub(crate) fn local_picture_failed(owner: i32) -> bool {
    ACTIVE.lock().unwrap().as_ref().is_some_and(|lease| {
        lease.owner == owner && lease.display.picture_failed.load(Ordering::Acquire)
    })
}

// A home directory can be on a slow network mount. Install and check the
// opaque cover first, and don't keep the old X connections alive while reading.
fn load_local_picture(weak: Weak<Display>, size: (usize, usize)) {
    let bgra = image::local().and_then(|picture| {
        picture.map(|(fit, jpeg)| image::render(fit, &jpeg, size)).transpose()
    });
    let Some(display) = weak.upgrade() else { return };
    let mut screen = display.screen.lock().unwrap();
    if display.picture_changed.load(Ordering::Acquire) { return; }
    let result = bgra.and_then(|pixels| match pixels {
        Some(pixels) => screen.cover(&pixels, size.0, size.1),
        None => Ok(()),
    });
    if let Err(err) = result {
        display.picture_failed.store(true, Ordering::Release);
        log::trace!("Cannot apply the local privacy picture: {err}");
    }
}

fn check_guest_controller(owner: i32) -> ResultType<()> {
    ensure!(
        guest::supported()
            && AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == crate::server::AuthConnType::Remote)
                .map(|c| c.conn_id)
                .eq([owner]),
        "A dedicated guest needs one controller"
    );
    Ok(())
}

// Setup can wait on the desktop. Only the still-live async caller may publish
// the result; a timeout or cancellation drops both independent X connections.
pub(super) async fn activate(owner: i32, cancelled: Arc<AtomicBool>) -> ResultType<bool> {
    ensure!(owner > 0, "Missing privacy owner");
    if super::check_on_conn_id(owner).transpose()?.unwrap_or(false) {
        return Ok(true);
    }
    if guest_desktop() {
        check_guest_controller(owner)?;
    }
    ensure!(!cancelled.load(Ordering::Acquire), "Privacy mode cancelled");
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (ready, prepared) = tokio::sync::oneshot::channel();
    let (grant, permit) = tokio::sync::oneshot::channel::<Root>();
    let token = cancelled.clone();
    let deadline = Instant::now() + Duration::from_secs(6);
    thread::Builder::new()
        .name("privacy-display".into())
        .spawn(move || {
            let result = Display::open(&|| {
                ensure!(!tx.is_closed() && !token.load(Ordering::Acquire), "Privacy mode cancelled");
                ensure!(Instant::now() < deadline, "Privacy display setup timed out");
                Ok(())
            }, || {
                ready.send(()).map_err(|_| anyhow!("Privacy mode cancelled"))?;
                Ok(permit.blocking_recv()?)
            });
            // If the request ended, dropping the unsent result also releases the display.
            drop(tx.send(result));
        })?;
    // Leave public capture running during portal, X11 and pixmap setup. A
    // timed-out worker cannot touch the desktop without the grant below.
    if tokio::time::timeout(Duration::from_secs(6), prepared).await?.is_ok() {
        ensure!(!cancelled.load(Ordering::Acquire), "Privacy mode cancelled");
        let root = tokio::time::timeout(
            Duration::from_millis(500), ROOT_CAPTURE.acquire_many(ROOT_READERS),
        ).await.map_err(|_| anyhow!(super::OCCUPIED))??;
        ensure!(!cancelled.load(Ordering::Acquire), "Privacy mode cancelled");
        grant.send(root).map_err(|_| anyhow!("Privacy display worker stopped"))?;
    }
    // Once granted, acknowledge cancellation only after grabs have unwound.
    let display = Arc::new(rx.await??);
    let mut mode = PRIVACY_MODE.lock().unwrap();
    let mode = mode.as_mut().ok_or_else(|| anyhow!("No privacy backend"))?;
    if mode.check_on_conn_id(owner)? {
        return Ok(true);
    }
    if display.guest.is_some() {
        // No portal stream may be inherited from a second controller. Admission
        // uses the same privacy lock, including for subscriptions in progress.
        check_guest_controller(owner)?;
    }
    let weak = Arc::downgrade(&display);
    let picture = weak.clone();
    let size = display.size;
    {
        let mut active = ACTIVE.lock().unwrap();
        ensure!(!cancelled.load(Ordering::Acquire), "Privacy mode cancelled");
        ensure!(Instant::now() < deadline, "Privacy display setup timed out");
        *active = Some(Lease { owner, display });
    }
    if let Err(error) = thread::Builder::new()
        .name("privacy-watch".into())
        .spawn(move || watch(weak))
    {
        mode.clear();
        return Err(error.into());
    }
    tokio::task::spawn_blocking(move || load_local_picture(picture, size));
    Ok(true)
}

fn watch(weak: Weak<Display>) {
    let mut last_portal_check = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(40));
        let Some(display) = weak.upgrade() else {
            return;
        };
        let state = match display.check(&mut last_portal_check) {
            Ok(false) => continue,
            Ok(true) => PrivacyModeState::OffByPeer,
            Err(error) => {
                log::trace!("Privacy protection ended: {error}");
                PrivacyModeState::OffUnknown
            }
        };
        // Serialize with handoff. A previous watchdog must not stop a new lease,
        // even if the same controller has already turned privacy back on.
        let _mode = PRIVACY_MODE.lock().unwrap();
        let mut active = ACTIVE.lock().unwrap();
        let Some(lease) = active
            .as_ref()
            .filter(|l| Arc::ptr_eq(&l.display, &display))
        else {
            return;
        };
        let owner = lease.owner;
        active.take();
        drop(active);
        super::unpublish(owner);
        drop(display);
        if let Some(conn) = AUTHED_CONNS
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.conn_id == owner)
        {
            if conn
                .sender
                .send(Data::PrivacyModeState((
                    owner,
                    state,
                    PRIVACY_MODE_IMPL_LINUX.into(),
                )))
                .is_err()
            {
                log::trace!("Privacy owner disconnected");
            }
        }
        return;
    }
}

impl PrivacyMode for PrivacyModeImpl {
    fn is_async_privacy_mode(&self) -> bool {
        true
    }
    fn init(&self) -> ResultType<()> {
        Ok(())
    }
    fn clear(&mut self) {
        ACTIVE.lock().unwrap().take();
    }

    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool> {
        self.check_on_conn_id(conn_id)
    }

    fn turn_off_privacy(&mut self, conn_id: i32, _: Option<PrivacyModeState>) -> ResultType<bool> {
        self.check_off_conn_id(conn_id)?;
        self.clear();
        Ok(true)
    }

    fn pre_conn_id(&self) -> i32 {
        ACTIVE
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |lease| lease.owner)
    }

    fn transfer_owner(&mut self, conn_id: i32) {
        if let Some(lease) = ACTIVE.lock().unwrap().as_mut() {
            lease.owner = conn_id;
        }
    }

    fn get_impl_key(&self) -> &str {
        PRIVACY_MODE_IMPL_LINUX
    }
}

fn session(owner: i32) -> ResultType<(Weak<Display>, (usize, usize))> {
    let active = ACTIVE.lock().unwrap();
    let lease = active
        .as_ref()
        .filter(|l| l.owner == owner)
        .ok_or_else(|| anyhow!("Privacy mode ended"))?;
    Ok((Arc::downgrade(&lease.display), lease.display.size))
}

pub(crate) fn send_screen_image(owner: i32, payload: &[u8], cancelled: &std::sync::atomic::AtomicBool) -> Result<(), &'static str> {
    let (weak, (w, h)) = session(owner).map_err(|_| "Privacy mode ended")?;
    let render = |fit: u8, jpeg: &[u8]| {
        image::render(fit, jpeg, (w, h)).map_err(|_| "Invalid privacy screen JPEG")
    };
    let bgra = match payload {
        [255] => match local_picture() {
            Some((fit, jpeg)) => render(fit, &jpeg)?,
            None => Vec::new(),
        },
        [fit, jpeg @ ..] => render(*fit, jpeg)?,
        [] => return Err("Invalid privacy screen image"),
    };
    let active = ACTIVE.lock().unwrap();
    let lease = active
        .as_ref()
        .filter(|l| l.owner == owner && weak.ptr_eq(&Arc::downgrade(&l.display)))
        .ok_or("Privacy mode ended")?;
    let mut screen = lease.display.screen.lock().unwrap();
    if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("Privacy mode ended"); }
    screen
        .cover(&bgra, w, h)
        .map_err(|_| "Privacy screen image delivery failed")?;
    lease.display.picture_changed.store(true, Ordering::Release);
    lease.display.picture_failed.store(false, Ordering::Release);
    Ok(())
}

struct Capture {
    owner: i32,
    display: Weak<Display>,
    origin: (i32, i32),
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

pub(crate) fn capturer(owner: i32, display: &scrap::Display) -> ResultType<Box<dyn TraitCapturer>> {
    let (guard, (w, h)) = session(owner)?;
    ensure!(
        guard.upgrade().is_some_and(|d| d.guest.is_none()),
        "Guest capture requires PipeWire"
    );
    let (x, y) = display.origin();
    let (width, height) = (display.width(), display.height());
    ensure!(
        x >= 0
            && y >= 0
            && width > 0
            && height > 0
            && x as usize + width <= w
            && y as usize + height <= h,
        "Invalid private display"
    );
    Ok(Box::new(Capture {
        owner,
        display: guard,
        origin: (x, y),
        width,
        height,
        pixels: Vec::new(),
    }))
}

impl TraitCapturer for Capture {
    fn frame(&mut self, _: Duration) -> io::Result<Frame<'_>> {
        if !session(self.owner).is_ok_and(|(guard, _)| guard.ptr_eq(&self.display)) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let display = self.display.upgrade().ok_or(io::ErrorKind::NotConnected)?;
        let pixels = display
            .screen
            .lock()
            .unwrap()
            .frame(self.origin, self.width, self.height)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if self.pixels == pixels {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.pixels = pixels;
        Ok(Frame::PixelBuffer(PixelBuffer::new(
            &self.pixels,
            Pixfmt::BGRA,
            self.width,
            self.height,
        )))
    }
}
