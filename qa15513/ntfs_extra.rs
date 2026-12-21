
#[cfg(all(windows, test))]
mod ntfs_extra {
    use super::super::{send, FileDrag, Output, Transfer};
    use base::file_drag::MAX_READ;
    use hbb_common::protobuf::Message as _;
    use std::{
        env,
        fs::{self, File, OpenOptions},
        io::{self, Write},
        os::windows::fs::{MetadataExt, OpenOptionsExt},
        path::{Component, Path, PathBuf, Prefix},
        process::{Command, Stdio},
    };
    use winapi::um::{
        winbase::FILE_FLAG_BACKUP_SEMANTICS,
        winnt::{FILE_ADD_FILE, FILE_ATTRIBUTE_REPARSE_POINT},
    };

    #[track_caller]
    fn checked<T>(result: io::Result<T>) -> T {
        result.unwrap_or_else(|e| panic!("NTFS fixture I/O failed: os={:?}", e.raw_os_error()))
    }

    struct Fixture {
        root: PathBuf,
        _ancestors: Vec<File>,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = PathBuf::from(env::var_os("RUNNER_TEMP").expect("RUNNER_TEMP required"));
            assert!(temp.is_absolute());
            assert!(matches!(temp.components().next(), Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_))));
            let (_, guards) = send::open_folder(&temp)
                .unwrap_or_else(|_| panic!("RUNNER_TEMP must be an ordinary local directory"));
            let root = temp.join(uuid::Uuid::new_v4().to_string());
            checked(fs::create_dir(&root));
            Self { root, _ancestors: guards }
        }

        fn directory(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            checked(fs::create_dir(&path));
            path
        }

        fn tool(&self, exe: &str, args: &[&str]) {
            let system = PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot required"));
            let status = checked(Command::new(system.join("System32").join(exe))
                .current_dir(&self.root)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status());
            assert!(status.success(), "{exe} failed: {:?}", status.code());
        }

        fn deliver(&self, to: &mut Transfer, frame: FileDrag) -> Output {
            let marker = self.root.file_name().unwrap().to_str().unwrap().as_bytes();
            let bytes = frame.write_to_bytes().unwrap();
            assert!(!bytes.windows(marker.len()).any(|s| s == marker));
            to.peer(FileDrag::parse_from_bytes(&bytes).unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Never recurse with the junction present, even on assertion failure.
            let cleanup = || -> io::Result<()> {
                match fs::remove_dir(self.root.join("portal")) {
                    Ok(()) => (),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
                fs::remove_dir_all(&self.root)
            };
            if let Err(e) = cleanup() {
                if std::thread::panicking() {
                    eprintln!("NTFS cleanup failed: os={:?}", e.raw_os_error());
                } else {
                    panic!("NTFS cleanup failed: os={:?}", e.raw_os_error());
                }
            }
        }
    }

    fn create(path: &Path, data: &[u8]) {
        let mut file = checked(OpenOptions::new().create_new(true).write(true).open(path));
        checked(file.write_all(data));
    }

    fn field<'a>(output: &'a Output, key: &str) -> &'a str {
        output.event.as_ref().unwrap().iter().find(|(k, _)| *k == key).unwrap().1.as_str()
    }

    fn save(receiver: &mut Transfer, id: u64, path: &Path) -> Output {
        receiver.local("save", id, vec![path.to_str().unwrap().to_owned()])
    }

    fn data(size: usize, seed: usize) -> Vec<u8> {
        (0..size).map(|i| ((17 * i + i / 251 + seed) % 251) as u8).collect()
    }

    #[test]
    fn downloads_two_large_files_cancel_then_retry_without_overwrite() {
        let fixture = Fixture::new();
        let source = fixture.directory("源文件");
        let downloads = fixture.directory("Downloads").join("工作资料 2026");
        checked(fs::create_dir(&downloads));
        // Under 19 MiB on disk including both originals, copies and the cancelled block.
        let first = data(5 * 1024 * 1024 + 17, 3);
        let second = data(4 * 1024 * 1024 + 31, 11);
        create(&source.join("资料一.bin"), &first);
        create(&source.join("资料二.bin"), &second);
        create(&downloads.join("资料一.bin"), b"keep");
        let mut sender = Transfer::default();
        let mut receiver = Transfer::default();
        for cancel in [true, false] {
            let paths = ["资料一.bin", "资料二.bin"].map(|n| source.join(n).to_str().unwrap().to_owned());
            let offer = sender.local("send", 0, paths.into()).frame.unwrap();
            let id = offer.offer_id;
            assert_eq!(field(&fixture.deliver(&mut receiver, offer), "state"), "offer");
            let mut reply = save(&mut receiver, id, &downloads);
            let mut request = 1;
            'files: for (index, expected) in [&first, &second].into_iter().enumerate() {
                for (block, piece) in expected.chunks(MAX_READ as usize).enumerate() {
                    let frame = reply.frame.take().unwrap();
                    assert!(frame.has_read());
                    let read = frame.read();
                    assert_eq!(read.index, index as u32);
                    assert_eq!(read.request_id, request);
                    assert_eq!(read.offset, block as u64 * u64::from(MAX_READ));
                    assert_eq!(read.length as usize, piece.len());
                    request += 1;
                    let chunk = fixture.deliver(&mut sender, frame).frame.unwrap();
                    assert!(chunk.has_chunk() && &chunk.chunk().data[..] == piece);
                    reply = fixture.deliver(&mut receiver, chunk);
                    if cancel {
                        assert!(reply.frame.as_ref().unwrap().has_read());
                        reply = receiver.local("cancel", id, vec![]);
                        break 'files;
                    }
                }
            }
            let state = if cancel { "cancelled" } else { "done" };
            assert_eq!(field(&reply, "state"), state);
            assert_eq!(field(&fixture.deliver(&mut sender, reply.frame.unwrap()), "state"), state);
            assert!(checked(fs::read(source.join("资料一.bin"))) == first);
            assert!(checked(fs::read(source.join("资料二.bin"))) == second);
            assert!(checked(fs::read(downloads.join("资料一.bin"))) == b"keep");
            assert_eq!(checked(fs::read_dir(&downloads)).count(), if cancel { 1 } else { 3 });
        }
        assert!(checked(fs::read(downloads.join("资料一 (1).bin"))) == first);
        assert!(checked(fs::read(downloads.join("资料二.bin"))) == second);
    }

    #[test]
    fn real_sharing_acl_and_junction_failures_allow_reselection_before_any_read() {
        let fixture = Fixture::new();
        let downloads = fixture.directory("Downloads");
        let denied = fixture.directory("denied");
        let target = fixture.directory("target");
        let source = fixture.root.join("报告.txt");
        create(&source, b"incoming");
        create(&downloads.join("报告.txt"), b"local");
        create(&target.join("keep"), b"unchanged");

        // Only the new empty child denies add-file/add-subdirectory, without inheritance.
        fixture.tool("icacls.exe", &["denied", "/deny", "*S-1-1-0:(WD,AD)"]);
        let probe = OpenOptions::new().create_new(true).write(true).open(denied.join("probe"));
        assert!(matches!(probe, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
        fixture.tool("cmd.exe", &["/d", "/c", "mklink", "/J", "portal", "target"]);
        let portal = fixture.root.join("portal");
        let attrs = checked(fs::symlink_metadata(&portal)).file_attributes();
        assert_ne!(attrs & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        assert!(checked(fs::read(portal.join("keep"))) == b"unchanged");

        let lock = checked(OpenOptions::new().access_mode(FILE_ADD_FILE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(&downloads));
        let mut sender = Transfer::default();
        let mut receiver = Transfer::default();
        let begin = sender.local("send", 0, vec![source.to_str().unwrap().into()]).frame.unwrap();
        let id = begin.offer_id;
        fixture.deliver(&mut receiver, begin);
        for (path, reason) in [(&downloads, "busy"), (&denied, "permission"), (&portal, "unsupported")] {
            let retry = save(&mut receiver, id, path);
            assert!(retry.frame.is_none());
            assert_eq!(field(&retry, "state"), "save_retry");
            assert_eq!(field(&retry, "reason"), reason);
            assert_eq!(field(&retry, "offer"), id.to_string());
        }
        drop(lock);
        assert_eq!(checked(fs::read_dir(&denied)).count(), 0);
        assert_eq!(checked(fs::read_dir(&target)).count(), 1);
        assert!(checked(fs::read(target.join("keep"))) == b"unchanged");
        assert_eq!(checked(fs::read_dir(&downloads)).count(), 1);
        let read = save(&mut receiver, id, &downloads).frame.unwrap();
        assert!(read.has_read() && read.read().request_id == 1);
        let chunk = fixture.deliver(&mut sender, read).frame.unwrap();
        let done = fixture.deliver(&mut receiver, chunk);
        assert_eq!(field(&done, "state"), "done");
        assert_eq!(field(&fixture.deliver(&mut sender, done.frame.unwrap()), "state"), "done");
        assert!(checked(fs::read(downloads.join("报告.txt"))) == b"local");
        assert!(checked(fs::read(downloads.join("报告 (1).txt"))) == b"incoming");
        assert!(checked(fs::read(source)) == b"incoming");
    }

    #[test]
    fn unc_prefix_is_rejected_before_any_filesystem_operation() {
        // open_folder rejects these prefixes before opening even the first component.
        for text in [r"\\qa.invalid\share", r"\\?\UNC\qa.invalid\share"] {
            let error = send::open_folder(Path::new(text)).err().expect("UNC accepted").at("target");
            assert_eq!(error.reason, "unsupported");
            assert!(error.code.is_none());
        }
    }
}
