use super::{failure::Failure, send};
use base::{
    file_drag::MAX_READ,
    message_proto::{FileDragChunk, FileDragEntry, FileDragRead},
};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::{
    collections::HashMap,
    fs::{File, Metadata, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(any(test, target_os = "linux"))]
use std::fs;

struct Created {
    path: PathBuf,
    parent: Option<usize>,
    metadata: Metadata,
    pin: Option<File>,
}

impl Created {
    fn child_path(&self, leaf: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        if let Some(pin) = &self.pin {
            use std::os::fd::AsRawFd;
            return PathBuf::from(format!("/proc/self/fd/{}", pin.as_raw_fd())).join(leaf);
        }
        self.path.join(leaf)
    }

    #[cfg(target_os = "linux")]
    fn pin_directory(&mut self) -> Result<(), Failure> {
        let (pin, metadata, _) = send::directory(&self.path).map_err(|e| e.at("create"))?;
        if !self.matches(&metadata) {
            return Err(Failure::new("create", "invalid"));
        }
        self.pin = Some(pin);
        Ok(())
    }

    fn matches(&self, now: &Metadata) -> bool {
        if now.file_type() != self.metadata.file_type() {
            return false;
        }
        #[cfg(unix)]
        if now.dev() != self.metadata.dev() || now.ino() != self.metadata.ino() {
            return false;
        }
        #[cfg(windows)]
        if now.file_attributes() & winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT != 0
            || now.creation_time() != self.metadata.creation_time()
        {
            return false;
        }
        true
    }

    fn inspect(&self, stage: &'static str) -> Result<Metadata, Failure> {
        #[cfg(target_os = "linux")]
        let now = self.path.symlink_metadata().map_err(|e| Failure::io(stage, e))?;
        #[cfg(windows)]
        let now = {
            use winapi::um::{
                winbase::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
                winnt::{FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE},
            };

            // This is a probe, not the pin. It must coexist with our own write
            // handle and must inspect the link itself rather than its target.
            let io = |e| Failure::io(stage, e);
            let probe = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.path)
                .map_err(io)?;
            if let Some(pin) = &self.pin {
                if Self::identity(pin).map_err(io)? != Self::identity(&probe).map_err(io)? {
                    return Err(Failure::new(stage, "invalid"));
                }
            }
            probe.metadata().map_err(io)?
        };
        if !self.matches(&now) {
            return Err(Failure::new(stage, "invalid"));
        }
        Ok(now)
    }

    #[cfg(windows)]
    fn identity(file: &File) -> std::io::Result<(u32, u64, u64, bool)> {
        use winapi::um::winnt::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

        let info = send::file_info(file)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ErrorKind::InvalidData.into());
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime);
        Ok((
            info.dwVolumeSerialNumber,
            index,
            created,
            info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        ))
    }

    #[cfg(windows)]
    fn from_new_handle(
        path: PathBuf,
        parent: Option<usize>,
        pin: File,
        directory: bool,
    ) -> Result<Self, Failure> {
        let metadata = match pin.metadata() {
            Ok(meta) if meta.is_dir() == directory && (directory || meta.is_file())
                && meta.file_attributes() & winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT == 0 => meta,
            result => {
                // The exclusive create returned this handle. If even its identity
                // cannot be queried, leave the item rather than deleting by name.
                let cleanup = Self::remove_pinned(&path, pin, None);
                hbb_common::throttled_log!(std::time::Duration::from_secs(2), warn,
                    "Session drop stage=create cleanup_ok={} cleanup_os={:?}",
                    cleanup.is_ok(), cleanup.err().and_then(|error| error.code));
                return Err(match result {
                    Err(e) => Failure::io("create", e),
                    Ok(_) => Failure::new("create", "invalid"),
                });
            }
        };
        Ok(Self { path, parent, metadata, pin: Some(pin) })
    }

    #[cfg(windows)]
    fn remove(&mut self) -> Result<(), Failure> {
        let pin = self.pin.take().ok_or_else(|| Failure::new("cleanup", "invalid"))?;
        Self::remove_pinned(&self.path, pin, Some(self))
    }

    #[cfg(windows)]
    fn remove_pinned(path: &Path, pin: File, recorded: Option<&Self>) -> Result<(), Failure> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ,
            },
        };

        // The pin denies DELETE, so reacquire only on rollback. Recheck the
        // identity after reopening and delete by the checked handle, not path.
        let io = |e| Failure::io("cleanup", e);
        let invalid = || Failure::new("cleanup", "invalid");
        let identity = Self::identity(&pin).map_err(io)?;
        drop(pin);
        let target = OpenOptions::new()
            .access_mode(DELETE.0 | FILE_READ_ATTRIBUTES.0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(path)
            .map_err(io)?;
        if Self::identity(&target).map_err(io)? != identity {
            return Err(invalid());
        }
        if let Some(item) = recorded {
            if !item.matches(&target.metadata().map_err(io)?) {
                return Err(invalid());
            }
        }
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true.into() };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(target.as_raw_handle()),
                FileDispositionInfo,
                &disposition as *const _ as *const _,
                std::mem::size_of_val(&disposition) as u32,
            )
        }.map_err(|e| io(std::io::Error::from_raw_os_error(e.code().0 & 0xffff)))
    }

    #[cfg(target_os = "linux")]
    fn remove(&mut self) -> Result<(), Failure> {
        let result = if self.metadata.is_dir() {
            fs::remove_dir(&self.path)
        } else {
            fs::remove_file(&self.path)
        };
        result.map_err(|e| Failure::io("cleanup", e))
    }
}

