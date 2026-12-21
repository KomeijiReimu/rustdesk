use super::{ipc, Data, InvokeUiCM, IpcTaskRunner, CLIENTS};
#[cfg(feature = "flutter")]
use base::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
use hbb_common::{bytes::Bytes, directories_next::BaseDirs, log, tokio::task, ResultType};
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

impl<T: InvokeUiCM> IpcTaskRunner<T> {
    #[cfg(feature = "flutter")]
    fn may_share_preview(&self) -> bool {
        self.conn_id > 0
            && self.file_drag_remote
            && self.file_transfer_enabled
            && self.file_drag_keyboard
            && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) != "Y"
            && CLIENTS.read().unwrap().get(&self.conn_id).is_some_and(|c| {
                c.tx.same_channel(&self.tx)
                    && c.authorized
                    && !c.disconnected
                    && c.privacy_mode
                    && c.file
                    && c.keyboard
            })
    }

    #[cfg(feature = "flutter")]
    pub(super) async fn privacy_preview(&mut self, token: u64) -> ResultType<()> {
        if !ipc::verified_drop_server(&self.stream) {
            return Ok(());
        }
        let image = if self.may_share_preview() {
            Self::read_user_picture().await.filter(|_| self.may_share_preview())
        } else {
            None
        };
        self.stream
            .send(&Data::PrivacyPreviewReply {
                token,
                image: Bytes::new(),
            })
            .await?;
        self.stream.send_raw(image.unwrap_or_default()).await
    }

    async fn read_user_picture() -> Option<Bytes> {
        match task::spawn_blocking(read_picture).await {
            Ok(Ok(image)) => return Some(image),
            Ok(Err(e)) => {
                hbb_common::throttled_log!(Duration::from_secs(30), warn,
                    "Privacy picture unavailable: kind={:?}, code={:?}", e.kind(), e.raw_os_error());
            }
            Err(_) => log::trace!("Privacy picture reader stopped"),
        }
        None
    }

    fn may_render_local_picture(&self) -> bool {
        self.conn_id > 0
            && self.file_drag_remote
            && self.file_drag_keyboard
            && CLIENTS.read().unwrap().get(&self.conn_id).is_some_and(|c| {
                c.tx.same_channel(&self.tx)
                    && c.authorized
                    && !c.disconnected
                    && c.privacy_mode
                    && c.keyboard
            })
    }

    pub(super) async fn privacy_local_picture(&mut self, token: u64) -> ResultType<()> {
        if !ipc::verified_drop_server(&self.stream) {
            return Ok(());
        }
        let image = if self.may_render_local_picture() {
            Self::read_user_picture().await.filter(|_| self.may_render_local_picture())
        } else {
            None
        };
        self.stream.send(&Data::PrivacyLocalPictureReply {
            token,
            image: Bytes::new(),
        }).await?;
        // Unlike an empty frame (no file), 255 signals a failed local read.
        self.stream.send_raw(image.unwrap_or_else(|| Bytes::from_static(&[255]))).await
    }
}
