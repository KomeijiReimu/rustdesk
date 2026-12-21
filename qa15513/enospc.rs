
#[cfg(all(test, target_os = "linux"))]
mod limited_volume {
    use super::super::{FileDrag, Output, Transfer};
    use base::file_drag::MAX_READ;
    use hbb_common::{libc, protobuf::Message as _};
    use std::{
        env,
        fs::{self, File, OpenOptions},
        io::{Read, Write},
        os::{fd::AsRawFd, unix::fs::MetadataExt},
        path::{Path, PathBuf},
    };

    const MIB: usize = 1024 * 1024;

    fn directory(key: &str) -> PathBuf {
        let path = PathBuf::from(env::var_os(key).unwrap_or_else(|| panic!("{key} required")));
        assert!(path.is_absolute() && path.is_dir() && !path.starts_with("/tmp"));
        assert!(path.canonicalize().unwrap() == path);
        path
    }

    fn stats(path: &Path) -> libc::statfs {
        let dir = File::open(path).unwrap();
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: the fd is live and fstatfs initializes the output on success.
        unsafe {
            assert_eq!(libc::fstatfs(dir.as_raw_fd(), stat.as_mut_ptr()), 0);
            stat.assume_init()
        }
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(parent: &Path) -> Self {
            let path = parent.join(uuid::Uuid::new_v4().to_string());
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Err(e) = fs::remove_dir_all(&self.0) {
                assert!(std::thread::panicking(), "fixture cleanup failed: {e}");
                eprintln!("fixture cleanup failed: {e}");
            }
        }
    }

