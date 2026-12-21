mod failure;
mod receive;
pub(crate) mod route;
mod send;
#[cfg(feature = "flutter")]
mod desktop;
#[cfg(all(feature = "flutter", target_os = "linux"))]
mod linux_target;
#[cfg(all(test, feature = "flutter"))]
mod ipc_tests;
#[cfg(feature = "flutter")]
pub(crate) use desktop::{cancel, Action};

pub(crate) const TARGET_UNAVAILABLE: &str = "target_unavailable";

#[cfg(all(feature = "flutter", target_os = "linux"))]
pub(crate) fn supports_placement() -> bool {
    // An XWayland root may point to an obscured X11 window, not the visible target.
    crate::platform::linux::is_x11()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var("XDG_SESSION_TYPE").map_or(true, |s| s == "x11")
}

#[cfg(all(feature = "flutter", target_os = "linux"))]
pub(crate) async fn destination(x: i32, y: i32) -> Option<String> {
    use hbb_common::{log, tokio::task};

    if !supports_placement() {
        return None;
    }
    match task::spawn_blocking(move || linux_target::resolve(x, y)).await {
        Ok(Ok(path)) => path.into_os_string().into_string().ok(),
        Ok(Err(_)) => {
            log::trace!("File manager declined drop");
            None
        }
        Err(_) => {
            log::trace!("Drop destination worker stopped");
            None
        }
    }
}

