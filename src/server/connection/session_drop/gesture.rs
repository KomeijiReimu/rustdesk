use super::{interactive, Connection, Data};
use crate::{
    input::{MOUSE_BUTTON_LEFT, MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK, MOUSE_TYPE_UP},
    ipc::DropGesture,
    server::{AuthConnType, AUTHED_CONNS},
};
use base::message_proto::{FileDrag, MouseEvent};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

// A second controller can arrive and leave before the native drop callback.
// Counting the controllers only when the callback arrives misses that race.
static ADMISSIONS: AtomicU64 = AtomicU64::new(0);

pub(in crate::server::connection) fn remote_joined() {
    ADMISSIONS.fetch_add(1, Ordering::SeqCst);
}

#[derive(Default)]
pub(super) struct Gestures {
    pending: Option<Press>,
    granted: Option<(u64, u64, Instant)>,
    owner: Option<u64>,
}

struct Press {
    pressed: bool,
    admission: u64,
    started: Instant,
    token: u64,
    released: Option<u64>,
}

// Shared with the native CM drop target on the same host. Neither wall-clock
// corrections nor a delayed method channel/IPC dispatch can change this pair.
fn monotonic_millis() -> Option<u64> {
    #[cfg(windows)]
    {
        Some(unsafe { windows::Win32::System::SystemInformation::GetTickCount64() })
    }
    #[cfg(target_os = "linux")]
    {
        use hbb_common::libc;
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return None;
        }
        Some(ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000)
    }
}

impl Gestures {
    // A pointer event can only update a request already opened by the toolbar.
    // It never has a channel to the CM and cannot mint a token.
    fn pointer(&mut self, mouse: &MouseEvent) {
        if let Some(press) = &mut self.pending {
            press.mouse(mouse.mask & MOUSE_TYPE_MASK, mouse.mask >> 3);
        }
    }

    fn cancel(&mut self) -> Option<u64> {
        self.granted = None;
        self.pending.take().map(|press| press.token)
    }
}

impl Press {
    fn valid(&self, admission: u64) -> bool {
        self.admission == admission
            && self.started.elapsed() < Duration::from_secs(120)
    }

    fn claim(&self, token: u64, admission: u64, dropped_at: u64, now: u64) -> bool {
        token != 0 && self.token == token && self.valid(admission)
            && dropped_at != 0 && dropped_at <= now
            && self.released.is_some_and(|at| (at..at.saturating_add(900)).contains(&dropped_at))
    }

    fn mouse(&mut self, kind: i32, button: i32) {
        if kind == MOUSE_TYPE_DOWN {
            self.pressed = button == MOUSE_BUTTON_LEFT;
            self.released = None;
        } else if kind == MOUSE_TYPE_UP {
            self.released = if self.pressed && button == MOUSE_BUTTON_LEFT {
                monotonic_millis()
            } else {
                None
            };
            self.pressed = false;
        }
    }
}

