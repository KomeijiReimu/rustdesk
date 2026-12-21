use super::failure::Failure;
use base::{
    file_drag::{MAX_ENTRIES, MAX_READ},
    message_proto::{file_drag::Union, FileDrag},
};
use hbb_common::protobuf::Message as _;
use std::collections::VecDeque;

pub(crate) const MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Route {
    active: Option<u64>,
    reverse: bool,
    // Only nonempty file indexes and lengths are needed to authorize reads.
    files: VecDeque<(u32, u64)>,
    offset: u64,
    request_id: u32,
    pending: u32,
}

impl Route {
    pub(crate) fn active(&self) -> Option<u64> {
        self.active
    }

    pub(crate) fn reverse(&self) -> bool {
        self.reverse
    }

    pub(crate) fn finish(&mut self) -> Option<u64> {
        std::mem::take(self).active
    }

    // Errors leave the active id intact so the caller can reject a conflicting
    // offer without cancelling the transfer already in progress.
    pub(crate) fn accept(
        &mut self,
        frame: &FileDrag,
        peer: bool,
        one_way: bool,
    ) -> Result<bool, &'static str> {
        let id = frame.offer_id;
        if id == 0 {
            return Err("Invalid drop offer id");
        }
        if !matches!(frame.union, Some(Union::Begin(_))) && self.active != Some(id) {
            return Ok(false);
        }
        if frame.compute_size() > MAX_FRAME as u64 {
            return Err("Drop frame is too large");
        }
        if matches!(frame.union, Some(Union::Cancel(true))) {
            self.finish();
            return Ok(true);
        }
        if one_way && self.reverse {
            return Err("Reverse drop is disabled");
        }
        let sender = peer != self.reverse;
        match frame.union.as_ref() {
            Some(Union::Begin(begin)) => {
                if self.active.is_some() || (one_way && !peer) {
                    return Err("Drop offer not allowed");
                }
                if begin.x != 0
                    || begin.y != 0
                    || begin.gesture != 0
                    || begin.locally_selected
                    || begin.destination.as_ref().is_some_and(|p| !peer || (p.x, p.y) == (0, 0))
                    || begin.entries.is_empty()
                    || begin.entries.len() > MAX_ENTRIES
                    || begin
                        .entries
                        .iter()
                        .any(|e| (e.directory && e.size != 0) || e.size > i64::MAX as u64)
                {
                    return Err("Invalid drop offer");
                }
                self.active = Some(id);
                self.reverse = !peer;
                self.request_id = 1;
                self.files.extend(
                    begin
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.size != 0)
                        .map(|(index, e)| (index as u32, e.size)),
                );
            }
            Some(Union::Read(read)) if !sender && self.pending == 0 => {
                let &(index, size) = self.files.front().ok_or("Unexpected drop read")?;
                if read.request_id != self.request_id
                    || read.index != index
                    || read.offset != self.offset
                    || read.length != (size - self.offset).min(MAX_READ as u64) as u32
                {
                    return Err("Invalid drop read");
                }
                self.pending = read.length;
            }
            Some(Union::Chunk(chunk)) if sender && self.pending != 0 => {
                if chunk.request_id != self.request_id
                    || chunk.data.len() != self.pending as usize
                    || !chunk.error.is_empty()
                {
                    return Err("Invalid drop chunk");
                }
                self.offset += u64::from(self.pending);
                self.pending = 0;
                self.request_id = self.request_id.wrapping_add(1).max(1);
                if self
                    .files
                    .front()
                    .is_some_and(|&(_, size)| self.offset == size)
                {
                    self.files.pop_front();
                    self.offset = 0;
                }
            }
            Some(Union::End(end)) if !sender && end.is_empty() && self.files.is_empty() => {
                self.finish();
            }
            // A read error can only replace an outstanding chunk. The receiver
            // can fail before the first read or between chunks, never in flight.
            Some(Union::End(end))
                if sender == (self.pending != 0) && Failure::from_end(end, sender).is_some() =>
            {
                self.finish();
            }
            Some(Union::End(end))
                if !peer
                    && !self.reverse
                    && end == super::TARGET_UNAVAILABLE
                    && self.request_id == 1
                    && self.pending == 0 =>
            {
                self.finish();
            }
            _ => return Err("Unexpected drop frame"),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_drop::{frame, Transfer};
    use base::message_proto::{FileDragBegin, FileDragChunk, FileDragEntry, FileDragRead};
    use std::fs;

