use super::{Data, InvokeUiSession, Message, PrivacyScreenImage, Remote, Stream};
use crate::privacy_mode::{
    screen_image, PRIVACY_MODE_IMPL_LINUX, PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE,
    PRIVACY_MODE_IMPL_WIN_MAG,
};
use flutter_rust_bridge::StreamSink;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const CHUNK_SIZE: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

struct Upload {
    data: Vec<u8>,
    offset: usize,
    started: Instant,
    result: Arc<StreamSink<String>>,
}

struct Fetch {
    image: screen_image::Upload,
    progress: Instant,
    result: Arc<StreamSink<Vec<u8>>>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) supported: bool,
    pub(super) preview_supported: bool,
    pub(super) active: bool,
    id: u64,
    upload: Option<Upload>,
    fetch_id: u64,
    fetch: Option<Fetch>,
}

impl State {
    pub(super) fn cancel_fetch(&mut self) {
        if let Some(fetch) = self.fetch.take() {
            fetch.result.add(Vec::new());
        }
    }

    pub(super) fn expire_fetch(&mut self) {
        if self
            .fetch
            .as_ref()
            .is_some_and(|fetch| fetch.progress.elapsed() >= TIMEOUT)
        {
            self.cancel_fetch();
        }
    }

    // Return true only for the first acknowledgement of a live image-capable cover.
    pub(super) fn mode_change(&mut self, key: &str, on: bool) -> bool {
        let was_active = self.active;
        self.active = on
            && matches!(
                key,
                PRIVACY_MODE_IMPL_WIN_MAG | PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE | PRIVACY_MODE_IMPL_LINUX
            );
        if !self.active {
            self.finish("Privacy mode ended");
        }
        self.supported && self.active && !was_active
    }

    pub(super) fn start(&mut self, data: Vec<u8>, result: Arc<StreamSink<String>>) -> bool {
        if !self.supported || !self.active || data.len() > 4 * 1024 * 1024 + 1 {
            result.add("Not available".into());
            return false;
        }
        if let Some(upload) = &self.upload {
            if upload.started.elapsed() < TIMEOUT {
                result.add("An image is already being applied".into());
                return false;
            }
            self.finish("Timeout");
        }
        self.id += 1;
        self.upload = Some(Upload {
            data,
            offset: 0,
            started: Instant::now(),
            result,
        });
        true
    }

    pub(super) fn finish(&mut self, error: &str) {
        if let Some(upload) = self.upload.take() {
            upload.result.add(error.to_owned());
        }
    }

    pub(super) fn reply(&mut self, reply: PrivacyScreenImage) {
        if reply.reply && reply.id == self.id {
            if !reply.error.is_empty() {
                self.finish("Could not apply the privacy screen image.");
            } else if self
                .upload
                .as_ref()
                .is_some_and(|u| u.offset == u.data.len())
            {
                self.finish("");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_image_once_per_cover_including_after_repair() {
        let mut image = State { supported: true, ..Default::default() };
        let key = PRIVACY_MODE_IMPL_WIN_MAG;
        assert!(image.mode_change(key, true)); // partial
        assert!(!image.mode_change(key, true)); // active
        assert!(!image.mode_change(key, true)); // image_failed
        assert!(!image.mode_change(key, false)); // retrying after losing the cover
        assert!(image.mode_change(key, true));
    }
}

impl<T: InvokeUiSession> Remote<T> {
    fn can_fetch_privacy_screen(&self, peer: &Stream) -> bool {
        self.is_connected
            && self.handler.is_default()
            && matches!(self.peer_info.platform.as_str(), "Windows" | "Linux")
            && self.privacy_screen.preview_supported
            && peer.is_secured()
            && !self.handler.lc.read().unwrap().view_only.v
            && *self.handler.server_keyboard_enabled.read().unwrap()
            && *self.handler.server_file_transfer_enabled.read().unwrap()
    }

    pub(super) async fn fetch_privacy_screen(
        &mut self,
        peer: &mut Stream,
        result: Arc<StreamSink<Vec<u8>>>,
    ) {
        self.privacy_screen.cancel_fetch();
        if !self.can_fetch_privacy_screen(peer) {
            result.add(Vec::new());
            return;
        }
        let state = &mut self.privacy_screen;
        state.fetch_id = state.fetch_id.wrapping_add(1).max(1);
        state.fetch = Some(Fetch {
            image: Default::default(),
            progress: Instant::now(),
            result,
        });
        self.request_privacy_screen_chunk(peer, 0).await;
    }

    async fn request_privacy_screen_chunk(&mut self, peer: &mut Stream, offset: u32) {
        let mut msg = Message::new();
        msg.set_privacy_screen_image(PrivacyScreenImage {
            id: self.privacy_screen.fetch_id,
            fetch: true,
            offset,
            ..Default::default()
        });
        if peer.send(&msg).await.is_err() {
            self.privacy_screen.cancel_fetch();
        }
    }

    pub(super) async fn privacy_screen_received(
        &mut self,
        peer: &mut Stream,
        reply: PrivacyScreenImage,
    ) {
        if !reply.fetch {
            self.privacy_screen.reply(reply);
            return;
        }
        if !reply.reply || reply.id != self.privacy_screen.fetch_id {
            return;
        }
        self.privacy_screen.expire_fetch();
        let Some(mut fetch) = self.privacy_screen.fetch.take() else {
            return;
        };
        if !self.can_fetch_privacy_screen(peer) {
            fetch.result.add(Vec::new());
            return;
        }
        match fetch.image.receive_preview(&reply) {
            Ok(None) => {
                fetch.progress = Instant::now();
                self.privacy_screen.fetch = Some(fetch);
                self.request_privacy_screen_chunk(peer, reply.offset + reply.data.len() as u32)
                    .await;
            }
            Ok(Some(image)) => {
                fetch.result.add(image);
            }
            Err(_) => {
                fetch.result.add(Vec::new());
            }
        }
    }

    pub(super) async fn send_privacy_screen_chunk(&mut self, peer: &mut Stream) {
        let state = &mut self.privacy_screen;
        let Some(upload) = &mut state.upload else {
            return;
        };
        if !self.is_connected
            || !self.handler.is_default()
            || !state.supported
            || self.handler.lc.read().unwrap().view_only.v
            || !*self.handler.server_keyboard_enabled.read().unwrap()
            || !*self.handler.server_file_transfer_enabled.read().unwrap()
        {
            state.finish("Permission denied");
            return;
        }
        if upload.started.elapsed() >= TIMEOUT {
            state.finish("Timeout");
            return;
        }
        let end = (upload.offset + CHUNK_SIZE).min(upload.data.len());
        let last = end == upload.data.len();
        let mut msg = Message::new();
        msg.set_privacy_screen_image(PrivacyScreenImage {
            id: state.id,
            offset: upload.offset as _,
            data: upload.data[upload.offset..end].to_vec().into(),
            last,
            reset: upload.data.is_empty(),
            ..Default::default()
        });
        upload.offset = end;
        // Yield to queued input and incoming acknowledgements between chunks.
        if peer.send(&msg).await.is_err()
            || (!last && self.sender.send(Data::SendPrivacyScreenChunk).is_err())
        {
            state.finish("Connection closed");
        }
    }
}