use base::{
    file_drag::validate_entries,
    message_proto::{file_drag::Union, FileDrag, FileDragBegin, FileDragEntry},
};
use failure::Failure;
use receive::Receiver;
#[cfg(target_os = "linux")]
pub(crate) use send::{pin, pin_folder};
use send::Sender;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Output {
    pub(crate) frame: Option<FileDrag>,
    pub(crate) event: Option<Vec<(&'static str, String)>>,
}

impl Output {
    // This is a local refusal, not a terminal event for the in-flight offer.
    pub(crate) fn busy() -> Self {
        Self {
            frame: None,
            event: Some(vec![("state", "busy".into()), ("offer", "0".into())]),
        }
    }
}

fn frame(offer_id: u64, message: Union) -> FileDrag {
    FileDrag {
        offer_id,
        union: Some(message),
        ..Default::default()
    }
}

enum Step {
    Sending(Sender),
    Offered { entries: Arc<[FileDragEntry]>, placement: bool },
    Receiving(Receiver),
}

#[derive(Default)]
pub(crate) struct Transfer {
    offer: u64,
    step: Option<Step>,
    summary: Vec<(&'static str, String)>,
    transferred: u128,
    last_progress: Option<Instant>,
    started: Option<Instant>,
    sending: bool,
}

// A separate throttle per call site keeps an offer from hiding its own outcome.
macro_rules! drop_stage {
    ($this:expr, $stage:expr) => {
        hbb_common::throttled_log!(Duration::from_secs(2), info,
            "Session drop operation={} direction={} stage={} elapsed_ms={}",
            $this.offer, $this.direction(), $stage, $this.elapsed_ms())
    };
}

impl Transfer {
    fn direction(&self) -> &'static str {
        if self.sending { "send" } else { "receive" }
    }

    fn elapsed_ms(&self) -> u128 {
        self.started.map_or(0, |start| start.elapsed().as_millis())
    }

    fn summarize(&mut self, entries: &[FileDragEntry]) {
        let bytes: u128 = entries.iter().map(|entry| u128::from(entry.size)).sum();
        self.summary = vec![
            ("count", entries.len().to_string()),
            ("bytes", bytes.to_string()),
            ("file", entries[0].name.clone()),
        ];
    }

    fn event(&self, state: &'static str, message: Option<Union>) -> Output {
        let mut event = self.summary.clone();
        event.push(("offer", self.offer.to_string()));
        event.push(("state", state.into()));
        if state == "progress" {
            event.push(("transferred", self.transferred.to_string()));
        }
        Output {
            frame: message.map(|m| frame(self.offer, m)),
            event: Some(event),
        }
    }

    fn progress(&mut self, message: Union) -> Output {
        if self
            .last_progress
            .is_some_and(|last| last.elapsed() < Duration::from_millis(200))
        {
            return Output {
                frame: Some(frame(self.offer, message)),
                event: None,
            };
        }
        self.last_progress = Some(Instant::now());
        self.event("progress", Some(message))
    }

    fn stop(&mut self, state: &'static str, message: Option<Union>) -> Output {
        drop_stage!(self, state);
        std::mem::take(self).event(state, message)
    }

    fn failed(&mut self, state: &'static str, failure: Failure, message: Option<Union>) -> Output {
        hbb_common::throttled_log!(Duration::from_secs(2), warn,
            "Session drop operation={} direction={} stage={} state={state} reason={} os={:?} elapsed_ms={}",
            self.offer, self.direction(), failure.stage, failure.reason, failure.code, self.elapsed_ms());
        let mut output = if state == "save_retry" {
            self.event(state, None)
        } else {
            self.stop(state, message)
        };
        if let Some(event) = &mut output.event {
            event.push(("stage", failure.stage.into()));
            event.push(("reason", failure.reason.into()));
        }
        output
    }

    fn fail_transfer(&mut self, failure: Failure) -> Output {
        if failure.stage == "protocol" {
            return self.failed("error", failure, Some(Union::Cancel(true)));
        }
        let state = if self.sending { "source_error" } else { "save_error" };
        let end = Union::End(failure.end(state));
        self.failed(state, failure, Some(end))
    }

    pub(crate) fn cancel(&mut self) -> Output {
        self.interrupt("cancelled")
    }

    pub(crate) fn interrupt(&mut self, state: &'static str) -> Output {
        if self.offer == 0 {
            return Output::default();
        }
        self.stop(state, Some(Union::Cancel(true)))
    }

    #[cfg(all(feature = "flutter", any(target_os = "linux", test)))]
    pub(crate) fn reject_target(&mut self, id: u64) -> Output {
        if id != self.offer || !matches!(self.step, Some(Step::Offered { .. })) {
            return Output::default();
        }
        self.stop(
            TARGET_UNAVAILABLE,
            Some(Union::End(TARGET_UNAVAILABLE.into())),
        )
    }

    pub(crate) fn local(&mut self, action: &str, offer: u64, paths: Vec<String>) -> Output {
        if self.offer != offer {
            if action == "send" && offer == 0 {
                return Output::busy();
            }
            return Output::default();
        }
        match action {
            "send" if offer == 0 => self.begin(paths, hbb_common::rand::random::<u64>().max(1), 0),
            "cancel" | "reject" => self.cancel(),
            "accept" | "save" if offer != 0 => {
                let (Some(Step::Offered { entries, placement }), [folder]) =
                    (&self.step, paths.as_slice()) else {
                    return Output::default();
                };
                let direct = action == "save";
                // Only a picker can retry, and only until the first read is issued.
                // A Linux placement has no picker and must finish with a peer reply.
                let retry = direct && !*placement;
                drop_stage!(self, "target");
                match Receiver::start(Path::new(folder), Arc::clone(entries), direct, offer) {
                    Ok(receiver) => self.receive(receiver, true),
                    Err(error) if retry && error.stage != "protocol" && error.reason != "resource" => {
                        self.failed("save_retry", error, None)
                    }
                    Err(error) => self.fail_transfer(error),
                }
            }
            _ => Output::default(),
        }
    }

    fn begin(&mut self, paths: Vec<String>, id: u64, gesture: u64) -> Output {
        if self.offer != 0 || id == 0 {
            return Output::default();
        }
        self.offer = id;
        self.sending = true;
        self.started = Some(Instant::now());
        drop_stage!(self, "open");
        let mut begin = FileDragBegin { gesture, ..Default::default() };
        let (sender, entries) = match Sender::new(paths) {
            Ok(result) => result,
            Err(error) => {
                // CM-to-server only. The server consumes this grant before
                // reporting the error; empty offers cannot enter the route.
                let failure = (gesture != 0).then_some(Union::Begin(begin));
                return self.failed("source_error", error.at("open"), failure);
            }
        };
        self.summarize(&entries);
        self.step = Some(Step::Sending(sender));
        drop_stage!(self, "sending");
        begin.entries = entries;
        self.event("sending", Some(Union::Begin(begin)))
    }

    pub(crate) fn peer(&mut self, incoming: FileDrag) -> Output {
        let id = incoming.offer_id;
        if id == 0 {
            return Output::default();
        }
        if id != self.offer {
            if matches!(incoming.union, Some(Union::Cancel(_))) {
                return Output::default();
            }
            if let (0, Some(Union::Begin(begin))) = (self.offer, incoming.union) {
                if begin.x == 0 && begin.y == 0 && begin.gesture == 0
                    && !begin.locally_selected && validate_entries(&begin.entries).is_ok()
                {
                    self.offer = id;
                    self.started = Some(Instant::now());
                    self.summarize(&begin.entries);
                    self.step = Some(Step::Offered {
                        entries: begin.entries.into(),
                        placement: begin.destination.is_some(),
                    });
                    drop_stage!(self, "offer");
                    return self.event("offer", None);
                }
            }
            // A stale frame must not tear down a newer local selection.
            return Output {
                frame: Some(frame(id, Union::Cancel(true))),
                event: None,
            };
        }
        match (self.step.take(), incoming.union) {
            (_, Some(Union::Cancel(true))) => return self.stop("cancelled", None),
            (Some(Step::Sending(_)), Some(Union::End(end))) if end == TARGET_UNAVAILABLE => {
                return self.stop(TARGET_UNAVAILABLE, None);
            }
            (Some(Step::Sending(_) | Step::Receiving(_)), Some(Union::End(end))) if !end.is_empty() => {
                if let Some((state, failure)) = Failure::from_end(&end, !self.sending) {
                    return self.failed(state, failure, None);
                }
            }
            (Some(Step::Sending(mut sender)), Some(Union::Read(read))) => {
                let chunk = match sender.read(read) {
                    Ok(chunk) => chunk,
                    Err(error) => return self.fail_transfer(error),
                };
                if self.transferred == 0 {
                    drop_stage!(self, "read");
                }
                self.transferred += chunk.data.len() as u128;
                self.step = Some(Step::Sending(sender));
                return self.progress(Union::Chunk(chunk));
            }
            (Some(Step::Sending(sender)), Some(Union::End(end)))
                if sender.complete() && end.is_empty() =>
            {
                return self.stop("done", None);
            }
            (Some(Step::Receiving(mut receiver)), Some(Union::Chunk(chunk))) => {
                let len = chunk.data.len();
                if let Err(error) = receiver.write(chunk) {
                    return self.fail_transfer(error);
                }
                if self.transferred == 0 {
                    drop_stage!(self, "write");
                }
                self.transferred += len as u128;
                return self.receive(receiver, false);
            }
            _ => {}
        }
        self.fail_transfer(Failure::new("protocol", "invalid"))
    }

    fn receive(&mut self, receiver: Receiver, start: bool) -> Output {
        if let Some(read) = receiver.next_read() {
            self.step = Some(Step::Receiving(receiver));
            return if start {
                drop_stage!(self, "create");
                self.event("receiving", Some(Union::Read(read)))
            } else {
                self.progress(Union::Read(read))
            };
        }
        drop_stage!(self, "sync");
        let folder = match receiver.finish() {
            Ok(folder) => folder,
            Err(error) => return self.fail_transfer(error),
        };
        drop_stage!(self, "verify");
        self.summary
            .push(("folder", folder.to_string_lossy().into_owned()));
        self.stop("done", Some(Union::End(String::new())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::{file_drag::MAX_READ, message_proto::FileDragRead};
    use std::{fs, path::PathBuf};

    fn fixture() -> PathBuf {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(dir.join("source")).unwrap();
        fs::create_dir(dir.join("destination")).unwrap();
        dir
    }

    fn value<'a>(output: &'a Output, key: &str) -> &'a str {
        &output
            .event
            .as_ref()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == key)
            .unwrap()
            .1
    }

    #[test]
    fn retry_before_first_read_preserves_offer_and_checks_saved_tree() {
        use sha2::{Digest, Sha256};

        let dir = fixture();
        let source = dir.join("source");
        let destination = dir.join("destination");
        let deep = Path::new("资料").join("一").join("二").join("三").join("四");
        fs::create_dir_all(source.join(&deep).join("空目录")).unwrap();
        fs::write(source.join("空文件"), b"").unwrap();
        let bytes: Vec<_> = (0..(9 * MAX_READ + 123)).map(|n| (n % 251) as u8).collect();
        fs::write(source.join(&deep).join("照片.bin"), &bytes).unwrap();
        fs::write(destination.join("source"), b"local").unwrap();
        let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
        let begin = sender.local("send", 0, vec![source.to_str().unwrap().into()]).frame.unwrap();
        let id = begin.offer_id;
        receiver.peer(begin);
        let failure = receiver.local("save", id, vec![destination.join("source").to_str().unwrap().into()]);
        assert_eq!(value(&failure, "state"), "save_retry");
        assert_eq!(value(&failure, "stage"), "target");
        assert_eq!(value(&failure, "reason"), "unsupported");
        assert_eq!(value(&failure, "offer"), id.to_string());
        assert!(failure.frame.is_none());
        let mut response = receiver.local("save", id, vec![destination.to_str().unwrap().into()]);
        assert_eq!(value(&response, "state"), "receiving");
        assert!(receiver.local("save", id, vec![destination.to_str().unwrap().into()]).frame.is_none());
        for _ in 0..10 {
            let data = sender.peer(response.frame.unwrap());
            response = receiver.peer(data.frame.unwrap());
        }
        assert_eq!(value(&response, "state"), "done");
        assert_eq!(value(&sender.peer(response.frame.unwrap()), "state"), "done");
        assert_eq!(fs::read(destination.join("source")).unwrap(), b"local");
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
        let saved = destination.join("source (1)");
        assert!(saved.join(&deep).join("空目录").is_dir());
        assert_eq!(fs::metadata(saved.join("空文件")).unwrap().len(), 0);
        let data = fs::read(saved.join(deep).join("照片.bin")).unwrap();
        assert_eq!(data.len(), bytes.len());
        assert_eq!(Sha256::digest(data), Sha256::digest(bytes));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_conflict_is_busy_and_retry_keeps_write_pin_until_cancel() {
        use std::os::windows::fs::OpenOptionsExt;
        use winapi::um::{winbase::FILE_FLAG_BACKUP_SEMANTICS, winnt::FILE_ADD_FILE};

        let dir = fixture();
        let source = dir.join("source").join("文档.txt");
        let target = dir.join("destination");
        fs::write(&source, b"text").unwrap();
        let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
        let paths = vec![source.to_str().unwrap().to_owned()];
        let lock = fs::OpenOptions::new().write(true).share_mode(0).open(&source).unwrap();
        let failed = sender.local("send", 0, paths.clone());
        assert_eq!(value(&failed, "state"), "source_error");
        assert_eq!(value(&failed, "stage"), "open");
        assert_eq!(value(&failed, "reason"), "busy");
        assert!(failed.frame.is_none());
        drop(lock);
        let begin = sender.local("send", 0, paths).frame.unwrap();
        let id = begin.offer_id;
        receiver.peer(begin);
        let lock = fs::OpenOptions::new().access_mode(FILE_ADD_FILE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(&target).unwrap();
        let paths = vec![target.to_str().unwrap().to_owned()];
        let failed = receiver.local("save", id, paths.clone());
        assert_eq!(value(&failed, "state"), "save_retry");
        assert_eq!(value(&failed, "reason"), "busy");
        assert!(failed.frame.is_none());
        drop(lock);
        let read = receiver.local("save", id, paths);
        assert_eq!(value(&read, "state"), "receiving");
        let partial = target.join("文档.txt");
        assert!(fs::rename(&partial, target.join("replacement")).is_err());
        assert!(fs::rename(&target, dir.join("moved")).is_err());
        assert_eq!(value(&receiver.interrupt("permission_revoked"), "state"), "permission_revoked");
        assert!(!partial.exists());
        sender.cancel();
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn truncated_source_reaches_receiver_as_read_failure_and_removes_partial() {
        let dir = fixture();
        let source = dir.join("source/data");
        let destination = dir.join("destination");
        fs::write(&source, vec![1; MAX_READ as usize + 1]).unwrap();
        let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
        let begin = sender.local("send", 0, vec![source.to_str().unwrap().into()]).frame.unwrap();
        let id = begin.offer_id;
        let mut route = route::Route::default();
        assert_eq!(route.accept(&begin, false, false), Ok(true));
        receiver.peer(begin);
        let first = receiver.local("save", id, vec![destination.to_str().unwrap().into()]).frame.unwrap();
        assert_eq!(route.accept(&first, true, false), Ok(true));
        let data = sender.peer(first).frame.unwrap();
        assert_eq!(route.accept(&data, false, false), Ok(true));
        let next = receiver.peer(data).frame.unwrap();
        assert_eq!(route.accept(&next, true, false), Ok(true));
        fs::write(&source, b"").unwrap();
        let error = sender.peer(next);
        assert_eq!(value(&error, "state"), "source_error");
        let end = error.frame.unwrap();
        assert_eq!(route.accept(&end, false, false), Ok(true));
        let failed = receiver.peer(end);
        assert_eq!(value(&failed, "state"), "source_error");
        assert_eq!(value(&failed, "stage"), "read");
        assert!(failed.frame.is_none());
        assert!(!destination.join("data").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_reports_progress_and_writes_directly_into_the_destination() {
        let dir = fixture();
        let source = dir.join("source/photo");
        let destination = dir.join("destination");
        let bytes = vec![81; MAX_READ as usize + 17];
        fs::write(&source, &bytes).unwrap();
        let (mut a, mut b) = (Transfer::default(), Transfer::default());
        for cancel in [true, false] {
            let begin = a
                .local("send", 0, vec![source.to_str().unwrap().into()])
                .frame
                .unwrap();
            let id = begin.offer_id;
            b.peer(begin);
            let start = b.local("save", id, vec![destination.to_str().unwrap().into()]);
            assert_eq!(value(&start, "state"), "receiving");
            let mut chunk = a.peer(start.frame.unwrap());
            let next = b.peer(chunk.frame.take().unwrap());
            for output in [&chunk, &next] {
                assert_eq!(value(output, "state"), "progress");
                assert_eq!(value(output, "offer"), id.to_string());
                assert_eq!(value(output, "bytes"), bytes.len().to_string());
                assert_eq!(value(output, "transferred"), MAX_READ.to_string());
            }
            if cancel {
                let stop = b.local("cancel", id, vec![]);
                assert_eq!(value(&a.peer(stop.frame.unwrap()), "state"), "cancelled");
                assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
                continue;
            }
            let last = a.peer(next.frame.unwrap());
            let done = b.peer(last.frame.unwrap());
            assert_eq!(value(&done, "state"), "done");
            assert_eq!(Path::new(value(&done, "folder")), destination.as_path());
            assert_eq!(fs::read(destination.join("photo")).unwrap(), bytes);
            assert_eq!(value(&a.peer(done.frame.unwrap()), "state"), "done");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn endpoints_copy_only_the_committed_selection_after_accept() {
        let dir = fixture();
        let source = dir.join("source");
        let destination = dir.join("destination");
        let bytes = vec![81; MAX_READ as usize + 17];
        fs::write(source.join("photo"), &bytes).unwrap();
        fs::write(source.join("zero"), b"").unwrap();
        let (mut a, mut b) = (Transfer::default(), Transfer::default());
        let send = a.local("send", 0, vec![source.to_str().unwrap().into()]);
        assert_eq!(value(&send, "state"), "sending");
        let begin = send.frame.unwrap();
        let id = begin.offer_id;
        assert_ne!(id, 0);
        let offer = b.peer(begin);
        assert!(offer.frame.is_none());
        assert_eq!(value(&offer, "state"), "offer");
        assert_eq!(value(&offer, "file"), "source");
        assert_eq!(value(&offer, "count"), "3");
        assert_eq!(value(&offer, "bytes"), bytes.len().to_string());
        // A second picker may finish at either end before the first transfer
        // completes. Neither endpoint may replace it or send a cancellation.
        for endpoint in [&mut a, &mut b] {
            let refused = endpoint.local("send", 0, vec![source.to_str().unwrap().into()]);
            assert_eq!(value(&refused, "state"), "busy");
            assert_eq!(value(&refused, "offer"), "0");
            assert!(refused.frame.is_none());
            assert_eq!(endpoint.offer, id);
        }
        assert!(b.local("cancel", id ^ 1, vec![]).frame.is_none());
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
        #[cfg(target_os = "linux")]
        {
            fs::rename(source.join("photo"), dir.join("original")).unwrap();
            fs::write(source.join("photo"), vec![9; bytes.len()]).unwrap();
        }
        let mut response = b.local("accept", id, vec![destination.to_str().unwrap().into()]);
        assert_eq!(value(&response, "state"), "receiving");
        for _ in 0..2 {
            let chunk = a.peer(response.frame.unwrap());
            response = b.peer(chunk.frame.unwrap());
        }
        assert_eq!(value(&response, "state"), "done");
        let saved = Path::new(value(&response, "folder"));
        assert_eq!(saved.parent(), Some(destination.as_path()));
        assert_eq!(fs::read(saved.join("source/photo")).unwrap(), bytes);
        assert!(fs::read(saved.join("source/zero")).unwrap().is_empty());
        assert_eq!(value(&a.peer(response.frame.unwrap()), "state"), "done");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "flutter")]
    #[tokio::test]
    async fn unsupported_location_ends_the_drop_without_a_read_or_user_cancellation() {
        let dir = fixture();
        let file = dir.join("source/data");
        fs::write(&file, b"test").unwrap();
        let mut route = route::Route::default();
        let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
        let send = Action::Place(10, 20, vec![file.to_str().unwrap().into()]);
        let begin = sender.process(send).await.unwrap().frame.unwrap();
        let id = begin.offer_id;
        assert_eq!(route.accept(&begin, true, true), Ok(true));
        assert!(receiver.peer(begin).frame.is_none());
        assert!(receiver.reject_target(id ^ 1).frame.is_none());
        let failure = receiver.reject_target(id).frame.unwrap();
        assert!(route.accept(&failure, true, true).is_err());
        assert_eq!(route.accept(&failure, false, true), Ok(true));
        let result = sender.peer(failure);
        assert_eq!(value(&result, "state"), "target_unavailable");
        assert!(result.frame.is_none());
        assert!(route.active().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejection_then_empty_only_offer_needs_no_reads() {
        let dir = fixture();
        let paths = vec![dir.join("source").to_str().unwrap().to_owned()];
        let (mut a, mut b) = (Transfer::default(), Transfer::default());
        let begin = a.local("send", 0, paths.clone()).frame.unwrap();
        let id = begin.offer_id;
        b.peer(begin);
        let reject = b.local("reject", id, vec![]);
        assert_eq!(value(&a.peer(reject.frame.unwrap()), "state"), "cancelled");
        let begin = a.local("send", 0, paths).frame.unwrap();
        let id = begin.offer_id;
        b.peer(begin);
        let done = b.local(
            "accept",
            id,
            vec![dir.join("destination").to_str().unwrap().into()],
        );
        assert!(Path::new(value(&done, "folder")).join("source").is_dir());
        assert_eq!(value(&a.peer(done.frame.unwrap()), "state"), "done");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsolicited_and_out_of_order_reads_never_release_data() {
        let dir = fixture();
        let file = dir.join("source/private");
        fs::write(&file, b"abc").unwrap();
        let mut a = Transfer::default();
        let request = |id, offset| {
            frame(
                id,
                Union::Read(FileDragRead {
                    request_id: 1,
                    offset,
                    length: 3,
                    ..Default::default()
                }),
            )
        };
        assert!(matches!(
            a.peer(request(12, 0)).frame.unwrap().union,
            Some(Union::Cancel(true))
        ));
        #[cfg(target_os = "linux")]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(a
                .local("send", 0, vec![link.to_str().unwrap().into()])
                .frame
                .is_none());
        }
        let begin = a
            .local("send", 0, vec![file.to_str().unwrap().into()])
            .frame
            .unwrap();
        let id = begin.offer_id;
        for offset in [1, 0] {
            assert!(matches!(
                a.peer(request(id, offset)).frame.unwrap().union,
                Some(Union::Cancel(true))
            ));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