fn available_path(parent: &Created, leaf: &str, directory: bool) -> Result<PathBuf, Failure> {
    let (stem, suffix) = match leaf.rfind('.') {
        Some(i) if i > 0 && !directory => leaf.split_at(i),
        _ => (leaf, ""),
    };
    let mut path = parent.child_path(leaf);
    // Include dangling links as collisions. The actual create is still exclusive.
    for n in 0..1000 {
        if n != 0 {
            path.set_file_name(format!("{stem} ({n}){suffix}"));
        }
        match path.symlink_metadata() {
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(path),
            Err(err) => return Err(Failure::io("target", err)),
        }
    }
    Err(Failure::new("target", "busy"))
}

#[cfg(target_os = "linux")]
fn create_dir(path: PathBuf, parent: Option<usize>, _guard: Option<&File>) -> Result<Created, Failure> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(&path)
        .map_err(|e| Failure::io("create", e))?;
    let metadata = path
        .symlink_metadata()
        .map_err(|e| Failure::io("create", e))?;
    if !metadata.is_dir() {
        return Err(Failure::new("create", "invalid"));
    }
    Ok(Created {
        path,
        parent,
        metadata,
        pin: None,
    })
}

#[cfg(windows)]
fn create_dir(path: PathBuf, parent: Option<usize>, guard: Option<&File>) -> Result<Created, Failure> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows::{
        core::PWSTR,
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
                FILE_SYNCHRONOUS_IO_NONALERT,
            },
        },
        Win32::{
            Foundation::{HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING},
            Storage::FileSystem::{
                FILE_ATTRIBUTE_DIRECTORY, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ, SYNCHRONIZE,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    let invalid = || Failure::new("create", "invalid");
    let guard = guard.ok_or_else(invalid)?;
    let leaf = path.file_name().and_then(|s| s.to_str()).ok_or_else(invalid)?;
    base::file_drag::validate_component(leaf).map_err(|_| invalid())?;
    let mut wide: Vec<_> = leaf.encode_utf16().collect();
    let length = u16::try_from(std::mem::size_of_val(wide.as_slice())).map_err(|_| invalid())?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: PWSTR(wide.as_mut_ptr()),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE(guard.as_raw_handle()),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle = HANDLE::default();
    let mut status = IO_STATUS_BLOCK::default();
    // Create exactly one child of the pinned parent. A separate CreateDirectory
    // followed by open can neither prove ownership nor safely undo a failed pin.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status,
            None,
            FILE_ATTRIBUTE_DIRECTORY,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            None,
            0,
        )
    };
    if result.0 < 0 {
        let code = unsafe { RtlNtStatusToDosError(result) };
        return Err(Failure::io("create", std::io::Error::from_raw_os_error(code as i32)));
    }
    let pin = unsafe { File::from_raw_handle(handle.0) };
    Created::from_new_handle(path, parent, pin, true)
}

