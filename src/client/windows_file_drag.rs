use base::{
    file_drag::{validate_component, validate_entries, MAX_ENTRIES, MAX_NAME_BYTES, MAX_READ},
    message_proto::{FileDragEntry, FileDragRead},
};
use std::{
    fs::{self, File},
    path::{Component, Path},
    sync::atomic::{AtomicBool, Ordering},
};

pub struct Source {
    pub(super) entries: Vec<FileDragEntry>,
    files: Vec<Option<File>>,
}

impl Source {
    pub(super) fn collect(
        paths: Vec<String>,
        cancelled: &AtomicBool,
    ) -> Result<Self, &'static str> {
        if paths.is_empty() || paths.len() > MAX_ENTRIES {
            return Err("Invalid number of selected items");
        }
        let mut source = Self {
            entries: Vec::new(),
            files: Vec::new(),
        };
        let mut name_bytes = 0;
        for path in &paths {
            let path = Path::new(path);
            if !path.is_absolute() {
                return Err("Expected an absolute selection");
            }
            for part in path.components() {
                match part {
                    Component::Normal(name) => {
                        validate_component(name.to_str().ok_or("Invalid Unicode file name")?)?
                    }
                    Component::RootDir => (),
                    #[cfg(windows)]
                    Component::Prefix(p) => {
                        use std::path::Prefix::*;
                        match p.kind() {
                            Disk(_) | VerbatimDisk(_) => (),
                            UNC(server, share) | VerbatimUNC(server, share) => {
                                validate_component(server.to_str().ok_or("Invalid UNC server")?)?;
                                let share = share.to_str().ok_or("Invalid UNC share")?;
                                validate_component(share)?;
                                if share.eq_ignore_ascii_case("pipe")
                                    || share.eq_ignore_ascii_case("mailslot")
                                {
                                    return Err("Not a file share");
                                }
                            }
                            _ => return Err("Not a file system path"),
                        }
                    }
                    _ => return Err("Invalid selection path"),
                }
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Missing selected file name")?;
            // Pin each ancestor from the volume root down before opening by path. A
            // renamed ancestor or an inserted junction must not redirect read_dir/open.
            let ancestors: Vec<_> = path.ancestors().skip(1).collect();
            let mut guards = Vec::with_capacity(ancestors.len());
            for parent in ancestors.into_iter().rev() {
                if cancelled.load(Ordering::Acquire) {
                    return Err("Cancelled");
                }
                let (file, meta) = open_item(parent)?;
                if !meta.is_dir() {
                    return Err("Expected an ordinary directory");
                }
                guards.push(file);
            }
            source.visit(path, name.to_owned(), &mut name_bytes, cancelled)?;
        }
        validate_entries(&source.entries)?;
        Ok(source)
    }

    fn visit(
        &mut self,
        path: &Path,
        name: String,
        name_bytes: &mut usize,
        cancelled: &AtomicBool,
    ) -> Result<(), &'static str> {
        if cancelled.load(Ordering::Acquire) {
            return Err("Cancelled");
        }
        if self.entries.len() >= MAX_ENTRIES
            || name.len() > MAX_NAME_BYTES - *name_bytes
            || name.encode_utf16().count() >= 260
        {
            return Err("Selection exceeds file drag limits");
        }
        *name_bytes += name.len();
        let (file, meta) = open_item(path)?;
        let directory = meta.is_dir();
        self.entries.push(FileDragEntry {
            name: name.clone(),
            directory,
            size: if directory { 0 } else { meta.len() },
            ..Default::default()
        });
        if directory {
            self.files.push(None);
            for child in fs::read_dir(path).map_err(|_| "Cannot list selected directory")? {
                let child = child.map_err(|_| "Cannot list selected directory")?;
                let leaf = child.file_name();
                let leaf = leaf.to_str().ok_or("Invalid Unicode file name")?;
                validate_component(leaf)?;
                self.visit(
                    &child.path(),
                    format!("{name}\\{leaf}"),
                    name_bytes,
                    cancelled,
                )?;
            }
            drop(file);
        } else {
            self.files.push(Some(file));
        }
        Ok(())
    }

    pub(super) fn read(&self, req: &FileDragRead) -> Result<Vec<u8>, &'static str> {
        let i = req.index as usize;
        let file = self
            .files
            .get(i)
            .and_then(Option::as_ref)
            .ok_or("Not a selected file")?;
        if req.length == 0
            || req.length > MAX_READ
            || req
                .offset
                .checked_add(u64::from(req.length))
                .map_or(true, |end| end > self.entries[i].size)
        {
            return Err("Invalid file read range");
        }
        let mut bytes = vec![0; req.length as usize];
        let mut done = 0;
        while done < bytes.len() {
            let at = req.offset + done as u64;
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_read(file, &mut bytes[done..], at);
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::read_at(file, &mut bytes[done..], at);
            let n = n.map_err(|_| "Cannot read the selected file")?;
            if n == 0 {
                return Err("Selected file ended unexpectedly");
            }
            done += n;
        }
        Ok(bytes)
    }
}

