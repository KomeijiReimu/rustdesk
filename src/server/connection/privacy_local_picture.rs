use super::{ipc::Data, privacy_mode, Connection};
use hbb_common::{bytes::Bytes, rand, tokio::task};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct LocalPicture {
    token: Option<u64>,
    pid: u32,
    started: Instant,
    delivery: Arc<Delivery>,
}

#[derive(Default)]
struct Delivery {
    cancelled: AtomicBool,
    failed: OnceLock<bool>,
}

impl Drop for LocalPicture {
    fn drop(&mut self) {
        self.delivery.cancelled.store(true, Ordering::Release);
    }
}

impl LocalPicture {
    fn failed(&self) -> bool {
        self.delivery.failed.get().copied()
            .unwrap_or_else(|| self.started.elapsed() >= TIMEOUT)
    }

    fn claim(&mut self, token: u64, renderer: Option<u32>) -> bool {
        // TIMEOUT reports a fallback, not revocation. The initial request can
        // spend that long queued behind a slow Windows desktop login.
        if self.token != Some(token) || Some(self.pid) != renderer {
            return false;
        }
        self.token = None;
        true
    }
}

impl Connection<'_> {
    fn local_picture_renderer(&self) -> Option<u32> {
        if !self.authorized
            || !self.is_authed_remote_conn()
            || !self.privacy_mode
            || !self.peer_keyboard_enabled()
            || self.closed
        {
            return None;
        }
        privacy_mode::image_broker_pid(self.inner.id)
    }

    pub(super) fn request_local_picture(&mut self) {
        self.cancel_local_picture();
        let Some(pid) = self.local_picture_renderer() else { return };
        let token = rand::random::<u64>();
        let delivery = Arc::new(Delivery::default());
        if self.tx_to_cm.send(Data::PrivacyLocalPictureRequest(token)).is_err() {
            delivery.failed.get_or_init(|| true);
        }
        self.local_picture = Some(LocalPicture {
            token: Some(token),
            pid,
            started: Instant::now(),
            delivery,
        });
    }

    pub(super) fn cancel_local_picture(&mut self) {
        self.local_picture = None;
    }

    pub(super) fn local_picture_failed(&self) -> bool {
        self.local_picture.as_ref().is_some_and(LocalPicture::failed)
    }

    pub(super) fn local_picture_ready(&mut self, token: u64, image: Bytes) {
        let renderer = self.local_picture_renderer();
        let Some(request) = self.local_picture.as_mut() else { return };
        if !request.claim(token, renderer) {
            return;
        }
        let (id, pid) = (self.inner.id, request.pid);
        let delivery = Arc::clone(&request.delivery);
        task::spawn_blocking(move || {
            // Serialize local deliveries only. A newer request cancels queued work
            // and cannot be overtaken by an earlier in-flight WM_COPYDATA.
            static DELIVERY: Mutex<()> = Mutex::new(());
            if delivery.cancelled.load(Ordering::Acquire) {
                return;
            }
            let _guard = DELIVERY.lock().unwrap();
            let result = privacy_mode::win_topmost_window::send_local_picture(
                id, pid, &image, &delivery.cancelled,
            );
            if delivery.cancelled.load(Ordering::Acquire) {
                return;
            }
            if let Err(reason) = result {
                hbb_common::throttled_log!(Duration::from_secs(30), warn,
                    "Privacy local picture: {reason}");
            }
            delivery.failed.get_or_init(|| result.is_err());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_login_accepts_only_one_current_picture_after_fallback() {
        let delivery = Arc::new(Delivery::default());
        let mut picture = LocalPicture {
            token: Some(13),
            pid: 42,
            started: Instant::now() - TIMEOUT,
            delivery: delivery.clone(),
        };
        assert!(picture.failed());
        assert!(!picture.claim(13, None));
        assert!(!picture.claim(13, Some(41)));
        assert!(!picture.claim(12, Some(42)));
        assert!(picture.claim(13, Some(42)));
        assert!(!picture.claim(13, Some(42)));
        delivery.failed.set(false).unwrap();
        assert!(!picture.failed());
        drop(picture);
        assert!(delivery.cancelled.load(Ordering::Acquire));
    }
}
