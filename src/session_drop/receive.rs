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
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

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

    fn pin_directory(&mut self) -> Result<(), &'static str> {
        let (pin, metadata, _) = super::send::pin(&self.path)?;
        if !self.matches(&metadata) {
            return Err("Invalid drop folder");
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
}

fn available_path(parent: &Created, leaf: &str, directory: bool) -> Result<PathBuf, &'static str> {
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
            Err(_) => return Err("Cannot inspect drop destination"),
        }
    }
    Err("Too many items with the same name")
}

fn create_dir(path: PathBuf, parent: Option<usize>) -> Result<Created, &'static str> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(&path)
        .map_err(|_| "Cannot create drop folder")?;
    let metadata = path
        .symlink_metadata()
        .map_err(|_| "Cannot inspect drop folder")?;
    if !metadata.is_dir() {
        return Err("Invalid drop folder");
    }
    Ok(Created {
        path,
        parent,
        metadata,
        pin: None,
    })
}

pub(crate) struct Receiver {
    entries: Vec<FileDragEntry>,
    folders: HashMap<String, usize>,
    created: Vec<Created>,
    // In direct mode created[0] is borrowed; retain its pinned ancestors too.
    direct_guards: Option<Vec<File>>,
    file: Option<File>,
    read: FileDragRead,
}

impl Receiver {
    /// `entries` passed base::file_drag::validate_entries before the local offer was shown.
    pub(crate) fn new(parent: &Path, entries: Vec<FileDragEntry>) -> Result<Self, &'static str> {
        let name = format!(
            "RustDesk-{}-{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S"),
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let mut receiver = Self {
            entries,
            folders: HashMap::new(),
            created: vec![create_dir(parent.join(name), None)?],
            direct_guards: None,
            file: None,
            read: FileDragRead {
                request_id: 1,
                ..Default::default()
            },
        };
        receiver.advance()?;
        Ok(receiver)
    }

    pub(crate) fn direct(parent: &Path, entries: Vec<FileDragEntry>) -> Result<Self, &'static str> {
        base::file_drag::validate_entries(&entries)?;
        let (pinned, mut guards) = super::send::pin_folder(parent)?;
        let metadata = pinned
            .metadata()
            .map_err(|_| "Cannot inspect drop folder")?;
        let mut receiver = Self {
            entries,
            folders: HashMap::new(),
            created: vec![Created {
                path: parent.to_owned(),
                parent: None,
                metadata,
                pin: guards.pop(),
            }],
            direct_guards: Some(guards),
            file: None,
            read: FileDragRead {
                request_id: 1,
                ..Default::default()
            },
        };
        receiver.advance()?;
        Ok(receiver)
    }

    // Recheck the entire chain before creating a child or removing an unfinished item.
    fn in_place(&self, mut index: usize) -> bool {
        loop {
            let item = &self.created[index];
            let Ok(now) = item.path.symlink_metadata() else {
                return false;
            };
            if !item.matches(&now) {
                return false;
            }
            let Some(parent) = item.parent else {
                return true;
            };
            index = parent;
        }
    }

    fn advance(&mut self) -> Result<(), &'static str> {
        while let Some(entry) = self.entries.get(self.read.index as usize) {
            let (parent, leaf) = match entry.name.rsplit_once('\\') {
                Some((name, leaf)) => (
                    *self
                        .folders
                        .get(&name.to_lowercase())
                        .ok_or("Missing drop folder")?,
                    leaf,
                ),
                None => (0, entry.name.as_str()),
            };
            if !self.in_place(parent) || Path::new(leaf).file_name() != Some(leaf.as_ref()) {
                return Err("Invalid drop destination");
            }
            let direct = self.direct_guards.is_some();
            let path = if direct && parent == 0 {
                available_path(&self.created[parent], leaf, entry.directory)?
            } else {
                self.created[parent].child_path(leaf)
            };
            if entry.directory {
                let index = self.created.len();
                self.created.push(create_dir(path, Some(parent))?);
                if direct {
                    self.created[index].pin_directory()?;
                }
                self.folders.insert(entry.name.to_lowercase(), index);
            } else {
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                #[cfg(windows)]
                if direct {
                    options.share_mode(winapi::um::winnt::FILE_SHARE_READ);
                }
                let file = options
                    .open(&path)
                    .map_err(|_| "Cannot create dropped file")?;
                self.created.push(Created {
                    path,
                    parent: Some(parent),
                    metadata: file.metadata().map_err(|_| "Cannot inspect dropped file")?,
                    pin: None,
                });
                if entry.size != 0 {
                    self.file = Some(file);
                    self.read.offset = 0;
                    self.read.length = entry.size.min(MAX_READ as u64) as u32;
                    return Ok(());
                }
                if direct {
                    self.created.last_mut().ok_or("Missing dropped file")?.pin = Some(file);
                }
            }
            self.read.index += 1;
        }
        Ok(())
    }

    pub(crate) fn next_read(&self) -> Option<FileDragRead> {
        self.file.as_ref().map(|_| self.read.clone())
    }

    pub(crate) fn write(&mut self, chunk: FileDragChunk) -> Result<(), &'static str> {
        let mut file = self.file.take().ok_or("Unexpected drop data")?;
        if !chunk.error.is_empty()
            || chunk.request_id != self.read.request_id
            || chunk.data.len() != self.read.length as usize
        {
            return Err("Invalid drop data");
        }
        file.write_all(&chunk.data)
            .map_err(|_| "Cannot write dropped file")?;
        self.read.request_id = self.read.request_id.wrapping_add(1).max(1);
        self.read.offset += self.read.length as u64;
        let remaining = self.entries[self.read.index as usize].size - self.read.offset;
        if remaining != 0 {
            self.read.length = remaining.min(MAX_READ as u64) as u32;
            self.file = Some(file);
            return Ok(());
        }
        file.sync_data().map_err(|_| "Cannot save dropped file")?;
        if self.direct_guards.is_some() {
            // Keep the inode alive so a replacement cannot reuse its identity during cleanup.
            self.created.last_mut().ok_or("Missing dropped file")?.pin = Some(file);
        } else {
            drop(file);
        }
        self.read.index += 1;
        self.advance()
    }

    pub(crate) fn finish(mut self) -> Result<PathBuf, &'static str> {
        if self.read.index as usize != self.entries.len()
            || !(0..self.created.len()).all(|index| self.in_place(index))
        {
            return Err("Incomplete drop");
        }
        let folder = self.created[0].path.clone();
        self.created.clear();
        Ok(folder)
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.file.take();
        // Never recursively delete a folder: it may also contain a user's own files.
        let first_owned = usize::from(self.direct_guards.is_some());
        for index in (first_owned..self.created.len()).rev() {
            if !self.in_place(index) {
                continue;
            }
            let item = &mut self.created[index];
            item.pin.take();
            let result = if item.metadata.is_dir() {
                fs::remove_dir(&item.path)
            } else {
                fs::remove_file(&item.path)
            };
            if let Err(err) = result {
                hbb_common::log::trace!("Could not clean up unfinished drop: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::file_drag::validate_entries;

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