#[cfg(target_os = "linux")]
fn check_pin_budget(
    parent: &Path,
    entries: usize,
    direct: bool,
    limit: usize,
    open: usize,
) -> Result<(), Failure> {
    use std::path::Component;

    // Completed files still need live inodes for rollback. Directory children
    // also use the exact /proc/self/fd/N of their parent until commit.
    let ancestors = parent.components().filter(|c| matches!(c, Component::Normal(_))).count();
    let pins = ancestors + usize::from(!direct) + entries;
    // Leave room for sockets and unrelated work even when a manifest consists
    // entirely of empty files or directories (no read round trips).
    let reserve = (limit / 4).min(64);
    if pins > limit.saturating_sub(open).saturating_sub(reserve) {
        return Err(Failure::new("target", "resource"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_receive_capacity(parent: &Path, entries: usize, direct: bool) -> Result<(), Failure> {
    use hbb_common::libc;

    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(Failure::io("target", std::io::Error::last_os_error()));
    }
    let io = |e| Failure::io("target", e);
    let open = fs::read_dir("/proc/self/fd").map_err(io)?
        .try_fold(0usize, |n, fd| fd.map(|_| n + 1)).map_err(io)?;
    let limit = usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX);
    check_pin_budget(parent, entries, direct, limit, open)
}

pub(crate) struct Receiver {
    entries: Arc<[FileDragEntry]>,
    folders: HashMap<String, usize>,
    created: Vec<Created>,
    // In direct mode created[0] is borrowed. Both modes retain the ancestor pins.
    direct: bool,
    _guards: Vec<File>,
    offer: u64,
    read: FileDragRead,
}

impl Receiver {
    #[cfg(test)]
    fn new(parent: &Path, entries: Vec<FileDragEntry>) -> Result<Self, Failure> {
        Self::start(parent, entries.into(), false, 0)
    }

    #[cfg(test)]
    fn direct(parent: &Path, entries: Vec<FileDragEntry>) -> Result<Self, Failure> {
        Self::start(parent, entries.into(), true, 0)
    }

    pub(super) fn start(
        parent: &Path,
        entries: Arc<[FileDragEntry]>,
        direct: bool,
        offer: u64,
    ) -> Result<Self, Failure> {
        base::file_drag::validate_entries(&entries)
            .map_err(|_| Failure::new("protocol", "invalid"))?;
        #[cfg(target_os = "linux")]
        check_receive_capacity(parent, entries.len(), direct)?;
        let (pinned, mut guards) = send::open_folder(parent).map_err(|e| e.at("target"))?;
        #[cfg(windows)]
        if guards.is_empty() {
            // A local drive root has no normal path component in open_folder.
            guards.push(send::directory(&pinned).map_err(|e| e.at("target"))?.0);
        }
        let root = if direct {
            let metadata = match guards.last() {
                Some(guard) => guard.metadata(),
                None => pinned.metadata(),
            }.map_err(|e| Failure::io("target", e))?;
            Created {
                path: parent.to_owned(),
                parent: None,
                metadata,
                pin: guards.pop(),
            }
        } else {
            let name = format!(
                "RustDesk-{}-{}",
                chrono::Local::now().format("%Y%m%d-%H%M%S"),
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            );
            let mut root = create_dir(pinned.join(&name), None, guards.last())?;
            root.path = parent.join(name);
            root
        };
        let mut receiver = Self {
            entries,
            folders: HashMap::new(),
            created: vec![root],
            direct,
            _guards: guards,
            offer,
            read: FileDragRead {
                request_id: 1,
                ..Default::default()
            },
        };
        #[cfg(target_os = "linux")]
        if !direct {
            receiver.created[0].pin_directory()?;
        }
        receiver.advance()?;
        Ok(receiver)
    }

    // Recheck the entire chain before creating a child or removing an unfinished item.
    fn in_place(&self, mut index: usize) -> Result<(), Failure> {
        loop {
            let item = &self.created[index];
            item.inspect("target")?;
            let Some(parent) = item.parent else {
                return Ok(());
            };
            index = parent;
        }
    }

    fn advance(&mut self) -> Result<(), Failure> {
        self.read.length = 0;
        while let Some(entry) = self.entries.get(self.read.index as usize) {
            let (parent, leaf) = match entry.name.rsplit_once('\\') {
                Some((name, leaf)) => (
                    *self
                        .folders
                        .get(&name.to_lowercase())
                        .ok_or_else(|| Failure::new("protocol", "invalid"))?,
                    leaf,
                ),
                None => (0, entry.name.as_str()),
            };
            self.in_place(parent)?;
            if Path::new(leaf).file_name() != Some(leaf.as_ref()) {
                return Err(Failure::new("protocol", "invalid"));
            }
            let path = if self.direct && parent == 0 {
                available_path(&self.created[parent], leaf, entry.directory)?
            } else {
                self.created[parent].child_path(leaf)
            };
            if entry.directory {
                let index = self.created.len();
                let directory = create_dir(path, Some(parent), self.created[parent].pin.as_ref())?;
                self.created.push(directory);
                #[cfg(target_os = "linux")]
                self.created[index].pin_directory()?;
                self.folders.insert(entry.name.to_lowercase(), index);
            } else {
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                #[cfg(windows)]
                {
                    use winapi::um::winnt::{FILE_READ_ATTRIBUTES, FILE_SHARE_READ, GENERIC_WRITE};
                    options.access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_READ);
                }
                let file = options
                    .open(&path)
                    .map_err(|e| Failure::io("create", e))?;
                #[cfg(windows)]
                self.created.push(Created::from_new_handle(path, Some(parent), file, false)?);
                #[cfg(target_os = "linux")]
                self.created.push(Created {
                    path,
                    parent: Some(parent),
                    metadata: file.metadata().map_err(|e| Failure::io("create", e))?,
                    pin: Some(file),
                });
                if entry.size != 0 {
                    self.read.offset = 0;
                    self.read.length = entry.size.min(MAX_READ as u64) as u32;
                    return Ok(());
                }
                self.current_file()?.sync_data().map_err(|e| Failure::io("sync", e))?;
            }
            self.read.index += 1;
        }
        Ok(())
    }

    pub(crate) fn next_read(&self) -> Option<FileDragRead> {
        (self.read.length != 0).then(|| self.read.clone())
    }

    fn current_file(&self) -> Result<&File, Failure> {
        self.created.last().and_then(|item| item.pin.as_ref())
            .ok_or_else(|| Failure::new("verify", "invalid"))
    }

    pub(super) fn write(&mut self, chunk: FileDragChunk) -> Result<(), Failure> {
        if self.read.length == 0 || !chunk.error.is_empty()
            || chunk.request_id != self.read.request_id
            || chunk.data.len() != self.read.length as usize
        {
            return Err(Failure::new("protocol", "invalid"));
        }
        self.current_file()?.write_all(&chunk.data)
            .map_err(|e| Failure::io("write", e))?;
        self.read.request_id = self.read.request_id.wrapping_add(1).max(1);
        self.read.offset += self.read.length as u64;
        let remaining = self.entries[self.read.index as usize].size - self.read.offset;
        if remaining != 0 {
            self.read.length = remaining.min(MAX_READ as u64) as u32;
            return Ok(());
        }
        self.current_file()?.sync_data().map_err(|e| Failure::io("sync", e))?;
        self.read.index += 1;
        self.advance()
    }

    pub(super) fn finish(mut self) -> Result<PathBuf, Failure> {
        if self.read.index as usize != self.entries.len() || self.created.len() != self.entries.len() + 1 {
            return Err(Failure::new("verify", "invalid"));
        }
        // Parents precede children. Verify each exactly once, including empty files.
        self.created[0].inspect("verify")?;
        for (item, entry) in self.created[1..].iter().zip(self.entries.iter()) {
            let now = item.inspect("verify")?;
            if now.is_dir() != entry.directory || (!entry.directory && now.len() != entry.size) {
                return Err(Failure::new("verify", "invalid"));
            }
        }
        let folder = self.created[0].path.clone();
        self.created.clear();
        Ok(folder)
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // Never recursively delete a folder: it may also contain a user's own files.
        let first_owned = usize::from(self.direct);
        let mut removed = 0;
        let mut code = None;
        for index in (first_owned..self.created.len()).rev() {
            if let Err(error) = self.in_place(index) {
                code = error.code;
                continue;
            }
            match self.created[index].remove() {
                Ok(()) => removed += 1,
                Err(err) => code = err.code,
            }
        }
        let owned = self.created.len().saturating_sub(first_owned);
        if owned > 0 {
            hbb_common::throttled_log!(std::time::Duration::from_secs(2), info,
                "Session drop operation={} direction=receive stage=cleanup removed={removed}/{owned} os={code:?}", self.offer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::file_drag::validate_entries;

    #[cfg(target_os = "linux")]
    #[test]
    fn budget_counts_empty_items_ancestors_and_manual_upload_wrapper_before_creation() {
        let parent = Path::new("/home/user/Downloads");
        // 1024 - 100 in use - 64 spare - 3 pinned directories = 857 entries.
        assert!(check_pin_budget(parent, 857, true, 1024, 100).is_ok());
        assert!(check_pin_budget(parent, 856, false, 1024, 100).is_ok());
        for (count, direct, open) in [(857, false, 100), (858, true, 100), (1, false, 1024)] {
            let failure = check_pin_budget(parent, count, direct, 1024, open).unwrap_err();
            assert_eq!(failure.end("save_error"), "save_error:target:resource");
        }
        for direct in [true, false] {
            let count = base::file_drag::MAX_ENTRIES;
            assert!(check_pin_budget(parent, count, direct, 1024, 0).is_err());
            assert!(check_pin_budget(parent, count, direct, 8192, 100).is_ok());
        }
    }

    fn fixture(items: &[(&str, Option<u64>)]) -> (PathBuf, Vec<FileDragEntry>) {
        let entries: Vec<_> = items
            .iter()
            .map(|&(name, size)| FileDragEntry {
                name: name.into(),
                size: size.unwrap_or_default(),
                directory: size.is_none(),
                ..Default::default()
            })
            .collect();
        validate_entries(&entries).unwrap();
        let parent = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&parent).unwrap();
        (parent, entries)
    }

    fn start(items: &[(&str, Option<u64>)]) -> (PathBuf, Receiver) {
        let (parent, entries) = fixture(items);
        let receiver = Receiver::new(&parent, entries).unwrap();
        (parent, receiver)
    }

    #[cfg(windows)]
    #[test]
    fn windows_exclusive_directory_creation_already_owns_the_rollback_pin() {
        let (parent, _) = fixture(&[("empty", None)]);
        let (_, guards) = send::open_folder(&parent).unwrap();
        let path = parent.join("新建目录");
        let mut created = create_dir(path.clone(), None, guards.last()).unwrap();
        assert!(fs::rename(&path, parent.join("moved")).is_err());
        assert!(create_dir(path.clone(), None, guards.last()).is_err());
        created.remove().unwrap();
        assert!(!path.exists());

        // The early metadata-failure path must not delete a different empty directory.
        let other = parent.join("existing");
        fs::create_dir(&other).unwrap();
        let mut created = create_dir(path.clone(), None, guards.last()).unwrap();
        assert!(Created::remove_pinned(&other, created.pin.take().unwrap(), None).is_err());
        assert!(other.is_dir());
        assert!(path.is_dir());
        drop(guards);
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_failed_child_creation_removes_owned_directories_in_both_modes() {
        // Valid manifest length, but the last component is too long for NTFS.
        let child = format!("A\\{}", "x".repeat(256));
        let (parent, entries) = fixture(&[("A", None), (&child, None)]);
        fs::write(parent.join("keep"), b"local").unwrap();
        for direct in [false, true] {
            let result = Receiver::start(&parent, entries.clone().into(), direct, 7);
            assert!(matches!(result, Err(Failure { stage: "create", .. })));
            assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
            assert_eq!(fs::read(parent.join("keep")).unwrap(), b"local");
        }
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn direct_drop_renames_only_conflicting_roots() {
        let (parent, entries) = fixture(&[
            ("Docs.v1", None),
            ("docs.v1\\empty", None),
            ("Docs.v1\\report.txt", Some(1)),
            ("report.txt", Some(0)),
            ("notes", Some(0)),
        ]);
        fs::create_dir(parent.join("Docs.v1")).unwrap();
        fs::write(parent.join("report.txt"), b"local").unwrap();
        fs::write(parent.join("report (1).txt"), b"copy").unwrap();
        let mut receiver = Receiver::direct(&parent, entries).unwrap();
        let read = receiver.next_read().unwrap();
        assert_eq!(read.index, 2);
        receiver
            .write(FileDragChunk {
                request_id: read.request_id,
                data: vec![42].into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(receiver.finish().unwrap(), parent);
        assert!(parent.join("Docs.v1 (1)/empty").is_dir());
        assert_eq!(
            fs::read(parent.join("Docs.v1 (1)/report.txt")).unwrap(),
            [42]
        );
        assert_eq!(fs::read_dir(parent.join("Docs.v1")).unwrap().count(), 0);
        assert_eq!(fs::read(parent.join("report.txt")).unwrap(), b"local");
        assert_eq!(fs::read(parent.join("report (1).txt")).unwrap(), b"copy");
        assert!(parent.join("report (2).txt").is_file());
        assert!(parent.join("notes").is_file());
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn cancelling_direct_drop_keeps_destination_and_local_files() {
        let (parent, entries) = fixture(&[("Docs", None), ("Docs\\partial", Some(1))]);
        drop(Receiver::direct(&parent, entries.clone()).unwrap());
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
        let receiver = Receiver::direct(&parent, entries).unwrap();
        fs::write(parent.join("Docs/local"), b"mine").unwrap();
        drop(receiver);
        assert!(!parent.join("Docs/partial").exists());
        assert_eq!(fs::read(parent.join("Docs/local")).unwrap(), b"mine");
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_or_truncated_file_cannot_complete_or_delete_the_replacement() {
        for replace in [false, true] {
            let (parent, entries) = fixture(&[("first", Some(1)), ("last", Some(1))]);
            let mut receiver = Receiver::direct(&parent, entries).unwrap();
            let chunk = |request_id| FileDragChunk {
                request_id,
                data: vec![1].into(),
                ..Default::default()
            };
            receiver.write(chunk(1)).unwrap();
            let first = parent.join("first");
            if replace {
                fs::rename(&first, parent.join("moved")).unwrap();
                fs::write(&first, [99]).unwrap();
            } else {
                fs::write(&first, b"").unwrap();
            }
            receiver.write(chunk(2)).unwrap();
            assert_eq!(receiver.finish().unwrap_err().stage, "verify");
            assert!(!parent.join("last").exists());
            if replace {
                assert_eq!(fs::read(&first).unwrap(), [99]);
                assert_eq!(fs::read(parent.join("moved")).unwrap(), [1]);
            }
            fs::remove_dir_all(parent).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_drop_refuses_redirected_folders() {
        use std::os::unix::fs::symlink;
        let (parent, entries) = fixture(&[("first", Some(1)), ("next", Some(0))]);
        let dest = parent.join("dest");
        let other = parent.join("other");
        fs::create_dir(&other).unwrap();
        symlink(&other, &dest).unwrap();
        assert!(Receiver::direct(&dest, entries.clone()).is_err());
        fs::remove_file(&dest).unwrap();
        fs::create_dir(&dest).unwrap();
        let mut receiver = Receiver::direct(&dest, entries).unwrap();
        fs::rename(&dest, parent.join("original")).unwrap();
        symlink(&other, &dest).unwrap();
        fs::write(other.join("first"), b"local").unwrap();
        let read = receiver.next_read().unwrap();
        assert!(receiver
            .write(FileDragChunk {
                request_id: read.request_id,
                data: vec![42].into(),
                ..Default::default()
            })
            .is_err());
        drop(receiver);
        assert_eq!(fs::read(other.join("first")).unwrap(), b"local");
        assert!(!other.join("next").exists());
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn receives_nested_files_and_empty_items_in_a_new_folder() {
        let bytes = vec![42; MAX_READ as usize + 3];
        let (parent, mut receiver) = start(&[
            ("Docs", None),
            ("docs\\empty", None),
            ("DOCS\\zero", Some(0)),
            ("docs\\résumé", Some(bytes.len() as u64)),
            ("end", Some(1)),
        ]);
        let mut last_id = 0;
        for (index, offset, data) in [
            (3, 0, &bytes[..MAX_READ as usize]),
            (3, MAX_READ as u64, &bytes[MAX_READ as usize..]),
            (4, 0, &b"!"[..]),
        ] {
            let read = receiver.next_read().unwrap();
            assert_ne!(read.request_id, last_id);
            last_id = read.request_id;
            assert_eq!(
                (read.index, read.offset, read.length),
                (index, offset, data.len() as u32)
            );
            receiver
                .write(FileDragChunk {
                    request_id: last_id,
                    data: data.to_vec().into(),
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(receiver.next_read().is_none());
        let folder = receiver.finish().unwrap();
        assert_eq!(folder.parent(), Some(parent.as_path()));
        assert!(folder.join("Docs/empty").is_dir());
        assert!(fs::read(folder.join("Docs/zero")).unwrap().is_empty());
        assert_eq!(fs::read(folder.join("Docs/résumé")).unwrap(), bytes);
        assert_eq!(fs::read(folder.join("end")).unwrap(), b"!");
        #[cfg(unix)]
        for path in [&folder, &folder.join("Docs"), &folder.join("end")] {
            assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
        }
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn collision_neither_overwrites_nor_deletes_a_local_file() {
        let (parent, mut receiver) = start(&[("first", Some(1)), ("existing", Some(0))]);
        let folder = fs::read_dir(&parent)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(folder.join("existing"), b"mine").unwrap();
        let read = receiver.next_read().unwrap();
        assert!(receiver
            .write(FileDragChunk {
                request_id: read.request_id,
                data: vec![1].into(),
                ..Default::default()
            })
            .is_err());
        drop(receiver);
        assert!(!folder.join("first").exists());
        assert_eq!(fs::read(folder.join("existing")).unwrap(), b"mine");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn invalid_chunks_cannot_finish_and_remove_partial_data() {
        for (stale, length, error) in [
            (true, 1, ""),
            (false, 0, ""),
            (false, 2, ""),
            (false, 1, "error"),
        ] {
            let (parent, mut receiver) = start(&[
                ("folder", None),
                ("folder\\file", Some(MAX_READ as u64 + 1)),
            ]);
            let first = receiver.next_read().unwrap();
            receiver
                .write(FileDragChunk {
                    request_id: first.request_id,
                    data: vec![42; MAX_READ as usize].into(),
                    ..Default::default()
                })
                .unwrap();
            let id = if stale {
                first.request_id
            } else {
                receiver.next_read().unwrap().request_id
            };
            assert!(receiver
                .write(FileDragChunk {
                    request_id: id,
                    data: vec![0; length].into(),
                    error: error.into(),
                    ..Default::default()
                })
                .is_err());
            assert!(receiver.finish().is_err());
            fs::remove_dir(parent).unwrap();
        }
    }
}
