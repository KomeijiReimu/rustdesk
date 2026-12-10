use super::{Data, InvokeUiSession, Remote, Stream};
use crate::{client::windows_file_drag::Source, flutter::sessions, flutter_ffi::SessionID};
use base::message_proto::{
    file_drag::Union, FileDrag, FileDragBegin, FileDragChunk, FileDragPoint, Message,
};
use hbb_common::tokio;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone)]
pub enum Action {
    Begin(Vec<String>),
    Over,
    Commit,
    Cancel,
}

#[derive(Clone)]
pub enum Event {
    Local(SessionID, u64, i32, i32, Action),
    WindowClosed(SessionID),
    Prepared(Arc<AtomicBool>, Result<Arc<Source>, &'static str>),
    Chunk(Arc<AtomicBool>, FileDragChunk),
}

#[derive(Default)]
pub(super) struct State {
    pub(super) round: u32,
    pub(super) advertised: bool,
    offer: Option<Offer>,
}

struct Offer {
    ui: SessionID,
    id: u64,
    origin: FileDragPoint,
    over: Option<FileDragPoint>,
    commit: Option<FileDragPoint>,
    source: Option<Arc<Source>>,
    committed: bool,
    reading: bool,
    cancelled: Arc<AtomicBool>,
}

impl State {
    pub(super) fn finish(&mut self, error: &str) {
        if let Some(offer) = self.offer.take() {
            offer.cancelled.store(true, Ordering::Release);
            notify(offer.ui, offer.id, "end", error);
            if let Some(source) = offer.source {
                tokio::task::spawn_blocking(move || drop(source));
            }
        }
    }
}

fn notify(ui: SessionID, id: u64, state: &str, error: &str) {
    if let Some(session) = sessions::get_session_by_session_id(&ui) {
        session.push_event_to(
            "file_drag",
            &[
                ("offer_id", id.to_string().as_str()),
                ("state", state),
                ("error", error),
            ],
            &[&ui],
        );
    }
}

async fn send(peer: &mut Stream, id: u64, action: Union) -> bool {
    let mut msg = Message::new();
    msg.set_file_drag(FileDrag {
        offer_id: id,
        union: Some(action),
        ..Default::default()
    });
    match peer.send(&msg).await {
        Ok(()) => true,
        Err(error) => {
            hbb_common::log::warn!("File drag connection send failed: {error}");
            false
        }
    }
}

impl<T: InvokeUiSession> Remote<T> {
    fn drag_allowed(&self, ui: SessionID) -> bool {
        let Some(session) = sessions::get_session_by_session_id(&ui) else {
            return false;
        };
        Arc::ptr_eq(&session.lc, &self.handler.lc)
            && self.is_connected
            && self.file_drag.advertised
            && self.peer_info.platform == "Windows"
            && self.handler.is_default()
            && !self
                .handler
                .connection_round_state
                .lock()
                .unwrap()
                .is_round_gt(self.file_drag.round)
            && *self.handler.server_keyboard_enabled.read().unwrap()
            && *self.handler.server_file_transfer_enabled.read().unwrap()
            && !self.handler.lc.read().unwrap().view_only.v
    }

    pub(super) async fn cancel_file_drag(&mut self, peer: &mut Stream, error: &str) -> bool {
        let advertised_id = self
            .file_drag
            .offer
            .as_ref()
            .and_then(|o| o.source.as_ref().map(|_| o.id));
        self.file_drag.finish(error);
        match advertised_id {
            Some(id) => send(peer, id, Union::Cancel(true)).await,
            None => true,
        }
    }

