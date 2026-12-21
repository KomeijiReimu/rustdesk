use super::{ipc, Data, InvokeUiCM, IpcTaskRunner, CLIENTS};
#[cfg(feature = "flutter")]
use base::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
use hbb_common::{
    bytes::Bytes,
    directories_next::BaseDirs,
    log,
    tokio::{
        self,
        sync::{oneshot, Semaphore},
        time::Instant,
    },
    ResultType,
};
use std::{
    fs,
    io::{self, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    time::Duration,
};
use winapi::um::winbase::FILE_FLAG_OPEN_REPARSE_POINT;

// The interactive CM, never the SYSTEM service, reads the user's fixed picture.
fn read_picture() -> io::Result<Bytes> {
    const REPARSE: u32 = 0x400;
    const LIMIT: u64 = 4 * 1024 * 1024 + 1;
    let dirs = BaseDirs::new().ok_or(io::ErrorKind::NotFound)?;
    let folder = dirs.data_local_dir().join("RustDesk");
    let path = folder.join("privacy-screen.bin");
    for item in [&folder, &path] {
        match fs::symlink_metadata(item) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Bytes::new()),
            Err(e) => return Err(e),
            Ok(meta) if meta.file_attributes() & REPARSE != 0 => {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(_) => {}
        }
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & REPARSE != 0 || !(2..=LIMIT).contains(&meta.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if !crate::privacy_mode::screen_image::valid_image(&bytes) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes.into())
}

// File I/O may remain blocked after a timeout. Hold the global permit on the
// reader itself, never on the request or the CM runtime's blocking pool.
static READERS: Semaphore = Semaphore::const_new(4);
const READ_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy)]
pub(super) enum Picture {
    Local,
    #[cfg(feature = "flutter")]
    Preview,
}

struct Request {
    conn_id: i32,
    token: u64,
    deadline: Instant,
    reader: Option<Reader>,
    image: Option<Bytes>,
}

type Reader = oneshot::Receiver<io::Result<Bytes>>;

impl Request {
    fn new(conn_id: i32, token: u64, reader: Option<Reader>) -> Self {
        Self {
            conn_id,
            token,
            deadline: Instant::now() + READ_TIMEOUT,
            reader,
            image: None,
        }
    }

    fn start_reader() -> Option<Reader> {
        let Ok(permit) = READERS.try_acquire() else {
            log::trace!("Privacy picture readers busy");
            return None;
        };
        let (tx, rx) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("privacy-picture".into())
            .spawn(move || {
                let _permit = permit;
                if !tx.is_closed() && tx.send(read_picture()).is_err() {
                    log::trace!("Privacy picture request expired");
                }
            });
        match worker {
            Ok(_) => Some(rx),
            Err(e) => {
                hbb_common::throttled_log!(Duration::from_secs(30), warn,
                    "Privacy picture reader unavailable: {:?}", e.kind());
                None
            }
        }
    }

    async fn ready(slot: &mut Option<Self>) {
        let Some(request) = slot else { return std::future::pending().await };
        let Some(reader) = request.reader.as_mut() else { return };
        // Borrow the receiver: losing select! to other IPC traffic must neither
        // drop the result nor restart the deadline.
        match tokio::time::timeout_at(request.deadline, reader).await {
            Ok(Ok(Ok(image))) => request.image = Some(image),
            Ok(Ok(Err(e))) => hbb_common::throttled_log!(Duration::from_secs(30), warn,
                "Privacy picture unavailable: kind={:?}, code={:?}", e.kind(), e.raw_os_error()),
            Ok(Err(_)) => log::trace!("Privacy picture reader stopped"),
            Err(_) => log::trace!("Privacy picture read timed out"),
        }
        request.reader = None;
    }
}

#[derive(Default)]
pub(super) struct PictureReads {
    local: Option<Request>,
    #[cfg(feature = "flutter")]
    preview: Option<Request>,
    privacy_revoked: bool,
    closed: bool,
}

impl PictureReads {
    fn slot(&mut self, kind: Picture) -> &mut Option<Request> {
        match kind {
            Picture::Local => &mut self.local,
            #[cfg(feature = "flutter")]
            Picture::Preview => &mut self.preview,
        }
    }

    pub(super) fn close(&mut self) {
        *self = Self { closed: true, ..Default::default() };
    }

    pub(super) fn permission(&mut self, name: &str, enabled: bool) {
        if name == "privacy_mode" {
            self.privacy_revoked = !enabled;
        }
        if enabled {
            return;
        }
        // Dropping a slot also discards a completed but not yet sent image.
        // Re-granting a permission must never resurrect its previous request.
        if matches!(name, "keyboard" | "privacy_mode") {
            self.local = None;
        }
        #[cfg(feature = "flutter")]
        if matches!(name, "keyboard" | "privacy_mode" | "file") {
            self.preview = None;
        }
    }

    pub(super) async fn ready(&mut self) -> Picture {
        #[cfg(feature = "flutter")]
        {
            tokio::select! {
                _ = Request::ready(&mut self.local) => Picture::Local,
                _ = Request::ready(&mut self.preview) => Picture::Preview,
            }
        }
        #[cfg(not(feature = "flutter"))]
        {
            Request::ready(&mut self.local).await;
            Picture::Local
        }
    }

