use super::{InvokeUiSession, Remote, Stream};
use crate::{
    client::Interface,
    flutter::sessions,
    flutter_ffi::SessionID,
    session_drop::{cancel, route::MAX_FRAME, Action, Output},
};
use base::message_proto::{file_drag::Union, Message};
use hbb_common::protobuf::Message as _;
use std::sync::Arc;

impl<T: InvokeUiSession> Remote<T> {
    pub(super) fn notify_session_drop(&self, event: Option<Vec<(&str, String)>>) {
        if let (Some(ui), Some(mut event)) = (&self.handler.recovery, event) {
            event.push(("id", self.handler.get_id()));
            ui.ui.push_event("session_drop", &event, &[]);
        }
    }

    pub(super) fn session_drop_unavailable(&self) {
        self.notify_session_drop(Some(vec![
            ("state", "unavailable".into()),
            ("offer", "0".into()),
        ]));
    }

    async fn send_session_drop(&mut self, peer: &mut Stream, output: Output) -> bool {
        if let Some(frame) = output.frame {
            let mut msg = Message::new();
            msg.set_session_drop(frame);
            if peer.send(&msg).await.is_err() {
                self.file_drag_send_failed();
                return false;
            }
        }
        self.notify_session_drop(output.event);
        true
    }

    pub(super) async fn cancel_session_drop(&mut self, peer: &mut Stream) -> bool {
        let output = self.session_drop.interrupt("permission_revoked");
        self.send_session_drop(peer, output).await
    }

    pub(super) async fn session_drop_action(
        &mut self,
        peer: &mut Stream,
        ui: Option<SessionID>,
        action: Action,
    ) -> bool {
        if !self.is_connected || !self.peer_info.session_drop || !peer.is_secured() || !self.handler.is_default() {
            return true;
        }
        if let Some(id) = ui {
            if !sessions::get_session_by_session_id(&id)
                .is_some_and(|session| Arc::ptr_eq(&session.lc, &self.handler.lc))
            {
                return true;
            }
        }
        let allowed = self.handler.recovery.as_ref().is_some_and(|r| r.ready())
            && *self.handler.server_keyboard_enabled.read().unwrap()
            && *self.handler.server_file_transfer_enabled.read().unwrap()
            && !self.handler.lc.read().unwrap().view_only.v;
        if matches!(action, Action::Dismiss) {
            if ui.is_some() && self.peer_info.session_drop_explicit {
                let mut message = Message::new();
                message.set_session_drop_show(false);
                if peer.send(&message).await.is_err() {
                    self.file_drag_send_failed();
                    return false;
                }
            }
            return true;
        }
        if matches!(action, Action::Show) {
            if ui.is_none() || !allowed || !self.peer_info.session_drop_show {
                self.session_drop_unavailable();
                return true;
            }
            let mut message = Message::new();
            message.set_session_drop_show(true);
            if peer.send(&message).await.is_err() {
                self.file_drag_send_failed();
                return false;
            }
            return true;
        }
        if matches!(action, Action::Place(..)) && (ui.is_none() || !self.peer_info.desktop_drop_target || self.peer_info.platform != "Linux") {
            self.notify_session_drop(Some(vec![
                ("state", crate::session_drop::TARGET_UNAVAILABLE.into()),
                ("offer", "0".into()),
            ]));
            return true;
        }
        if let Action::Incoming(frame) = &action {
            if !allowed || frame.compute_size() > MAX_FRAME as u64
                || matches!(frame.union.as_ref(), Some(Union::Begin(b)) if b.gesture != 0 || b.locally_selected || b.destination.is_some())
            {
                if matches!(frame.union, Some(Union::Begin(_))) {
                    let output = Output { frame: Some(cancel(frame.offer_id)), event: None };
                    return self.send_session_drop(peer, output).await;
                }
                return self.cancel_session_drop(peer).await;
            }
        } else if !allowed {
            return self.cancel_session_drop(peer).await;
        }
        match self.session_drop.process(action).await {
            Ok(output) => self.send_session_drop(peer, output).await,
            Err(err) => {
                self.handler.on_establish_connection_error(err.to_string());
                false
            }
        }
    }
}
