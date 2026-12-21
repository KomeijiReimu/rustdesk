use super::{Client, Data, InvokeUiCM, IpcTaskRunner, CLIENTS};
use crate::{flutter, ipc::{self, DropGesture}, session_drop::{cancel, Action, Output}};
use base::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
use hbb_common::{log, ResultType};
use std::{collections::HashMap, sync::mpsc, time::{Duration, Instant}};

pub(super) struct Bar {
    token: u64,
    started: Instant,
    selection: Option<(u64, Vec<String>)>,
}

// The general CM timestamps are process-wide caches. A missing or late reply
// must not count as proof that a file selection had no recent remote input.
#[derive(Default)]
pub(super) struct InputQuery(Option<(u64, mpsc::SyncSender<i64>)>);

impl InputQuery {
    pub(super) fn begin(&mut self, reply: mpsc::SyncSender<i64>) -> Data {
        let request = hbb_common::rand::random();
        self.0 = Some((request, reply));
        Data::SessionDropInput { request, time: -1 }
    }

    pub(super) fn complete(&mut self, request: u64, time: i64) {
        if self.0.as_ref().is_some_and(|(id, _)| *id == request) {
            if let Some((_, reply)) = self.0.take() {
                if reply.try_send(time).is_err() {
                    log::trace!("Session file input check expired");
                }
            }
        }
    }
}

// Called on a bridge worker, not the CM's IPC runtime.
pub(crate) fn drop_input_time(conn_id: i32) -> Option<i64> {
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let clients = CLIENTS.read().unwrap();
        let client = clients.get(&conn_id).filter(|c| {
            c.session_drop && c.authorized && !c.disconnected && c.file && c.keyboard
        })?;
        client.tx.send(Data::SessionDropQuery(tx)).ok()?;
    }
    rx.recv_timeout(Duration::from_secs(2)).ok()
}

// The close bridge runs on a worker. Queue behind the close reason and any
// in-flight file write; the window must not exit while the receiver owns it.
pub(super) fn drain_before_exit(tx: &super::UnboundedSender<Data>) {
    let (done, cleaned) = mpsc::sync_channel(1);
    if tx.send(Data::SessionDropDrain(done)).is_err() {
        return; // The IPC task cleans up before dropping its receiver.
    }
    if let Err(mpsc::RecvTimeoutError::Timeout) = cleaned.recv_timeout(Duration::from_secs(5)) {
        log::warn!("Timed out waiting for CM file cleanup; an incomplete drop may remain");
    }
}

pub(crate) fn session_drop(conn_id: i32, action: &str, offer: &str, paths: Vec<String>) {
    let data = if action == "unavailable" && paths.is_empty() {
        if offer.is_empty() {
            Data::SessionDropUnavailable
        } else if let Ok(token) = offer.parse::<u64>() {
            if token == 0 || !offer.bytes().all(|b| b.is_ascii_digit()) { return; }
            Data::SessionDropLocal(Action::Unavailable(token))
        } else {
            return;
        }
    } else {
        match Action::from_ui(action, offer, paths) {
            Some(action @ (Action::Send(_) | Action::Drag(..) | Action::Accept(..) | Action::Cancel(_))) => {
                Data::SessionDropLocal(action)
            }
            _ => return,
        }
    };
    if let Some(client) = CLIENTS.read().unwrap().get(&conn_id).filter(|c| c.session_drop && c.authorized && !c.disconnected) {
        if client.tx.send(data).is_err() {
            log::trace!("Session file transfer ended before local selection");
        }
    }
}

fn notify(id: i32, output: Output) {
    if let Some(fields) = output.event {
        let mut event: HashMap<_, _> = fields.into_iter().collect();
        event.insert("name", "session_drop".into());
        event.insert("id", id.to_string());
        flutter::push_global_event(flutter::APP_TYPE_CM, serde_json::json!(event).to_string());
    }
}

impl<T: InvokeUiCM> IpcTaskRunner<T> {
    fn our_client(&self, client: &Client) -> bool {
        client.authorized && !client.disconnected && client.tx.same_channel(&self.tx)
            && !client.is_file_transfer && !client.is_terminal && !client.is_view_camera && client.port_forward.is_empty()
    }

