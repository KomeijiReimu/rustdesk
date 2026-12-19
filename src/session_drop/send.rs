use base::{
    file_drag::{validate_component, validate_entries, MAX_ENTRIES, MAX_NAME_BYTES, MAX_READ},
    message_proto::{FileDragChunk, FileDragEntry, FileDragRead},
};
use std::{
    collections::VecDeque,
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    path::{Component, Path, PathBuf},
};

// Enumerate through pinned directories. Never resolve the selected names again
// in response to peer reads, even if a path has since been replaced.
#[cfg(target_os = "linux")]
pub(crate) fn pin(path: &Path) -> Result<(File, Metadata, PathBuf), &'static str> {
    use hbb_common::libc::{O_NOFOLLOW, O_PATH};
    use std::os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    };

    // O_PATH inspects the object without opening a device or blocking on a FIFO.
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH | O_NOFOLLOW)
        .open(path)
        .map_err(|_| "Cannot open selection")?;
    let meta = handle.metadata().map_err(|_| "Cannot inspect selection")?;
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    if meta.is_dir() {
        return Ok((handle, meta, pinned));
    }
    if !meta.is_file() || meta.nlink() != 1 {
        return Err("Not an ordinary file");
    }
    let file = File::open(&pinned).map_err(|_| "Cannot open selected file")?;
    Ok((file, meta, pinned))
}

#[cfg(windows)]
pub(super) fn pin(path: &Path) -> Result<(File, Metadata, PathBuf), &'static str> {
    use std::{
        mem::MaybeUninit,
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
    };
    use winapi::um::{
        fileapi::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
        winbase::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        winnt::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ},
    };

    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| "Cannot open selection")?;
    let meta = file.metadata().map_err(|_| "Cannot inspect selection")?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!meta.is_file() && !meta.is_dir())
    {
        return Err("Not an ordinary file or directory");
    }
    if meta.is_file() {
        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, info.as_mut_ptr()) } == 0
            || unsafe { info.assume_init() }.nNumberOfLinks != 1
        {
            return Err("Cannot verify selected file");
        }
    }
    Ok((file, meta, path.to_owned()))
}

pub(crate) fn pin_folder(path: &Path) -> Result<(PathBuf, Vec<File>), &'static str> {
    if !path.is_absolute() {
        return Err("Expected absolute selection");
    }
    let mut guards = Vec::new();
    let mut pinned = PathBuf::new();
    for part in path.components() {
        match part {
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::path::Prefix::{Disk, VerbatimDisk};
                if !matches!(prefix.kind(), Disk(_) | VerbatimDisk(_)) {
                    return Err("Expected local drive");
                }
                pinned.push(part);
            }
            Component::RootDir => pinned.push(part),
            Component::Normal(leaf) => {
                #[cfg(windows)]
                validate_component(leaf.to_str().ok_or("Invalid selection name")?)?;
                pinned.push(leaf);
                let (guard, meta, next) = pin(&pinned)?;
                if !meta.is_dir() {
                    return Err("Not a folder");
                }
                guards.push(guard);
                pinned = next;
            }
            _ => return Err("Invalid selection path"),
        }
    }
    Ok((pinned, guards))
}

struct Selected {
    index: u32,
    size: u64,
    file: File,
}

pub(super) struct Sender {
    files: VecDeque<Selected>,
    request_id: u32,
    offset: u64,
}

impl Sender {
    pub(super) fn new(paths: Vec<String>) -> Result<(Self, Vec<FileDragEntry>), &'static str> {
        if paths.is_empty() || paths.len() > MAX_ENTRIES {
            return Err("Invalid selection");
        }
        let mut sender = Self {
            files: VecDeque::new(),
            request_id: 1,
            offset: 0,
        };
        let mut entries = Vec::new();
        let mut budget = MAX_NAME_BYTES;
        for path in paths {
            let path = Path::new(&path);
            let leaf = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid selection name")?;
            validate_component(leaf)?;
            let (pinned, _guards) = pin_folder(path.parent().ok_or("Invalid selection")?)?;
            sender.visit(
                &pinned.join(leaf),
                leaf.to_owned(),
                &mut entries,
                &mut budget,
            )?;
        }
        validate_entries(&entries)?;
        Ok((sender, entries))
    }

    fn visit(
        &mut self,
        path: &Path,
        name: String,
        entries: &mut Vec<FileDragEntry>,
        budget: &mut usize,
    ) -> Result<(), &'static str> {
        if entries.len() >= MAX_ENTRIES
            || name.len() > *budget
            || name.encode_utf16().count() >= 260
        {
            return Err("Selection exceeds transfer limits");
        }
        *budget -= name.len();
        let (file, meta, pinned) = pin(path)?;
        let directory = meta.is_dir();
        let size = if directory { 0 } else { meta.len() };
        let index = entries.len() as u32;
        entries.push(FileDragEntry {
            name: name.clone(),
            directory,
            size,
            ..Default::default()
        });
        if directory {
            for child in fs::read_dir(pinned).map_err(|_| "Cannot list selected folder")? {
                let child = child.map_err(|_| "Cannot list selected folder")?;
                let leaf = child.file_name();
                let leaf = leaf.to_str().ok_or("Invalid file name")?;
                validate_component(leaf)?;
                self.visit(&child.path(), format!("{name}\\{leaf}"), entries, budget)?;
            }
        } else if size != 0 {
            self.files.push_back(Selected { index, size, file });
        }
        Ok(())
    }

    pub(super) fn read(&mut self, read: FileDragRead) -> Result<FileDragChunk, &'static str> {
        let selected = self.files.front_mut().ok_or("Unexpected read")?;
        let length = (selected.size - self.offset).min(MAX_READ as u64) as u32;
        if read.request_id != self.request_id
            || read.index != selected.index
            || read.offset != self.offset
            || read.length != length
        {
            return Err("Invalid read");
        }
        let mut bytes = vec![0; length as usize];
        selected
            .file
            .read_exact(&mut bytes)
            .map_err(|_| "Cannot read selection")?;
        self.request_id = self.request_id.wrapping_add(1).max(1);
        self.offset += length as u64;
        if self.offset == selected.size {
            self.files.pop_front();
            self.offset = 0;
        }
        Ok(FileDragChunk {
            request_id: read.request_id,
            data: bytes.into(),
            ..Default::default()
        })
    }

    pub(super) fn complete(&self) -> bool {
        self.files.is_empty()
    }
}
