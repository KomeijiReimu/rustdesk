use super::{ipc::Data, Connection};
use crate::session_drop::{cancel, route::Route};
use base::{config::keys::OPTION_ONE_WAY_FILE_TRANSFER, message_proto::{FileDrag, Message}};
use std::time::{Duration, Instant};

mod gesture;
pub(super) use gesture::remote_joined;

#[derive(Default)]
pub(super) struct State {
    route: Route,
    last_progress: Option<Instant>,
    last_show: Option<Instant>,
    gestures: gesture::Gestures,
}

fn one_way() -> bool {
    crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
}

fn interactive() -> bool {
    #[cfg(windows)]
    { crate::platform::windows_file_drag::interactive() }
    #[cfg(target_os = "linux")]
    { !crate::platform::is_prelogin() && !crate::platform::is_locked() }
}

impl Connection<'_> {
    pub(super) fn supports_session_drop(&self) -> bool {
        self.lr.session_drop_supported && self.stream.is_secured() && self.is_authed_remote_conn()
            && matches!(self.lr.my_platform.as_str(), "Windows" | "Linux")
    }

    pub(super) fn supports_session_drop_show(&self) -> bool {
        self.supports_session_drop() && !one_way() && !hbb_common::password_security::hide_cm()
    }

    pub(super) async fn session_drop_unavailable(&mut self) -> bool {
        let mut message = Message::new();
        message.set_session_drop_show(false);
        if let Err(err) = self.stream.send(&message).await {
            self.on_close(&err.to_string(), true).await;
            return false;
        }
        true
    }

    pub(super) async fn show_session_drop(&mut self) -> bool {
        if self
            .session_drop
            .last_show
            .is_some_and(|time| time.elapsed() < Duration::from_secs(3))
            || (self.lr.desktop_drop && !self.lr.session_drop_explicit)
            || !self.authorized
            || !self.can_drop()
            || !self.supports_session_drop_show()
            || self.session_drop.route.active().is_some()
        {
            return self.session_drop_unavailable().await;
        }
        self.session_drop.last_show = Some(Instant::now());
        if self.lr.session_drop_explicit {
            return self.arm_drop_gesture() || self.session_drop_unavailable().await;
        }
        if !interactive()
            || self
                .tx_to_cm
                .send(Data::SessionDropReady { reverse: true })
                .is_err()
            || self.tx_to_cm.send(Data::SessionDropShow).is_err()
        {
            return self.session_drop_unavailable().await;
        }
        true
    }

    pub(super) fn enable_cm_drop(&mut self) {
        if self.file && self.keyboard && self.supports_session_drop() {
            self.send_to_cm(Data::SessionDropReady { reverse: !one_way() });
        }
    }

    fn can_drop(&self) -> bool {
        self.services_subed && self.file && self.peer_keyboard_enabled()
            && !self.closed && !self.tx_to_cm.is_closed() && self.supports_session_drop()
    }

    pub(super) fn drop_expired(&mut self) -> bool {
        self.expire_drop_gesture();
        self.session_drop.route.active().is_some() && (!self.can_drop()
            || !self.drop_owner_current()
            || self.session_drop.route.reverse() && one_way()
            || self.session_drop.last_progress.is_some_and(|time| time.elapsed() >= Duration::from_secs(120))
            || !interactive())
    }

    async fn drop_to_peer(&mut self, frame: FileDrag) -> bool {
        let mut message = Message::new();
        message.set_session_drop(frame);
        if let Err(err) = self.stream.send(&message).await {
            self.on_close(&err.to_string(), true).await;
            return false;
        }
        true
    }

    pub(super) async fn cancel_session_drop(&mut self) -> bool {
        self.end_drop_gesture();
        self.session_drop.gestures = Default::default();
        let Some(id) = self.session_drop.route.finish() else { return true };
        self.send_to_cm(Data::SessionDropFrame { frame: cancel(id) });
        self.drop_to_peer(cancel(id)).await
    }

    pub(super) async fn route_session_drop(&mut self, mut frame: FileDrag, peer: bool) -> bool {
        let id = frame.offer_id;
        if id == 0 || !self.supports_session_drop() { return true; }
        let valid = self.can_drop() && if frame.has_begin() {
            self.session_drop.route.active().is_none() && interactive() && self.bind_drop_offer(&mut frame, peer)
        } else {
            self.drop_owner_current()
        };
        if valid {
            if !peer && self.lr.session_drop_explicit && frame.has_begin() && frame.begin().entries.is_empty() {
                // bind_drop_offer consumed the single-use CM grant. Never forward a
                // placeholder manifest, the selected path, or an OS error string.
                let mut message = Message::new();
                message.set_session_drop_source_error(id);
                if let Err(err) = self.stream.send(&message).await {
                    self.on_close(&err.to_string(), true).await;
                    return false;
                }
                return true;
            }
            match self.session_drop.route.accept(&frame, peer, one_way()) {
                Ok(true) => {
                    self.session_drop.last_progress = Some(Instant::now());
                    if !peer { return self.drop_to_peer(frame).await; }
                    if self.tx_to_cm.send(Data::SessionDropFrame { frame }).is_err() {
                        self.session_drop.route.finish();
                        return self.drop_to_peer(cancel(id)).await;
                    }
                    return true;
                }
                Ok(false) => return true,
                Err(reason) => hbb_common::log::trace!("Rejected session file frame: {reason}"),
            }
        }
        if self.session_drop.route.active() == Some(id) {
            return self.cancel_session_drop().await;
        }
        if !frame.has_begin() { return true; }
        if peer { return self.drop_to_peer(cancel(id)).await; }
        self.send_to_cm(Data::SessionDropFrame { frame: cancel(id) });
        true
    }
}