    fn reply(&mut self, kind: Picture, conn_id: i32, allowed: bool) -> Option<(Data, Bytes)> {
        let request = self.slot(kind).take()?;
        if request.conn_id != conn_id {
            return None;
        }
        let image = request.image.filter(|_| {
            allowed && !self.privacy_revoked && Instant::now() < request.deadline
        });
        let token = request.token;
        Some(match kind {
            Picture::Local => (
                Data::PrivacyLocalPictureReply { token, image: Bytes::new() },
                // An empty frame means no file; 255 means the read failed.
                image.unwrap_or_else(|| Bytes::from_static(&[255])),
            ),
            #[cfg(feature = "flutter")]
            Picture::Preview => (
                Data::PrivacyPreviewReply { token, image: Bytes::new() },
                image.unwrap_or_default(),
            ),
        })
    }
}

impl<T: InvokeUiCM> IpcTaskRunner<T> {
    // None means the login or pipe is no longer ours: don't send even a header.
    fn picture_permission(&self, kind: Picture) -> Option<bool> {
        if self.conn_id <= 0 || !ipc::verified_drop_server(&self.stream) {
            return None;
        }
        let access = match kind {
            Picture::Local => true,
            #[cfg(feature = "flutter")]
            Picture::Preview => self.file_transfer_enabled
                && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) != "Y",
        };
        let clients = CLIENTS.read().unwrap();
        let client = clients.get(&self.conn_id)?;
        if !client.tx.same_channel(&self.tx) || !client.authorized || client.disconnected {
            return None;
        }
        Some(access && self.file_drag_remote && self.file_drag_keyboard && client.keyboard
            && client.privacy_mode && (matches!(kind, Picture::Local) || client.file))
    }

    pub(super) fn request_picture(&self, reads: &mut PictureReads, kind: Picture, token: u64) {
        *reads.slot(kind) = None;
        if reads.closed {
            return;
        }
        if let Some(allowed) = self.picture_permission(kind) {
            let reader = if allowed && !reads.privacy_revoked { Request::start_reader() } else { None };
            *reads.slot(kind) = Some(Request::new(self.conn_id, token, reader));
        }
    }

    pub(super) async fn finish_picture(
        &mut self,
        reads: &mut PictureReads,
        kind: Picture,
    ) -> ResultType<()> {
        let Some(allowed) = self.picture_permission(kind) else {
            *reads.slot(kind) = None;
            return Ok(());
        };
        // A queued local permission change or Close takes precedence. Keep
        // the completed slot until the normal control branch drains the queue.
        if !self.rx.is_empty() {
            return Ok(());
        }
        let Some((header, bytes)) = reads.reply(kind, self.conn_id, allowed) else {
            return Ok(());
        };
        self.stream.send(&header).await?;
        self.stream.send_raw(bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn timeout_drops_slow_reader_but_missing_picture_is_not_an_error() {
        let mut reads = PictureReads::default();
        let (slow, rx) = oneshot::channel();
        reads.local = Some(Request::new(7, 1, Some(rx)));
        let kind = reads.ready().await;
        assert!(slow.is_closed());
        let (header, bytes) = reads.reply(kind, 7, true).unwrap();
        assert!(matches!(header, Data::PrivacyLocalPictureReply { token: 1, .. }));
        assert_eq!(&bytes[..], &[255]);

        let (tx, rx) = oneshot::channel();
        reads.local = Some(Request::new(7, 2, Some(rx)));
        tx.send(Ok(Bytes::new())).unwrap();
        let kind = reads.ready().await;
        assert!(reads.reply(kind, 7, true).unwrap().1.is_empty());
    }

    #[tokio::test]
    async fn replacement_revocation_and_disconnect_invalidate_old_results() {
        let mut reads = PictureReads::default();
        let (old, rx) = oneshot::channel();
        reads.local = Some(Request::new(7, 1, Some(rx)));
        let (new, rx) = oneshot::channel();
        reads.local = Some(Request::new(7, 2, Some(rx)));
        assert!(old.send(Ok(Bytes::from_static(b"old"))).is_err());
        new.send(Ok(Bytes::from_static(b"new"))).unwrap();
        let kind = reads.ready().await;
        reads.permission("privacy_mode", false);
        reads.permission("privacy_mode", true);
        assert!(reads.reply(kind, 7, true).is_none());

        let (slow, rx) = oneshot::channel();
        reads.local = Some(Request::new(7, 3, Some(rx)));
        reads.close();
        assert!(slow.is_closed());
    }

    #[cfg(feature = "flutter")]
    #[tokio::test]
    async fn revoking_preview_does_not_cancel_local_rendering() {
        let mut reads = PictureReads::default();
        let (local, rx) = oneshot::channel();
        reads.local = Some(Request::new(7, 1, Some(rx)));
        let (preview, rx) = oneshot::channel();
        reads.preview = Some(Request::new(7, 2, Some(rx)));
        preview.send(Ok(Bytes::from_static(b"preview"))).unwrap();
        let kind = reads.ready().await;
        reads.permission("file", false);
        reads.permission("file", true);
        assert!(reads.reply(kind, 7, true).is_none());
        local.send(Ok(Bytes::from_static(b"local"))).unwrap();
        let kind = reads.ready().await;
        let (header, image) = reads.reply(kind, 7, true).unwrap();
        assert!(matches!(header, Data::PrivacyLocalPictureReply { token: 1, .. }));
        assert_eq!(&image[..], b"local");
    }
}
