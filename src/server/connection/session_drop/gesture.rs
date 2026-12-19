use super::{interactive, Connection, Data};
use crate::{
    input::{MOUSE_BUTTON_LEFT, MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK, MOUSE_TYPE_MOVE, MOUSE_TYPE_UP},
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
    cursor: Option<(i32, i32)>,
    pending: Option<Press>,
    granted: Option<(u64, u64, Instant)>,
    owner: Option<u64>,
}

struct Press {
    origin: Option<(i32, i32)>,
    admission: u64,
    started: Instant,
    token: u64,
    released: Option<Instant>,
}

impl Press {
    fn valid(&self, admission: u64) -> bool {
        self.admission == admission
            && self.started.elapsed() < Duration::from_secs(120)
            && self
                .released
                .map_or(true, |at| at.elapsed() < Duration::from_millis(900))
    }

    fn claim(&self, token: u64, admission: u64) -> bool {
        token != 0 && self.token == token && self.released.is_some() && self.valid(admission)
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
        self.lr.desktop_drop
            && self.session_drop.route.active().is_none()
            && self.can_drop()
            && self.supports_session_drop_show()
    }

    pub(in crate::server::connection) fn end_drop_gesture(&mut self) {
        if let Some(Press { token, .. }) = self.session_drop.gestures.pending.take() {
            if token != 0 {
                self.send_to_cm(Data::SessionDropGesture {
                    token,
                    phase: DropGesture::End,
                });
            }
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

    pub(in crate::server::connection) fn drop_mouse(&mut self, mouse: &MouseEvent) {
        if !self.lr.desktop_drop {
            return;
        }
        let kind = mouse.mask & MOUSE_TYPE_MASK;
        let button = mouse.mask >> 3;
        if kind == MOUSE_TYPE_MOVE {
            let pos = (mouse.x, mouse.y);
            let gestures = &mut self.session_drop.gestures;
            gestures.cursor = Some(pos);
            let Some(press) = &mut gestures.pending else {
                return;
            };
            if press.token != 0 {
                return;
            }
            let (x, y) = *press.origin.get_or_insert(pos);
            if x.abs_diff(pos.0).max(y.abs_diff(pos.1)) < 8 {
                return;
            }
            self.expire_drop_gesture();
            let Some(press) = &mut self.session_drop.gestures.pending else {
                return;
            };
            let token = hbb_common::rand::random::<u64>().max(1);
            press.token = token;
            self.send_to_cm(Data::SessionDropGesture {
                token,
                phase: DropGesture::Show,
            });
        } else if kind == MOUSE_TYPE_UP && button == MOUSE_BUTTON_LEFT {
            if let Some(press) = self.session_drop.gestures.pending.as_mut() {
                if press.token != 0 && press.released.is_none() {
                    press.released = Some(Instant::now());
                } else {
                    self.end_drop_gesture();
                }
            }
        } else {
            self.end_drop_gesture();
            if kind != MOUSE_TYPE_DOWN || button != MOUSE_BUTTON_LEFT || !self.can_drag_out() {
                return;
            }
            let Some(admission) = self.drop_admission() else {
                return;
            };
            self.session_drop.gestures.pending = Some(Press {
                origin: self.session_drop.gestures.cursor,
                admission,
                started: Instant::now(),
                token: 0,
                released: None,
            });
        }
    }

    // The CM claims only after its native file target has actually received a
    // drop. The server never receives paths and the peer never sees this token.
    pub(in crate::server::connection) fn claim_drop_gesture(&mut self, token: u64) {
        let Some(press) = &self.session_drop.gestures.pending else {
            return;
        };
        if press.token != token || token == 0 {
            return;
        }
        if !self.can_drag_out()
            || !self
                .drop_admission()
                .is_some_and(|id| press.claim(token, id))
            || !interactive()
        {
            self.end_drop_gesture();
            return;
        }
        self.session_drop.gestures.granted = Some((token, press.admission, Instant::now()));
        self.session_drop.gestures.pending = None;
        self.send_to_cm(Data::SessionDropGesture {
            token,
            phase: DropGesture::Grant,
        });
    }

    pub(super) fn bind_drop_offer(&mut self, frame: &mut FileDrag, peer: bool) -> bool {
        let begin = frame.mut_begin();
        self.session_drop.gestures.owner = None;
        if let Some(point) = begin.destination.as_ref() {
            return cfg!(target_os = "linux")
                && peer
                && self.lr.desktop_drop
                && begin.gesture == 0
                && (point.x, point.y) != (0, 0);
        }
        if begin.gesture == 0 {
            return true;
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
    fn reverse_drop_needs_release_and_unchanged_controller() {
        let mut press = Press {
            origin: None,
            admission: 42,
            started: Instant::now(),
            token: 14,
            released: None,
        };
        assert!(!press.claim(14, 42));
        press.released = Some(Instant::now());
        assert!(press.claim(14, 42));
        assert!(!press.claim(15, 42));
        assert!(!press.claim(14, 43));
        press.released = Some(Instant::now() - Duration::from_secs(2));
        assert!(!press.claim(14, 42));
    }
}