fn open_item(path: &Path) -> Result<(File, fs::Metadata), &'static str> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use winapi::um::{
            winbase::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
            winnt::FILE_SHARE_READ,
        };
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(all(test, not(windows)))]
    if fs::symlink_metadata(path)
        .map_err(|_| "Cannot inspect selected file")?
        .is_symlink()
    {
        return Err("Linked files cannot be dragged");
    }
    let file = options
        .open(path)
        .map_err(|_| "Cannot open selected path for copying")?;
    let meta = file
        .metadata()
        .map_err(|_| "Cannot inspect selected file")?;
    #[cfg(windows)]
    if std::os::windows::fs::MetadataExt::file_attributes(&meta)
        & winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err("Reparse points cannot be dragged");
    }
    if !meta.is_file() && !meta.is_dir() {
        return Err("Not a regular file or directory");
    }
    Ok((file, meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, time::SystemTime};

    fn fixture(test: &str) -> PathBuf {
        let temp = std::env::temp_dir();
        #[cfg(unix)]
        let temp = temp.canonicalize().unwrap();
        let dir = temp.join(format!(
            "rustdesk-drag-{test}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn selected_tree_and_pinned_file_ranges() {
        let dir = fixture("ranges");
        let root = dir.join("工作");
        fs::create_dir_all(root.join("empty")).unwrap();
        let selected = root.join("résumé.txt");
        fs::write(&selected, b"selected").unwrap();
        fs::write(dir.join("other.txt"), b"unselected").unwrap();
        let source =
            Source::collect(vec![root.to_str().unwrap().into()], &AtomicBool::new(false)).unwrap();
        assert_eq!(source.entries.len(), 3);
        assert_eq!(source.entries[0].name, "工作");
        assert!(source
            .entries
            .iter()
            .any(|e| e.directory && e.name == "工作\\empty"));
        let i = source
            .entries
            .iter()
            .position(|e| !e.directory && e.name == "工作\\résumé.txt" && e.size == 8)
            .unwrap() as u32;
        // Windows denies replacement while offered. POSIX permits replacement,
        // so exercise the read after renaming a different object over the path.
        #[cfg(windows)]
        assert!(fs::rename(&selected, root.join("moved")).is_err());
        #[cfg(unix)]
        fs::rename(dir.join("other.txt"), &selected).unwrap();
        let req = FileDragRead {
            index: i,
            offset: 2,
            length: 4,
            ..Default::default()
        };
        assert_eq!(source.read(&req).unwrap(), b"lect");
        for (index, offset, length) in [
            (0, 0, 1),
            (3, 0, 1),
            (i, 8, 1),
            (i, u64::MAX, 2),
            (i, 0, MAX_READ + 1),
        ] {
            assert!(source
                .read(&FileDragRead {
                    index,
                    offset,
                    length,
                    ..Default::default()
                })
                .is_err());
        }
        drop(source);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_linked_directories_including_descendants() {
        let dir = fixture("links");
        let root = dir.join("selection");
        fs::create_dir(&root).unwrap();
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("private"), b"outside").unwrap();
        let link = root.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J", "selection\\link", "outside"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success());
        for path in [&root, &link, &link.join("private")] {
            assert!(
                Source::collect(vec![path.to_str().unwrap().into()], &AtomicBool::new(false))
                    .is_err()
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(all(windows, test))]
mod qa_reverse {
    const LINE_BASE: u32 = line!() - 3;

    use super::MAX_READ;
    use crate::{
        ipc,
        platform::windows as win,
        session_drop::{route::Route, Action, Output, Transfer},
        ui_cm_interface::qa_reverse_cm,
    };
    use base::message_proto::{file_drag::Union, FileDrag};
    use hbb_common::tokio::{
        self,
        io::{AsyncRead, AsyncWrite},
        time::{sleep, timeout},
    };
    use std::{
        env,
        fs::{self, File},
        io::Write,
        os::windows::{
            fs::{FileExt, MetadataExt},
            io::AsRawHandle,
        },
        path::{Path, PathBuf},
        process::{self, Child, Command, Stdio},
        sync::OnceLock,
        time::Duration,
    };
    use uuid::Uuid;
    use winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT;
    use windows::Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::{Pipes::GetNamedPipeClientProcessId, Threading::WaitForSingleObject},
    };

    const TEST: &str = "client::windows_file_drag::qa_reverse::cm_reverse_and_revoke";
    const CM_OK: &str = "CM_LOOP_OK verified_parent=1 login=1 ready=1 revoked=1 removed=1";
    const LEAF: &str = "résumé-样本.bin";
    const SIZE: u32 = 708172;
    const SENTINEL: &[u8] = b"leave this file intact";
    static RECORD: OnceLock<File> = OnceLock::new();

    fn record(offset: u64, value: i32) -> bool {
        RECORD
            .get()
            .is_some_and(|file| matches!(file.seek_write(&value.to_le_bytes(), offset), Ok(4)))
    }

    fn stage(value: i32) {
        assert!(record(0, value));
    }

    fn create(path: &Path) -> File {
        File::options()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap()
    }

    fn ordinary(path: &Path) -> u64 {
        let meta = fs::symlink_metadata(path).unwrap();
        assert!(meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
        meta.len()
    }

    fn only(dir: &Path) -> PathBuf {
        let mut files = fs::read_dir(dir).unwrap();
        let path = files.next().unwrap().unwrap().path();
        assert!(files.next().is_none());
        path
    }

    fn payload() -> Vec<u8> {
        assert!(SIZE > 2 * MAX_READ && SIZE < 3 * MAX_READ);
        let bytes: Vec<_> = (0..SIZE / 4).flat_map(u32::to_le_bytes).collect();
        assert_eq!(bytes.len(), SIZE as usize);
        bytes
    }

    async fn cm(dir: &Path, postfix: &str) {
        stage(17);
        let parent = env::var("RD_QA_PARENT").unwrap().parse::<u32>().unwrap();
        assert!(parent != 0 && parent != process::id());
        let mut incoming = ipc::new_listener(postfix).await.unwrap();
        drop(create(&dir.join(format!("ready-{}", process::id()))));
        stage(18);
        let raw = incoming.next().await.unwrap().unwrap();
        drop(incoming);
        stage(19);
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(HANDLE(raw.as_raw_handle()), &mut pid) }.unwrap();
        assert!(
            pid == parent
                && win::get_session_id_of_process(pid) == win::get_current_process_session_id()
        );
        let stream = ipc::Connection::new(raw);
        assert!(ipc::verified_drop_server(&stream));
        stage(20);
        let source = dir.join(LEAF);
        create(&source).write_all(&payload()).unwrap();
        assert_eq!(ordinary(&source), u64::from(SIZE));
        qa_reverse_cm::run(stream, &source, &dir.join("incoming")).await;
        stage(24);
        assert!(record(8, 3));
        stage(25);
        println!("{CM_OK}");
    }

    struct OwnedChild(Child);

    impl OwnedChild {
        async fn ready(&mut self, path: &Path) {
            while !path.try_exists().unwrap() {
                assert!(self.0.try_wait().unwrap().is_none());
                sleep(Duration::from_millis(20)).await;
            }
        }

        async fn exit(&mut self) {
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    assert!(status.code() == Some(0));
                    return;
                }
                sleep(Duration::from_millis(20)).await;
            }
        }
    }

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let handle = HANDLE(self.0.as_raw_handle());
            if unsafe { WaitForSingleObject(handle, 750) } != WAIT_OBJECT_0 {
                if self.0.kill().is_err()
                    || unsafe { WaitForSingleObject(handle, 1000) } != WAIT_OBJECT_0
                {
                    eprintln!("QA_CHILD_CLEANUP_FAILED");
                }
            } else if let Ok(Some(status)) = self.0.try_wait() {
                if let Some(code) = status.code().filter(|code| *code != 0) {
                    let _ = record(8, code);
                }
            }
        }
    }

    struct Link<T> {
        pipe: ipc::ConnectionTmpl<T>,
        route: Route,
    }

    impl<T: AsyncRead + AsyncWrite + Unpin> Link<T> {
        async fn send(&mut self, frame: FileDrag) {
            assert_eq!(self.route.accept(&frame, true, false), Ok(true));
            self.pipe.send_session_drop(frame).await.unwrap();
        }

        async fn receive(&mut self) -> FileDrag {
            assert!(matches!(
                self.pipe.next().await.unwrap(),
                Some(ipc::Data::SessionDropFrame { .. })
            ));
            let frame = self.pipe.next_session_drop().await.unwrap();
            assert_eq!(self.route.accept(&frame, false, false), Ok(true));
            frame
        }

        async fn signal(&mut self, text: String) {
            self.pipe
                .send(&ipc::Data::ChatMessage { text })
                .await
                .unwrap();
        }

        async fn expect_signal(&mut self, expected: &str) {
            assert!(matches!(
                self.pipe.next().await.unwrap(),
                Some(ipc::Data::ChatMessage { text }) if text == expected
            ));
        }
    }

    fn field<'a>(output: &'a Output, key: &str) -> &'a str {
        &output
            .event
            .as_ref()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == key)
            .unwrap()
            .1
    }

    async fn reverse<T: AsyncRead + AsyncWrite + Unpin>(
        link: &mut Link<T>,
        dest: &Path,
        pid: u32,
        bytes: &[u8],
    ) -> PathBuf {
        stage(10);
        let mut transfer = Transfer::default();
        let unchanged = fs::metadata(dest).unwrap().modified().unwrap();
        assert!(fs::read_dir(dest).unwrap().next().is_none());
        let begin = link.receive().await;
        let id = begin.offer_id;
        assert!(id != 0 && link.route.reverse() && link.route.active() == Some(id));
        let offer = transfer.process(Action::Incoming(begin)).await.unwrap();
        assert!(offer.frame.is_none() && field(&offer, "state") == "offer");
        assert_eq!(field(&offer, "file"), LEAF);
        assert_eq!(field(&offer, "count"), "1");
        assert_eq!(field(&offer, "bytes"), SIZE.to_string());
        link.expect_signal(&format!("offered:{pid}")).await;
        stage(11);
        assert!(fs::read_dir(dest).unwrap().next().is_none());
        assert_eq!(fs::metadata(dest).unwrap().modified().unwrap(), unchanged);
        let mut reply = transfer
            .process(Action::Accept(id, dest.to_str().unwrap().into()))
            .await
            .unwrap();
        assert_eq!(field(&reply, "state"), "receiving");
        stage(12);
        let mut offset = 0;
        for _ in 0..3 {
            let read = reply.frame.unwrap();
            assert!(matches!(read.union, Some(Union::Read(_))));
            link.send(read).await;
            let frame = link.receive().await;
            let Some(Union::Chunk(chunk)) = frame.union.as_ref() else {
                panic!("expected chunk");
            };
            let end = offset + chunk.data.len();
            assert!(chunk.data[..] == bytes[offset..end]);
            offset = end;
            reply = transfer.process(Action::Incoming(frame)).await.unwrap();
        }
        stage(13);
        assert!(offset == bytes.len() && field(&reply, "state") == "done");
        let saved = PathBuf::from(field(&reply, "folder"));
        assert!(saved == only(dest) && saved.parent() == Some(dest));
        let file = saved.join(LEAF);
        assert!(only(&saved) == file && ordinary(&file) == u64::from(SIZE));
        assert!(fs::read(&file).unwrap() == bytes);
        let end = reply.frame.unwrap();
        assert!(matches!(&end.union, Some(Union::End(reason)) if reason.is_empty()));
        link.send(end).await;
        assert!(link.route.active().is_none());
        file
    }

    async fn interrupt<T: AsyncRead + AsyncWrite + Unpin>(
        link: &mut Link<T>,
        source: &Path,
        incoming: &Path,
        bytes: &[u8],
    ) {
        stage(14);
        let sentinel = incoming.join("keep.bin");
        create(&sentinel).write_all(SENTINEL).unwrap();
        let modified = fs::metadata(&sentinel).unwrap().modified().unwrap();
        let mut transfer = Transfer::default();
        let send = transfer
            .process(Action::Send(vec![source.to_str().unwrap().into()]))
            .await
            .unwrap();
        assert_eq!(field(&send, "state"), "sending");
        let begin = send.frame.unwrap();
        let id = begin.offer_id;
        link.send(begin).await;
        assert!(!link.route.reverse() && link.route.active() == Some(id));
        assert_eq!(only(incoming), sentinel);
        link.signal(format!("accept:{id}")).await;
        stage(15);
        let read = link.receive().await;
        assert!(matches!(read.union, Some(Union::Read(_))));
        let first = transfer.process(Action::Incoming(read)).await.unwrap();
        link.send(first.frame.unwrap()).await;
        let next = link.receive().await;
        assert!(matches!(next.union, Some(Union::Read(r)) if r.offset == u64::from(MAX_READ)));
        stage(16);
        let mut folders = fs::read_dir(incoming)
            .unwrap()
            .map(|item| item.unwrap().path())
            .filter(|path| *path != sentinel);
        let folder = folders.next().unwrap();
        assert!(folders.next().is_none());
        drop(folders);
        let partial = only(&folder);
        assert!(partial == folder.join(LEAF) && ordinary(&partial) == u64::from(MAX_READ));
        assert!(fs::read(&partial).unwrap() == bytes[..MAX_READ as usize]);
        stage(21);
        link.signal("revoke".into()).await;
        assert!(matches!(
            link.pipe.next().await.unwrap(),
            Some(ipc::Data::SwitchPermission { name, enabled: false }) if name == "keyboard"
        ));
        link.expect_signal("revoked").await;
        stage(22);
        assert_eq!(only(incoming), sentinel);
        assert!(!folder.try_exists().unwrap() && !partial.try_exists().unwrap());
        assert_eq!(ordinary(&sentinel), SENTINEL.len() as u64);
        assert_eq!(
            fs::metadata(&sentinel).unwrap().modified().unwrap(),
            modified
        );
        assert!(fs::read(&sentinel).unwrap() == SENTINEL);
        link.signal("confirm".into()).await;
        link.expect_signal("confirmed").await;
    }

    async fn parent(dir: &Path, postfix: &str, nonce: Uuid, exe: &Path) {
        stage(5);
        let dest = dir.join("dest");
        let incoming = dir.join("incoming");
        fs::create_dir(&dest).unwrap();
        fs::create_dir(&incoming).unwrap();
        let bytes = payload();
        stage(6);
        let log = dir.join("cm.log");
        let mut child = OwnedChild(
            Command::new(exe)
                .args([
                    "--exact",
                    TEST,
                    "--nocapture",
                    "--format",
                    "terse",
                    "--color",
                    "never",
                    "--test-threads=1",
                ])
                .env("RD_QA_CM", nonce.to_string())
                .env("RD_QA_PARENT", process::id().to_string())
                .stdin(Stdio::null())
                .stdout(create(&log))
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        assert!(pid != 0 && pid != process::id());
        stage(7);
        child.ready(&dir.join(format!("ready-{pid}"))).await;
        assert_eq!(
            win::get_session_id_of_process(pid),
            win::get_current_process_session_id()
        );
        stage(8);
        let mut pipe = ipc::connect(5000, postfix).await.unwrap();
        stage(9);
        assert!(ipc::verified_file_cm(&pipe));
        pipe.send(&ipc::Data::Login {
            id: qa_reverse_cm::ID,
            is_file_transfer: false,
            is_view_camera: false,
            is_terminal: false,
            port_forward: String::new(),
            peer_id: "qa-reverse".into(),
            name: "QA".into(),
            avatar: String::new(),
            authorized: true,
            keyboard: true,
            clipboard: false,
            audio: false,
            file: true,
            file_transfer_enabled: true,
            restart: false,
            recording: false,
            block_input: false,
            privacy_mode: false,
            from_switch: false,
        })
        .await
        .unwrap();
        pipe.send(&ipc::Data::SessionDropReady { reverse: true })
            .await
            .unwrap();
        let mut link = Link {
            pipe,
            route: Route::default(),
        };
        let received = reverse(&mut link, &dest, pid, &bytes).await;
        interrupt(&mut link, &received, &incoming, &bytes).await;
        stage(23);
        link.pipe.send(&ipc::Data::Close).await.unwrap();
        child.exit().await;
        stage(24);
        let text = fs::read_to_string(log).unwrap();
        assert_eq!(text.lines().filter(|s| *s == "running 1 test").count(), 1);
        assert_eq!(text.lines().filter(|s| *s == CM_OK).count(), 1);
        assert_eq!(
            text.lines()
                .filter(|s| s.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;"))
                .count(),
            1
        );
        assert!(fs::read(received).unwrap() == bytes);
        assert!(fs::read(dir.join(LEAF)).unwrap() == bytes);
        assert!(only(&incoming) == incoming.join("keep.bin"));
        assert!(fs::read(incoming.join("keep.bin")).unwrap() == SENTINEL);
    }

    #[tokio::test]
    async fn cm_reverse_and_revoke() {
        assert!(env::args_os().any(|a| a == "--exact") && env::args_os().any(|a| a == TEST));
        std::panic::set_hook(Box::new(|info| {
            if let Some(loc) = info.location() {
                let base = match loc.file() {
                    file!() => LINE_BASE,
                    qa_reverse_cm::FILE => qa_reverse_cm::LINE_BASE,
                    _ => return,
                };
                let line = loc.line().saturating_sub(base);
                if (1..=512).contains(&line) {
                    let _ = record(4, line as i32);
                }
            }
        }));
        let worker = env::var_os("RD_QA_CM");
        let exe = env::current_exe().unwrap();
        let root = exe.parent().unwrap();
        let real_root = root.canonicalize().unwrap();
        let scratch = root.join("tmp");
        let name = if worker.is_some() {
            "cm.bin"
        } else {
            "parent.bin"
        };
        let path = scratch.join(name);
        assert!(path.canonicalize().unwrap() == real_root.join("tmp").join(name));
        assert_eq!(ordinary(&path), 12);
        let file = File::options().write(true).open(path).unwrap();
        assert!(RECORD.set(file).is_ok());
        stage(1);
        let session = win::get_current_process_session_id().unwrap();
        assert!(!matches!(session, 0 | u32::MAX));
        stage(2);
        assert!(!win::is_process_running_as_system(process::id()).unwrap());
        assert!(!win::is_elevated(Some(process::id())).unwrap());
        let sid_path = root.join("expected.sid");
        assert!(sid_path.canonicalize().unwrap() == real_root.join("expected.sid"));
        assert!((16..=52).contains(&ordinary(&sid_path)));
        let expected = fs::read(sid_path).unwrap();
        assert!(expected.starts_with(b"S-1-5-21-"));
        assert!(win::current_process_user_sid_string().unwrap().as_bytes() == expected.as_slice());
        stage(3);
        assert!(scratch.is_dir() && scratch.canonicalize().unwrap() == real_root.join("tmp"));
        stage(4);
        let nonce = match &worker {
            Some(value) => Uuid::parse_str(value.to_str().unwrap()).unwrap(),
            None => Uuid::new_v4(),
        };
        let postfix = format!("_cm_qa_{}", nonce.simple());
        let dir = scratch.join(&postfix);
        if worker.is_some() {
            assert!(dir.canonicalize().unwrap() == real_root.join("tmp").join(&postfix));
            timeout(Duration::from_secs(50), cm(&dir, &postfix))
                .await
                .unwrap();
        } else {
            fs::create_dir(&dir).unwrap();
            timeout(Duration::from_secs(56), parent(&dir, &postfix, nonce, &exe))
                .await
                .unwrap();
            fs::remove_dir_all(dir).unwrap();
            stage(25);
            println!("CM_REVERSE_OK standard_user=1 distinct_pids=1 verified_peers=1 cm_dispatch=1 reverse=1 preaccept_writes=0 unicode=1 chunks=3 bytes=708172 equal=1 end=1 revoke=1 partial_removed=1 sentinel=1 cm_exit=0");
        }
    }
}