    pub(super) async fn file_drag_event(&mut self, event: Event, peer: &mut Stream) -> bool {
        if let Some(offer) = self.file_drag.offer.as_ref() {
            if !self.drag_allowed(offer.ui)
                && !self
                    .cancel_file_drag(peer, "File drag no longer allowed")
                    .await
            {
                return false;
            }
        }
        match event {
            Event::Local(ui, id, x, y, Action::Begin(paths)) => {
                if !self.drag_allowed(ui) {
                    notify(ui, id, "end", "File drag is not available");
                    return true;
                }
                if self.file_drag.offer.is_some() {
                    notify(ui, id, "end", "Another file drag is active");
                    return true;
                }
                let cancelled = Arc::new(AtomicBool::new(false));
                self.file_drag.offer = Some(Offer {
                    ui,
                    id,
                    origin: FileDragPoint {
                        x,
                        y,
                        ..Default::default()
                    },
                    over: None,
                    commit: None,
                    source: None,
                    committed: false,
                    reading: false,
                    cancelled: cancelled.clone(),
                });
                let tx = self.sender.clone();
                tokio::task::spawn_blocking(move || {
                    let source = Source::collect(paths, &cancelled).map(Arc::new);
                    if !cancelled.load(Ordering::Acquire) {
                        let _ = tx.send(Data::WindowsFileDrag(Event::Prepared(cancelled, source)));
                    }
                });
            }
            Event::WindowClosed(ui) => {
                if self.file_drag.offer.as_ref().map(|o| o.ui) == Some(ui) {
                    return self.cancel_file_drag(peer, "Window closed").await;
                }
            }
            Event::Local(ui, id, x, y, action) => {
                let Some(offer) = self
                    .file_drag
                    .offer
                    .as_mut()
                    .filter(|o| o.ui == ui && o.id == id)
                else {
                    return true;
                };
                let point = FileDragPoint {
                    x,
                    y,
                    ..Default::default()
                };
                match action {
                    Action::Cancel => return self.cancel_file_drag(peer, "Cancelled").await,
                    Action::Over if !offer.committed => {
                        if offer.source.is_some() {
                            return send(peer, id, Union::Over(point)).await;
                        }
                        offer.over = Some(point);
                    }
                    Action::Commit if !offer.committed => {
                        offer.committed = true;
                        if offer.source.is_some() {
                            return send(peer, id, Union::Commit(point)).await;
                        }
                        offer.commit = Some(point);
                    }
                    _ => (),
                }
            }
            Event::Prepared(token, result) => {
                let Some(offer) = self
                    .file_drag
                    .offer
                    .as_mut()
                    .filter(|o| Arc::ptr_eq(&o.cancelled, &token))
                else {
                    return true;
                };
                let source = match result {
                    Ok(source) => source,
                    Err(error) => {
                        self.file_drag.finish(error);
                        return true;
                    }
                };
                let begin = FileDragBegin {
                    entries: source.entries.clone(),
                    x: offer.origin.x,
                    y: offer.origin.y,
                    ..Default::default()
                };
                offer.source = Some(source);
                if !send(peer, offer.id, Union::Begin(begin)).await {
                    return false;
                }
                if let Some(point) = offer.over.take() {
                    if !send(peer, offer.id, Union::Over(point)).await {
                        return false;
                    }
                }
                if let Some(point) = offer.commit.take() {
                    return send(peer, offer.id, Union::Commit(point)).await;
                }
            }
            Event::Chunk(token, chunk) => {
                if let Some(offer) = self
                    .file_drag
                    .offer
                    .as_mut()
                    .filter(|o| Arc::ptr_eq(&o.cancelled, &token))
                {
                    offer.reading = false;
                    return send(peer, offer.id, Union::Chunk(chunk)).await;
                }
            }
        }
        true
    }

    pub(super) async fn file_drag_peer(&mut self, drag: FileDrag, peer: &mut Stream) -> bool {
        let Some(offer) = self
            .file_drag
            .offer
            .as_ref()
            .filter(|o| o.id == drag.offer_id && o.source.is_some())
        else {
            return true;
        };
        if !self.drag_allowed(offer.ui) {
            return self
                .cancel_file_drag(peer, "File drag no longer allowed")
                .await;
        }
        match drag.union {
            Some(Union::Feedback(copy)) => {
                notify(offer.ui, offer.id, if copy { "copy" } else { "none" }, "")
            }
            Some(Union::End(error)) => self.file_drag.finish(&error),
            Some(Union::Read(req)) => {
                if !offer.committed || offer.reading {
                    return send(
                        peer,
                        offer.id,
                        Union::Chunk(FileDragChunk {
                            request_id: req.request_id,
                            error: "File is not available for reading".into(),
                            ..Default::default()
                        }),
                    )
                    .await;
                }
                let Some(source) = offer.source.clone() else {
                    return true;
                };
                let token = offer.cancelled.clone();
                let tx = self.sender.clone();
                if let Some(offer) = self.file_drag.offer.as_mut() {
                    offer.reading = true;
                }
                tokio::task::spawn_blocking(move || {
                    if token.load(Ordering::Acquire) {
                        return;
                    }
                    let mut chunk = FileDragChunk {
                        request_id: req.request_id,
                        ..Default::default()
                    };
                    match source.read(&req) {
                        Ok(bytes) => chunk.data = bytes.into(),
                        Err(error) => chunk.error = error.into(),
                    }
                    if !token.load(Ordering::Acquire) {
                        let _ = tx.send(Data::WindowsFileDrag(Event::Chunk(token, chunk)));
                    }
                });
            }
            _ => (),
        }
        true
    }
}