impl Connection<'_> {
    fn drop_admission(&self) -> Option<u64> {
        let conns = AUTHED_CONNS.lock().unwrap();
        let mut remotes = conns.iter().filter(|c| c.conn_type == AuthConnType::Remote);
        let me = remotes.next()?;
        (me.conn_id == self.inner.id
            && me.sender.same_channel(&self.tx_from_authed)
            && !me.sender.is_closed()
            && remotes.next().is_none())
        .then(|| ADMISSIONS.load(Ordering::SeqCst))
    }

    fn can_drag_out(&self) -> bool {
        self.lr.session_drop_explicit
            && self.session_drop.route.active().is_none()
            && self.can_drop()
            && self.supports_session_drop_show()
    }

    pub(in crate::server::connection) fn end_drop_gesture(&mut self) {
        if let Some(token) = self.session_drop.gestures.cancel() {
            self.send_to_cm(Data::SessionDropGesture { token, phase: DropGesture::End });
        }
    }

    pub(super) fn expire_drop_gesture(&mut self) {
        if let Some(press) = &self.session_drop.gestures.pending {
            if !self.can_drag_out()
                || !self.drop_admission().is_some_and(|id| press.valid(id))
                || !interactive()
            {
                self.end_drop_gesture();
            }
        }
    }

    pub(super) fn arm_drop_gesture(&mut self) -> bool {
        let Some(admission) = self.drop_admission() else { return false };
        if !self.can_drag_out() || !interactive() { return false; }
        self.end_drop_gesture();
        let token = hbb_common::rand::random::<u64>().max(1);
        if self.tx_to_cm.send(Data::SessionDropReady { reverse: true }).is_err()
            || self.tx_to_cm.send(Data::SessionDropGesture { token, phase: DropGesture::Show }).is_err()
        {
            return false;
        }
        self.session_drop.gestures.pending = Some(Press {
            pressed: false,
            admission,
            started: Instant::now(),
            token,
            released: None,
        });
        true
    }

    pub(in crate::server::connection) fn drop_mouse(&mut self, mouse: &MouseEvent) {
        self.session_drop.gestures.pointer(mouse);
    }

    // The CM claims only after its native file target has actually received a
    // drop. The server never receives paths and the peer never sees this token.
    // A stale callback is ignored; only a failed *current* claim ends the
    // controller's prompt, so it doesn't wait for the two-minute timeout.
    pub(in crate::server::connection) fn claim_drop_gesture(&mut self, token: u64, dropped_at: u64) -> bool {
        let Some(press) = &self.session_drop.gestures.pending else {
            return true;
        };
        if press.token != token || token == 0 {
            return true;
        }
        if !self.can_drag_out()
            || !self.drop_admission().zip(monotonic_millis())
                .is_some_and(|(id, now)| press.claim(token, id, dropped_at, now))
            || !interactive()
        {
            self.end_drop_gesture();
            return false;
        }
        self.session_drop.gestures.granted = Some((token, press.admission, Instant::now()));
        self.session_drop.gestures.pending = None;
        self.send_to_cm(Data::SessionDropGesture {
            token,
            phase: DropGesture::Grant,
        });
        true
    }

    pub(super) fn bind_drop_offer(&mut self, frame: &mut FileDrag, peer: bool) -> bool {
        let begin = frame.mut_begin();
        self.session_drop.gestures.owner = None;
        if begin.locally_selected {
            // Independent CM picker, not the remote drag target. This bit is
            // trusted only on the verified local channel and never forwarded.
            if peer || begin.gesture != 0 || begin.destination.is_some() || begin.entries.is_empty()
                || self.session_drop.gestures.pending.is_some() || self.session_drop.gestures.granted.is_some()
            {
                return false;
            }
            begin.locally_selected = false;
            return true;
        }
        if let Some(point) = begin.destination.as_ref() {
            return cfg!(target_os = "linux")
                && peer
                && (self.lr.desktop_drop || self.lr.desktop_drop_target)
                && begin.gesture == 0
                && (point.x, point.y) != (0, 0);
        }
        if begin.gesture == 0 {
            return peer || !self.lr.session_drop_explicit;
        }
        if peer || !self.can_drag_out() {
            return false;
        }
        let Some((token, id, granted)) = self.session_drop.gestures.granted.take() else {
            return false;
        };
        if begin.gesture != token
            || granted.elapsed() > Duration::from_secs(120)
            || self.drop_admission() != Some(id)
        {
            return false;
        }
        begin.gesture = 0;
        self.session_drop.gestures.owner = Some(id);
        true
    }

    pub(super) fn drop_owner_current(&self) -> bool {
        self.session_drop
            .gestures
            .owner
            .map_or(true, |id| self.drop_admission() == Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_sequences_cannot_open_or_resurrect_a_drop_area() {
        use crate::input::MOUSE_TYPE_MOVE;
        let mut gestures = Gestures::default();
        let point = |kind, x, y| MouseEvent {
            mask: kind | if kind == MOUSE_TYPE_MOVE { 0 } else { MOUSE_BUTTON_LEFT << 3 },
            x, y, ..Default::default()
        };
        // From a stationary press and jitter to text/slider drags, moving a
        // window, marquee selection, and repeated clicks crossing the old 8px limit.
        for admission in 1..=100 {
            for (dx, dy) in [(0, 0), (2, -1), (8, 0), (100, 0), (0, 50), (600, 400), (-60, -30)] {
                gestures.pointer(&point(MOUSE_TYPE_DOWN, 100, 100));
                for step in 0..=10 {
                    gestures.pointer(&point(MOUSE_TYPE_MOVE, 100 + dx * step / 10, 100 + dy * step / 10));
                    assert!(gestures.pending.is_none() && gestures.granted.is_none());
                }
                gestures.pointer(&point(MOUSE_TYPE_UP, 100 + dx, 100 + dy));
                assert!(gestures.cancel().is_none());
            }
            gestures.pending = Some(Press {
                pressed: false, admission, started: Instant::now(), token: admission, released: None,
            });
            gestures.pointer(&point(MOUSE_TYPE_DOWN, 1, 1));
            gestures.pointer(&point(MOUSE_TYPE_UP, 100, 1));
            let press = gestures.pending.as_ref().unwrap();
            let released = press.released.unwrap();
            assert!(!press.claim(admission, admission + 1, released, released));
            assert_eq!(gestures.cancel(), Some(admission));
            gestures.pointer(&point(MOUSE_TYPE_UP, 100, 1));
            assert!(gestures.cancel().is_none());
        }
    }

    #[test]
    fn reverse_drop_needs_release_and_unchanged_controller() {
        let mut press = Press {
            pressed: false,
            admission: 42,
            started: Instant::now(),
            token: 14,
            released: None,
        };
        assert!(!press.claim(14, 42, 100, 100));
        press.mouse(MOUSE_TYPE_UP, MOUSE_BUTTON_LEFT);
        assert!(!press.claim(14, 42, 100, 100));
        press.mouse(MOUSE_TYPE_DOWN, MOUSE_BUTTON_LEFT);
        assert!(!press.claim(14, 42, 100, 100));
        press.mouse(MOUSE_TYPE_UP, MOUSE_BUTTON_LEFT);
        let at = press.released.unwrap();
        assert!(press.claim(14, 42, at, at));
        // Two seconds of queueing must not invalidate an immediate drop.
        assert!(press.claim(14, 42, at + 5, at + 2000));
        assert!(!press.claim(15, 42, at, at));
        assert!(!press.claim(14, 43, at, at));
        assert!(!press.claim(14, 42, at - 1, at));
        assert!(!press.claim(14, 42, at + 900, at + 2000));
        assert!(!press.claim(14, 42, at + 50, at));
        press.mouse(MOUSE_TYPE_DOWN, MOUSE_BUTTON_LEFT);
        assert!(!press.claim(14, 42, at, at));
        press.released = Some(at);
        press.started -= Duration::from_secs(120);
        assert!(!press.claim(14, 42, at, at));
    }
}