    pub(super) fn enable_session_drop(&self, reverse: bool) {
        if self.conn_id <= 0 || !ipc::verified_drop_server(&self.stream) { return; }
        let client = {
            let mut clients = CLIENTS.write().unwrap();
            let Some(client) = clients.get_mut(&self.conn_id).filter(|c| self.our_client(c)) else { return };
            client.session_drop = true;
            client.session_drop_send = reverse && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) != "Y";
            client.clone()
        };
        self.cm.ui_handler.add_connection(&client);
    }

    pub(super) fn show_session_drop(&self) -> bool {
        if self.conn_id <= 0
            || !ipc::verified_drop_server(&self.stream)
            || crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
        {
            return false;
        }
        let allowed = CLIENTS.read().unwrap().get(&self.conn_id).is_some_and(|c| {
            self.our_client(c) && c.session_drop && c.session_drop_send && c.file && c.keyboard
        });
        if !allowed {
            return false;
        }
        let event = serde_json::json!({
            "name": "session_drop",
            "state": "show",
            "offer": "0",
            "id": self.conn_id.to_string(),
        });
        flutter::push_global_event(flutter::APP_TYPE_CM, event.to_string()) == Some(true)
    }

    pub(super) fn close_session_drop(&mut self) {
        self.hide_drop_bar();
        notify(self.conn_id, self.drop_transfer.interrupt("interrupted"));
    }

    fn can_drag_out(&self) -> bool {
        if self.conn_id <= 0 || !ipc::verified_drop_server(&self.stream)
            || crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
        {
            return false;
        }
        let clients = CLIENTS.read().unwrap();
        clients.get(&self.conn_id).is_some_and(|c| self.our_client(c)
            && c.session_drop && c.session_drop_send && c.file && c.keyboard)
            && !clients.iter().any(|(&id, c)| id != self.conn_id && c.authorized && !c.disconnected
                && !c.is_file_transfer && !c.is_terminal && !c.is_view_camera && c.port_forward.is_empty())
    }

    fn bar_event(&self, token: u64, state: &str) -> bool {
        let event = serde_json::json!({
            "name": "session_drop", "state": state, "offer": token.to_string(), "id": self.conn_id.to_string(),
        });
        flutter::push_global_event(flutter::APP_TYPE_CM, event.to_string()) == Some(true)
    }

    fn hide_drop_bar(&mut self) -> Option<Bar> {
        let bar = self.drop_bar.take()?;
        if !self.bar_event(bar.token, "drag_end") {
            log::trace!("CM closed before file drag ended");
        }
        Some(bar)
    }

    pub(super) async fn drop_gesture(&mut self, token: u64, phase: DropGesture) -> ResultType<()> {
        if token == 0 { return Ok(()); }
        if phase == DropGesture::Show {
            if self.can_drag_out() {
                self.hide_drop_bar();
                if self.bar_event(token, "drag") {
                    self.drop_bar = Some(Bar { token, started: Instant::now(), selection: None });
                    return Ok(());
                }
            }
            self.stream.send(&Data::SessionDropUnavailable).await?;
        } else if self.drop_bar.as_ref().is_some_and(|b| b.token == token) {
            let Some(bar) = self.hide_drop_bar() else { return Ok(()) };
            if phase == DropGesture::Grant {
                if bar.started.elapsed() >= Duration::from_secs(120) || !self.can_drag_out() {
                    self.stream.send(&Data::SessionDropUnavailable).await?;
                    return Ok(());
                }
                if let Some((id, paths)) = bar.selection {
                    hbb_common::throttled_log!(Duration::from_secs(2), info,
                        "Session drop operation={id} direction=send stage=grant elapsed_ms={}", bar.started.elapsed().as_millis());
                    let mut output = self.drop_transfer.process(Action::Granted(token, id, paths)).await?;
                    if !self.can_drag_out() {
                        self.close_session_drop();
                        self.stream.send(&Data::SessionDropUnavailable).await?;
                        return Ok(());
                    }
                    if let Some(frame) = output.frame.take().filter(|f| f.has_begin() && f.begin().gesture == token) {
                        self.stream.send_session_drop(frame).await?;
                    } else {
                        self.stream.send(&Data::SessionDropUnavailable).await?;
                    }
                    notify(self.conn_id, output);
                }
            }
        }
        Ok(())
    }

    pub(super) fn drop_permission(&mut self, name: &str, enabled: bool) {
        if !matches!(name, "keyboard" | "file") { return; }
        {
            let mut clients = CLIENTS.write().unwrap();
            let Some(client) = clients.get_mut(&self.conn_id).filter(|c| c.tx.same_channel(&self.tx)) else { return };
            if name == "keyboard" { client.keyboard = enabled; } else { client.file = enabled; }
        }
        if !enabled {
            self.hide_drop_bar();
            notify(self.conn_id, self.drop_transfer.interrupt("permission_revoked"));
        }
    }

    pub(super) async fn drop_action(&mut self, action: Action) -> ResultType<()> {
        if let Action::Unavailable(token) = action {
            let current = CLIENTS.read().unwrap().get(&self.conn_id)
                .is_some_and(|client| self.our_client(client) && client.session_drop);
            if current && self.drop_bar.as_ref().is_some_and(|bar| bar.token == token) {
                self.hide_drop_bar();
                self.stream.send(&Data::SessionDropUnavailable).await?;
            }
            return Ok(());
        }
        if let Action::Drag(token, dropped_at, paths) = action {
            if self.can_drag_out() {
                if let Some(bar) = &mut self.drop_bar {
                    if bar.token == token && bar.selection.is_none() && bar.started.elapsed() < Duration::from_secs(120) {
                        // Retain only the native selection until this connection confirms release.
                        let id = hbb_common::rand::random::<u64>().max(1);
                        hbb_common::throttled_log!(Duration::from_secs(2), info,
                            "Session drop operation={id} direction=send stage=drop elapsed_ms={}", bar.started.elapsed().as_millis());
                        bar.selection = Some((id, paths));
                        self.stream.send(&Data::SessionDropGesture {
                            token, phase: DropGesture::Claim { dropped_at },
                        }).await?;
                    }
                }
            }
            return Ok(());
        }
        let local_selection = matches!(action, Action::Send(_));
        if local_selection && self.drop_bar.is_some() {
            notify(self.conn_id, Output::busy());
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        let placement = match &action {
            Action::Incoming(frame) if frame.has_begin() => frame.begin().destination.as_ref()
                .map(|p| (frame.offer_id, p.x, p.y)),
            _ => None,
        };
        let allowed = CLIENTS.read().unwrap().get(&self.conn_id).is_some_and(|client| {
            self.our_client(client) && client.session_drop && client.file && client.keyboard
                && (!local_selection || client.session_drop_send)
        });
        let mut output = if allowed {
            let mut output = self.drop_transfer.process(action).await?;
            if local_selection {
                if let Some(frame) = output.frame.as_mut().filter(|f| f.has_begin() && !f.begin().entries.is_empty()) {
                    frame.mut_begin().locally_selected = true;
                }
            }
            output
        } else {
            let mut output = self.drop_transfer.interrupt("permission_revoked");
            if let Action::Incoming(frame) = action {
                if frame.has_begin() { output.frame = Some(cancel(frame.offer_id)); }
            }
            output
        };
        #[cfg(target_os = "linux")]
        if let Some((offer, x, y)) = placement {
            // Only a newly accepted, validated offer may query the local target.
            // Keep the destination in the CM; neither peer supplies a path.
            if output.event.is_some() && output.frame.is_none() {
                let folder = crate::session_drop::destination(x, y).await;
                let current = CLIENTS.read().unwrap().get(&self.conn_id).is_some_and(|client| {
                    self.our_client(client) && client.session_drop && client.file && client.keyboard
                });
                output = if !current || !ipc::verified_drop_server(&self.stream) {
                    self.drop_transfer.interrupt("permission_revoked")
                } else if let Some(path) = folder {
                    self.drop_transfer.process(Action::Save(offer, path)).await?
                } else {
                    self.drop_transfer.reject_target(offer)
                };
            }
        }
        if let Some(frame) = output.frame.take() { self.stream.send_session_drop(frame).await?; }
        notify(self.conn_id, output);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_check_requires_a_fresh_reply_on_the_right_connection() {
        let (mut a, mut b) = (InputQuery::default(), InputQuery::default());
        let (tx, old) = mpsc::sync_channel(1);
        let Data::SessionDropInput { request: stale, .. } = a.begin(tx) else { panic!() };
        let (tx, current) = mpsc::sync_channel(1);
        let Data::SessionDropInput { request, .. } = a.begin(tx) else { panic!() };
        assert_eq!(old.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        a.complete(stale, 0);
        b.complete(request, 0);
        assert_eq!(current.try_recv(), Err(mpsc::TryRecvError::Empty));
        a.complete(request, 2345);
        assert_eq!(current.try_recv(), Ok(2345));
        a.complete(request, 0);
        assert_eq!(current.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
