use super::{ipc::Data, privacy_mode, Connection};
use base::{
    config::keys,
    message_proto::{Message, PrivacyScreenImage},
};
use hbb_common::{bytes::Bytes, rand};
use std::time::{Duration, Instant};

const CHUNK: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Preview {
    id: u64,
    pending: Option<u64>,
    started: Option<Instant>,
    data: Bytes,
    offset: usize,
}

impl Preview {
    pub(super) fn expire(&mut self) {
        if self
            .started
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
        {
            *self = Self::default();
        }
    }

    fn next(&mut self, id: u64, offset: usize) -> PrivacyScreenImage {
        let mut reply = PrivacyScreenImage {
            fetch: true,
            reply: true,
            id,
            last: true,
            ..Default::default()
        };
        if id == self.id && offset == self.offset && self.pending.is_none() && !self.data.is_empty()
        {
            let end = (offset + CHUNK).min(self.data.len());
            reply.offset = offset as u32;
            reply.data = self.data.slice(offset..end);
            reply.last = end == self.data.len();
            self.offset = end;
            if reply.last {
                self.data = Bytes::new();
            }
        }
        reply
    }
}

impl Connection<'_> {
    pub(super) fn can_preview(&self) -> bool {
        self.authorized
            && self.is_authed_remote_conn()
            && self.stream.is_secured()
            && self.services_subed
            && self.peer_keyboard_enabled()
            && self.privacy_mode
            && self.file
            && !self.closed
            && !self.tx_to_cm.is_closed()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) != "Y"
            && !privacy_mode::get_privacy_mode_conn_id()
                .is_some_and(|owner| owner != 0 && owner != self.inner.id)
    }

    pub(super) async fn request_preview(&mut self, request: PrivacyScreenImage) {
        if request.id == 0
            || request.last
            || request.reply
            || request.reset
            || !request.data.is_empty()
            || !request.error.is_empty()
        {
            return;
        }
        self.preview.expire();
        if !self.can_preview() {
            self.preview = Default::default();
        } else if request.offset == 0
            && self.preview.pending.is_none()
            && !self
                .preview
                .started
                .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        {
            let token = rand::random::<u64>();
            self.preview = Preview {
                id: request.id,
                pending: Some(token),
                started: Some(Instant::now()),
                ..Default::default()
            };
            #[cfg(target_os = "linux")]
            {
                let tx = self.tx_from_authed.clone();
                hbb_common::tokio::task::spawn_blocking(move || {
                    let image = privacy_mode::linux::preview().into();
                    if tx.send(Data::PrivacyPreviewReply { token, image }).is_err() {
                        hbb_common::log::trace!("Privacy preview requester disconnected");
                    }
                });
                return;
            }
            #[cfg(windows)]
            if self
                .tx_to_cm
                .send(Data::PrivacyPreviewRequest(token))
                .is_ok()
            {
                return;
            }
            #[cfg(windows)]
            {
                self.preview.pending = None;
            }
        }
        self.send_preview(request.id, request.offset as usize).await;
    }

    pub(super) async fn preview_ready(&mut self, token: u64, image: Bytes) {
        self.preview.expire();
        if self.preview.pending != Some(token) {
            return;
        }
        self.preview.pending = None;
        if self.can_preview() && privacy_mode::screen_image::valid_image(&image) {
            self.preview.data = image;
        }
        self.send_preview(self.preview.id, 0).await;
    }

    async fn send_preview(&mut self, id: u64, offset: usize) {
        let mut msg = Message::new();
        msg.set_privacy_screen_image(self.preview.next(id, offset));
        self.send(msg).await;
    }
}