    fn begin(id: u64, size: u64) -> FileDrag {
        frame(
            id,
            Union::Begin(FileDragBegin {
                entries: vec![FileDragEntry {
                    name: "file".into(),
                    size,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        )
    }

    #[test]
    fn forwards_real_transfers_in_both_directions() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let bytes = vec![73; MAX_READ as usize + 5];
        fs::write(dir.join("empty"), b"").unwrap();
        fs::write(dir.join("data"), &bytes).unwrap();
        let mut route = Route::default();
        for peer in [true, false] {
            let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
            let paths = ["empty", "data"].map(|file| dir.join(file).to_str().unwrap().to_owned());
            let offer = sender.local("send", 0, paths.into()).frame.unwrap();
            let id = offer.offer_id;
            let one_way = peer;
            assert_eq!(route.accept(&offer, peer, one_way), Ok(true));
            assert_eq!(route.active(), Some(id));
            assert_eq!(route.reverse(), !peer);
            assert!(receiver.peer(offer).frame.is_none());
            let mut reply = receiver.local("accept", id, vec![dir.to_str().unwrap().into()]);
            for _ in 0..2 {
                let read = reply.frame.unwrap();
                assert_eq!(route.accept(&read, !peer, one_way), Ok(true));
                let chunk = sender.peer(read).frame.unwrap();
                assert_eq!(route.accept(&chunk, peer, one_way), Ok(true));
                reply = receiver.peer(chunk);
            }
            let end = reply.frame.unwrap();
            assert_eq!(route.accept(&end, !peer, one_way), Ok(true));
            assert!(sender.peer(end).frame.is_none());
            assert_eq!(route.active(), None);
            let event = reply.event.unwrap();
            let folder = &event.iter().find(|(k, _)| *k == "folder").unwrap().1;
            assert_eq!(
                fs::read(std::path::Path::new(folder).join("data")).unwrap(),
                bytes
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failure_frames_are_directional_bounded_and_never_completion() {
        let mut route = Route::default();
        let mut offer = begin(1, 1);
        offer.mut_begin().locally_selected = true;
        assert!(route.accept(&offer, false, false).is_err());
        offer.mut_begin().locally_selected = false;
        assert_eq!(route.accept(&offer, false, false), Ok(true));
        let end = |code: &str| frame(1, Union::End(code.into()));
        let error = end("save_error:sync:no_space");
        assert!(route.accept(&error, false, false).is_err());
        assert!(route.accept(&end("source_error:read:io"), false, false).is_err());
        assert!(route.accept(&end("save_error:sync:secret"), true, false).is_err());
        assert!(route.accept(&end("save_error:sync:no_space:extra"), true, false).is_err());
        assert!(route.accept(&end(""), true, false).is_err());
        assert_eq!(route.accept(&error, true, false), Ok(true));
        assert_eq!(route.active(), None);
    }

    #[test]
    fn one_way_blocks_reverse_offers_and_revoked_transfers_but_not_cancel() {
        let mut route = Route::default();
        let offer = begin(1, 0);
        assert!(route.accept(&offer, false, true).is_err());
        assert_eq!(route.active(), None);
        assert_eq!(route.accept(&offer, false, false), Ok(true));
        let end = frame(1, Union::End(String::new()));
        assert!(route.accept(&end, true, true).is_err());
        assert_eq!(
            route.accept(&frame(1, Union::Cancel(true)), false, true),
            Ok(true)
        );
        assert_eq!(route.accept(&offer, true, true), Ok(true));
        assert_eq!(route.accept(&end, false, true), Ok(true));
    }

    #[test]
    fn rejects_conflicting_or_unsolicited_data_and_out_of_sequence_reads() {
        let mut route = Route::default();
        let read = frame(
            1,
            Union::Read(FileDragRead {
                request_id: 1,
                length: 2,
                ..Default::default()
            }),
        );
        let chunk = frame(
            1,
            Union::Chunk(FileDragChunk {
                request_id: 1,
                data: vec![1].into(),
                ..Default::default()
            }),
        );
        assert_eq!(route.accept(&read, true, false), Ok(false));
        let mut oversized = begin(1, 2);
        if let Some(Union::Begin(offer)) = &mut oversized.union {
            offer.entries[0].name = "x".repeat(MAX_FRAME);
        }
        assert!(route.accept(&oversized, false, false).is_err());
        assert_eq!(route.accept(&begin(1, 2), false, false), Ok(true));
        assert!(route.accept(&begin(2, 2), true, false).is_err());
        assert_eq!(
            route.accept(&frame(2, Union::Cancel(true)), true, false),
            Ok(false)
        );
        assert!(route.accept(&chunk, false, false).is_err());
        assert!(route.accept(&read, false, false).is_err());
        assert_eq!(route.accept(&read, true, false), Ok(true));
        assert!(route.accept(&read, true, false).is_err());
        assert!(route.accept(&chunk, false, false).is_err());
        assert!(route
            .accept(&frame(1, Union::End(String::new())), true, false)
            .is_err());
        assert_eq!(route.finish(), Some(1));
        assert_eq!(route.accept(&chunk, false, false), Ok(false));
    }
}
