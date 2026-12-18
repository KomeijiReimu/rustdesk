use super::{Client, Data, InvokeUiCM, IpcTaskRunner, CLIENTS};
use crate::{flutter, ipc, session_drop::{cancel, Action, Output}};
use base::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
use hbb_common::{log, ResultType};
use std::{collections::HashMap, sync::mpsc, time::Duration};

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
    let data = if action == "unavailable" && offer.is_empty() && paths.is_empty() {
        Data::SessionDropUnavailable
    } else {
        match Action::from_ui(action, offer, paths) {
            None | Some(Action::Show) => return,
            Some(action) => Data::SessionDropLocal(action),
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
        notify(self.conn_id, self.drop_transfer.cancel());
    }

    pub(super) fn drop_permission(&mut self, name: &str, enabled: bool) {
        if !matches!(name, "keyboard" | "file") { return; }
        {
            let mut clients = CLIENTS.write().unwrap();
            let Some(client) = clients.get_mut(&self.conn_id).filter(|c| c.tx.same_channel(&self.tx)) else { return };
            if name == "keyboard" { client.keyboard = enabled; } else { client.file = enabled; }
        }
        if !enabled { self.close_session_drop(); }
    }

    pub(super) async fn drop_action(&mut self, action: Action) -> ResultType<()> {
        let allowed = CLIENTS.read().unwrap().get(&self.conn_id).is_some_and(|client| {
            self.our_client(client) && client.session_drop && client.file && client.keyboard
                && (!matches!(action, Action::Send(_)) || client.session_drop_send)
        });
        let mut output = if allowed {
            self.drop_transfer.process(action).await?
        } else {
            let mut output = self.drop_transfer.cancel();
            if let Action::Incoming(frame) = action {
                if frame.has_begin() { output.frame = Some(cancel(frame.offer_id)); }
            }
            output
        };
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