    fn field<'a>(out: &'a Output, key: &str) -> &'a str {
        out.event
            .as_ref()
            .unwrap()
            .iter()
            .find(|(name, _)| *name == key)
            .unwrap_or_else(|| panic!("missing {key}"))
            .1
            .as_str()
    }

    fn deliver(to: &mut Transfer, frame: FileDrag) -> Output {
        let bytes = frame.write_to_bytes().unwrap();
        to.peer(FileDrag::parse_from_bytes(&bytes).unwrap())
    }

    fn begin(sender: &mut Transfer, receiver: &mut Transfer, file: &Path, dest: &Path) -> Output {
        let offer = sender.local("send", 0, vec![file.to_str().unwrap().into()]);
        assert_eq!(field(&offer, "state"), "sending");
        let frame = offer.frame.unwrap();
        let id = frame.offer_id;
        assert_eq!(field(&deliver(receiver, frame), "state"), "offer");
        let first = receiver.local("save", id, vec![dest.to_str().unwrap().into()]);
        assert_eq!(field(&first, "state"), "receiving");
        first
    }

    fn block(sender: &mut Transfer, receiver: &mut Transfer, request: Output, data: &[u8]) -> Output {
        let read = request.frame.unwrap();
        assert!(read.has_read());
        let sent = deliver(sender, read);
        if sent.event.is_some() {
            assert_eq!(field(&sent, "state"), "progress");
        }
        let chunk = sent.frame.unwrap();
        assert!(chunk.has_chunk() && &chunk.chunk().data[..] == data);
        deliver(receiver, chunk)
    }

    fn assert_full(out: &Output) {
        assert_eq!(field(out, "state"), "save_error");
        assert_eq!(field(out, "stage"), "write");
        assert_eq!(field(out, "reason"), "no_space");
    }

    #[test]
    fn qa15513_enospc_rolls_back_partial_then_same_pair_succeeds() {
        assert_eq!(env::var("RUNNER_ENVIRONMENT").unwrap(), "github-hosted");
        assert_eq!(env::var("GITHUB_ACTIONS").unwrap(), "true");
        let temp = directory("RUNNER_TEMP");
        let volume = directory("QA_LIMITED_VOLUME");
        assert!(volume != temp && volume.starts_with(&temp));
        let dev = volume.metadata().unwrap().dev();
        assert_ne!(dev, volume.parent().unwrap().metadata().unwrap().dev());
        assert_ne!(dev, temp.metadata().unwrap().dev());
        let disk = stats(&temp);
        assert_ne!(disk.f_type, libc::TMPFS_MAGIC);
        assert!(disk.f_bavail * disk.f_bsize as u64 >= (16 * MIB) as u64);
        let ram = stats(&volume);
        assert_eq!(ram.f_type, libc::TMPFS_MAGIC);
        assert_eq!(ram.f_blocks * ram.f_bsize as u64, (4 * MIB) as u64);
        assert_eq!(ram.f_bavail, ram.f_blocks);
        assert!(fs::read_dir(&volume).unwrap().next().is_none());

        // No fixture writes before all mount and capacity checks pass.
        let dest = Scratch::new(&volume);
        let source = Scratch::new(&temp);
        let large = source.0.join("payload.bin");
        let original = dest.0.join("payload.bin");
        let partial = dest.0.join("payload (1).bin");
        let data: Vec<_> = (0..5 * MIB).map(|i| (i % 251) as u8).collect();
        fs::write(&large, &data).unwrap();
        fs::write(&original, b"keep").unwrap();
        let inode = original.metadata().unwrap().ino();
        let free = stats(&volume).f_bavail;
        let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
        let first = begin(&mut sender, &mut receiver, &large, &dest.0);
        let mut pieces = data.chunks(MAX_READ as usize);
        let head = pieces.next().unwrap();
        let mut reply = block(&mut sender, &mut receiver, first, head);
        assert_eq!(field(&reply, "state"), "progress");
        assert!(fs::read(&partial).unwrap() == head);

        // Keep the inode allocated after rollback to probe the actual OS error.
        let mut held = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&partial)
            .unwrap();
        let mut written = head.len();
        for piece in pieces {
            assert_eq!(reply.frame.as_ref().unwrap().read().offset, written as u64);
            reply = block(&mut sender, &mut receiver, reply, piece);
            if !reply.frame.as_ref().unwrap().has_read() {
                break;
            }
            if reply.event.is_some() {
                assert_eq!(field(&reply, "state"), "progress");
            }
            written += piece.len();
        }
        assert_full(&reply);
        let end = reply.frame.unwrap();
        assert_eq!(end.end(), "save_error:write:no_space");
        let remote = deliver(&mut sender, end);
        assert_full(&remote);
        assert!(remote.frame.is_none());
        assert_eq!(held.metadata().unwrap().nlink(), 0);
        assert_eq!(fs::read_dir(&dest.0).unwrap().count(), 1);
        assert_eq!(original.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read(&original).unwrap(), b"keep");
        assert_eq!(stats(&volume).f_bavail, 0);
        let mut prefix = Vec::new();
        held.read_to_end(&mut prefix).unwrap();
        assert!(prefix.len() >= written && prefix.len() < data.len() && data.starts_with(&prefix));
        let errno = held.write_all(b"!").unwrap_err().raw_os_error().unwrap();
        assert_eq!(errno, libc::ENOSPC);
        drop(held);
        assert_eq!(stats(&volume).f_bavail, free);
        assert!(fs::read(&large).unwrap() == data);
        eprintln!(
            "qa15513_enospc confirmed_bytes={written} prefix_bytes={} probe_errno={errno} \
             both=save_error:write:no_space partial_removed=true original_intact=true",
            prefix.len()
        );

        let small = source.0.join("control.bin");
        let control = b"same pair after ENOSPC";
        fs::write(&small, control).unwrap();
        let read = begin(&mut sender, &mut receiver, &small, &dest.0);
        let done = block(&mut sender, &mut receiver, read, control);
        assert_eq!(field(&done, "state"), "done");
        let ack = deliver(&mut sender, done.frame.unwrap());
        assert_eq!(field(&ack, "state"), "done");
        assert_eq!(fs::read(dest.0.join("control.bin")).unwrap(), control);
        assert_eq!(fs::read_dir(&dest.0).unwrap().count(), 2);
        assert_eq!(original.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read(&original).unwrap(), b"keep");
        eprintln!("qa15513_enospc same_pair_control=done both=true bytes_match=true");
    }
}
