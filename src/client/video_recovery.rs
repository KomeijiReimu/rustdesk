use super::{Interface, InvokeUiSession, MediaData, Message, Misc, Remote, Stream};

#[derive(Default)]
pub(super) struct Credits {
    epoch: u64,
    pending: u8,
    barriers: usize,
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
        self.pending += 1;
        self.epoch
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
        self.epoch = epoch;
        self.pending = 0;
        self.barriers = decoders;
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
            return (self.barriers == 0).then(|| self.resumed());
        }
        self.pending = self.pending.checked_sub(1)?;
        let mut receipt = Misc::new();
        receipt.set_video_received(true);
        let mut msg = Message::new();
        msg.set_misc(receipt);
        Some(msg)
    }
}

impl<T: InvokeUiSession> Remote<T> {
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
            self.sent_close_reason = true;
            if !self.recover_transport(Some("network")) {
                self.handler.on_establish_connection_error(err.to_string());
            }
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Credits, Reset};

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
