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
        Ok(Err(err)) => {
            log::trace!("File manager declined drop: {err}");
            None
        }
        Err(err) => {
            log::trace!("Drop destination worker stopped: {err}");
            None
        }
    }
}

use base::{
    file_drag::validate_entries,
    message_proto::{file_drag::Union, FileDrag, FileDragBegin, FileDragEntry},
};
use receive::Receiver;
#[cfg(target_os = "linux")]
pub(crate) use send::{pin, pin_folder};
use send::Sender;
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Output {
    pub(crate) frame: Option<FileDrag>,
    pub(crate) event: Option<Vec<(&'static str, String)>>,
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
    Offered(Vec<FileDragEntry>),
    Receiving(Receiver),
}

#[derive(Default)]
pub(crate) struct Transfer {
    offer: u64,
    step: Option<Step>,
    summary: Vec<(&'static str, String)>,
    transferred: u128,
    last_progress: Option<Instant>,
}

impl Transfer {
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
        std::mem::take(self).event(state, message)
    }

    pub(crate) fn cancel(&mut self) -> Output {
        if self.offer == 0 {
            return Output::default();
        }
        self.stop("cancelled", Some(Union::Cancel(true)))
    }

    #[cfg(all(feature = "flutter", any(target_os = "linux", test)))]
    pub(crate) fn reject_target(&mut self, id: u64) -> Output {
        if id != self.offer || !matches!(self.step, Some(Step::Offered(_))) {
            return Output::default();
        }
        self.stop(
            TARGET_UNAVAILABLE,
            Some(Union::End(TARGET_UNAVAILABLE.into())),
        )
    }

    pub(crate) fn local(&mut self, action: &str, offer: u64, paths: Vec<String>) -> Output {
        if self.offer != offer {
            return Output::default();
        }
        match action {
            "send" if offer == 0 => {
                self.offer = hbb_common::rand::random::<u64>().max(1);
                let Ok((sender, entries)) = Sender::new(paths) else {
                    return self.stop("error", None);
                };
                self.summarize(&entries);
                self.step = Some(Step::Sending(sender));
                self.event(
                    "sending",
                    Some(Union::Begin(FileDragBegin {
                        entries,
                        ..Default::default()
                    })),
                )
            }
            "cancel" | "reject" => self.cancel(),
            "accept" | "save" if offer != 0 => {
                if let (Some(Step::Offered(entries)), [folder]) =
                    (self.step.take(), paths.as_slice())
                {
                    let parent = Path::new(folder);
                    if action == "save" {
                        if let Ok(receiver) = Receiver::direct(parent, entries) {
                            return self.receive(receiver, true);
                        }
                    } else if let Ok(_guards) = send::pin_folder(parent) {
                        if let Ok(receiver) = Receiver::new(parent, entries) {
                            return self.receive(receiver, true);
                        }
                    }
                }
                self.stop("error", Some(Union::Cancel(true)))
            }
            _ => Output::default(),
        }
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
                if begin.x == 0 && begin.y == 0 && validate_entries(&begin.entries).is_ok() {
                    self.offer = id;
                    self.summarize(&begin.entries);
                    self.step = Some(Step::Offered(begin.entries));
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
            (Some(Step::Sending(mut sender)), Some(Union::Read(read))) => {
                if let Ok(chunk) = sender.read(read) {
                    self.transferred += chunk.data.len() as u128;
                    self.step = Some(Step::Sending(sender));
                    return self.progress(Union::Chunk(chunk));
                }
            }
            (Some(Step::Sending(sender)), Some(Union::End(end)))
                if sender.complete() && end.is_empty() =>
            {
                return self.stop("done", None);
            }
            (Some(Step::Receiving(mut receiver)), Some(Union::Chunk(chunk))) => {
                let len = chunk.data.len();
                if receiver.write(chunk).is_ok() {
                    self.transferred += len as u128;
                    return self.receive(receiver, false);
                }
            }
            _ => {}
        }
        self.stop("error", Some(Union::Cancel(true)))
    }

    fn receive(&mut self, receiver: Receiver, start: bool) -> Output {
        if let Some(read) = receiver.next_read() {
            self.step = Some(Step::Receiving(receiver));
            return if start {
                self.event("receiving", Some(Union::Read(read)))
            } else {
                self.progress(Union::Read(read))
            };
        }
        let Ok(folder) = receiver.finish() else {
            return self.stop("error", Some(Union::Cancel(true)));
        };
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
