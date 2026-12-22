use super::{Duration, Instant, Interface, InvokeUiSession, MediaData, Message, Misc, Remote, Stream};

const DECODER_WARN: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Credits {
    epoch: u64,
    pending: u8,
    barriers: usize,
    waiting: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum Reset {
    Ignore,
    Start,
    Reack,
}

impl Credits {
    pub(super) fn writable(&self) -> bool {
        self.barriers == 0 && self.pending < 2
    }

    pub(super) fn queued(&mut self) -> u64 {
        debug_assert!(self.writable());
        if self.pending == 0 {
            self.waiting = Some(Instant::now());
        }
        self.pending += 1;
        self.epoch
    }

    fn take_timeout(&mut self) -> Option<Duration> {
        let age = self.waiting?.elapsed();
        if age < DECODER_WARN {
            return None;
        }
        self.waiting = None;
        Some(age)
    }

    fn reset(&mut self, epoch: u64, decoders: usize) -> Reset {
        if self.barriers != 0 || epoch == 0 {
            return Reset::Ignore;
        }
        if epoch == self.epoch {
            return Reset::Reack;
        }
        if self.epoch.checked_add(1) != Some(epoch) {
            return Reset::Ignore;
        }
        hbb_common::throttled_log!(DECODER_WARN, info,
            "Video decoder reset started: epoch={epoch} pending={} barriers={decoders}",
            self.pending);
        self.epoch = epoch;
        self.pending = 0;
        self.barriers = decoders;
        self.waiting = (decoders != 0).then(Instant::now);
        Reset::Start
    }

    fn resumed(&self) -> Message {
        let mut msg = Message::new();
        msg.set_video_resumed(self.epoch);
        msg
    }

    pub(super) fn consumed(&mut self, epoch: u64) -> Option<Message> {
        if epoch != self.epoch {
            return None;
        }
        // No new video is admitted until all reset markers return. At that
        // point there can be no old FIFO work left on *any* display.
        if self.barriers != 0 {
            self.barriers -= 1;
            if self.barriers != 0 {
                return None;
            }
            self.waiting = None;
            return Some(self.resumed());
        }
        self.pending = self.pending.checked_sub(1)?;
        self.waiting = (self.pending != 0).then(Instant::now);
        let mut receipt = Misc::new();
        receipt.set_video_received(true);
        let mut msg = Message::new();
        msg.set_misc(receipt);
        Some(msg)
    }
}

impl<T: InvokeUiSession> Remote<T> {
    pub(super) fn video_decoder_status(&mut self) {
        if let Some(age) = self.lan_credits.take_timeout() {
            hbb_common::throttled_log!(DECODER_WARN, warn,
                "Video decoder progress timeout: epoch={} pending={} barriers={} age_ms={}",
                self.lan_credits.epoch, self.lan_credits.pending, self.lan_credits.barriers,
                age.as_millis());
            if self.lan_credits.barriers != 0 {
                self.video_recovering();
            }
        }
    }

    pub(super) async fn handle_video_reset(&mut self, peer: &mut Stream, epoch: u64) -> bool {
        match self.lan_credits.reset(epoch, self.video_threads.len()) {
            Reset::Ignore => return true,
            Reset::Reack => {}
            Reset::Start => {
                self.video_recovering();
                for thread in self.video_threads.values() {
                    *thread.discard_queue.write().unwrap() = true;
                    let queue = thread.video_queue.write().unwrap();
                    while queue.pop().is_some() {}
                    drop(queue);
                    // Post a barrier behind Reset, not a blocking wait on the
                    // network loop. Even a stuck decoder cannot queue retries.
                    let tx = &thread.video_sender;
                    if tx.send(MediaData::Reset).is_err()
                        || tx
                            .send(MediaData::LanReceipt(self.sender.clone(), epoch))
                            .is_err()
                    {
                        self.handler
                            .on_establish_connection_error("Video decoder stopped".into());
                        return false;
                    }
                }
                if self.lan_credits.barriers != 0 {
                    return true;
                }
            }
        }
        self.send_video_reply(peer, self.lan_credits.resumed()).await
    }

    pub(super) async fn send_video_reply(&mut self, peer: &mut Stream, msg: Message) -> bool {
        if let Err(err) = peer.send(&msg).await {
            hbb_common::throttled_log!(DECODER_WARN, warn,
                "Video reply send failed: epoch={}", self.lan_credits.epoch);
            self.sent_close_reason = true;
            if !self.recover_transport(Some("network")) {
                self.handler.on_establish_connection_error(err.to_string());
            }
            return false;
        }
        if msg.video_resumed() != 0 {
            // The FIFO barrier confirms decoder reset, not first render.
            hbb_common::throttled_log!(DECODER_WARN, info,
                "Video decoder reset acknowledged: epoch={}", msg.video_resumed());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Credits, Reset, DECODER_WARN};
    use hbb_common::tokio::{self, time::advance};

    #[tokio::test(start_paused = true)]
    async fn decoder_warnings_require_pending_work_and_fire_once_per_stall() {
        let mut c = Credits::default();
        advance(DECODER_WARN).await;
        assert!(c.take_timeout().is_none());
        c.queued();
        advance(DECODER_WARN).await;
        assert_eq!(c.take_timeout(), Some(DECODER_WARN));
        assert!(c.take_timeout().is_none());
        assert_eq!(c.reset(1, 2), Reset::Start);
        assert!(c.consumed(1).is_none());
        advance(DECODER_WARN).await;
        assert_eq!(c.take_timeout(), Some(DECODER_WARN));
        assert!(c.take_timeout().is_none());
        assert_eq!(c.consumed(1).unwrap().video_resumed(), 1);
        advance(DECODER_WARN).await;
        assert!(c.take_timeout().is_none());
    }

    #[test]
    fn resume_waits_for_every_decoder_and_late_credits_never_cross_epochs() {
        let mut c = Credits::default();
        assert_eq!(c.queued(), 0);
        assert_eq!(c.queued(), 0);
        assert!(!c.writable());
        assert_eq!(c.reset(0, 2), Reset::Ignore);
        assert_eq!(c.reset(2, 2), Reset::Ignore);
        assert_eq!(c.reset(1, 2), Reset::Start);
        assert!(c.consumed(0).is_none());
        assert!(c.consumed(1).is_none());
        assert_eq!(c.reset(1, 2), Reset::Ignore);
        assert_eq!(c.reset(2, 2), Reset::Ignore);
        assert!(!c.writable());
        assert_eq!(c.consumed(1).unwrap().video_resumed(), 1);
        assert!(c.writable());
        assert_eq!(c.queued(), 1);
        assert_eq!(c.reset(1, 2), Reset::Reack);
        assert!(c.consumed(0).is_none());
        assert!(c.consumed(1).unwrap().misc().video_received());
        assert!(c.consumed(1).is_none());
        assert_eq!(c.reset(2, 0), Reset::Start);
        assert_eq!(c.reset(1, 0), Reset::Ignore);
        assert_eq!(c.resumed().video_resumed(), 2);
    }
}
