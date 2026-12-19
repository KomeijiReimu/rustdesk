use super::{ipc, Data, InvokeUiCM, IpcTaskRunner, CLIENTS};
use base::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
use hbb_common::{bytes::Bytes, directories_next::BaseDirs, tokio::task, ResultType};
use std::{fs, io::Read, os::windows::fs::MetadataExt};

// The interactive CM, never the SYSTEM service, reads the user's fixed picture.
fn read_picture() -> Option<Bytes> {
    const REPARSE: u32 = 0x400;
    const LIMIT: u64 = 4 * 1024 * 1024 + 1;
    let folder = BaseDirs::new()?.data_local_dir().join("RustDesk");
    let path = folder.join("privacy-screen.bin");
    for item in [&folder, &path] {
        if fs::symlink_metadata(item).ok()?.file_attributes() & REPARSE != 0 {
            return None;
        }
    }
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || !(2..=LIMIT).contains(&meta.len()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    crate::privacy_mode::screen_image::valid_image(&bytes).then(|| bytes.into())
}

impl<T: InvokeUiCM> IpcTaskRunner<T> {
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

    pub(super) async fn privacy_preview(&mut self, token: u64) -> ResultType<()> {
        if !ipc::verified_drop_server(&self.stream) {
            return Ok(());
        }
        let image = if self.may_share_preview() {
            task::spawn_blocking(read_picture)
                .await?
                .filter(|_| self.may_share_preview())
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
}
