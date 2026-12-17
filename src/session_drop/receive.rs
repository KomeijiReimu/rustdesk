use base::{
    file_drag::MAX_READ,
    message_proto::{FileDragChunk, FileDragEntry, FileDragRead},
};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

struct Created {
    path: PathBuf,
    parent: Option<usize>,
    metadata: Metadata,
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
    })
}

pub(crate) struct Receiver {
    entries: Vec<FileDragEntry>,
    folders: HashMap<String, usize>,
    created: Vec<Created>,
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
            if now.file_type() != item.metadata.file_type() {
                return false;
            }
            #[cfg(unix)]
            if now.dev() != item.metadata.dev() || now.ino() != item.metadata.ino() {
                return false;
            }
            #[cfg(windows)]
            if now.file_attributes() & winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT != 0
                || now.creation_time() != item.metadata.creation_time()
            {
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
            let path = self.created[parent].path.join(leaf);
            if entry.directory {
                let folder = create_dir(path, Some(parent))?;
                self.folders
                    .insert(entry.name.to_lowercase(), self.created.len());
                self.created.push(folder);
            } else {
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                let file = options
                    .open(&path)
                    .map_err(|_| "Cannot create dropped file")?;
                self.created.push(Created {
                    path,
                    parent: Some(parent),
                    metadata: file.metadata().map_err(|_| "Cannot inspect dropped file")?,
                });
                if entry.size != 0 {
                    self.file = Some(file);
                    self.read.offset = 0;
                    self.read.length = entry.size.min(MAX_READ as u64) as u32;
                    return Ok(());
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
        drop(file);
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
        for index in (0..self.created.len()).rev() {
            if !self.in_place(index) {
                continue;
            }
            let item = &self.created[index];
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

    fn start(items: &[(&str, Option<u64>)]) -> (PathBuf, Receiver) {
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
        let parent = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&parent).unwrap();
        let receiver = Receiver::new(&parent, entries).unwrap();
        (parent, receiver)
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
