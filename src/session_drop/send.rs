use super::failure::Failure;
use base::{
    file_drag::{validate_component, validate_entries, MAX_ENTRIES, MAX_NAME_BYTES, MAX_READ},
    message_proto::{FileDragChunk, FileDragEntry, FileDragRead},
};
use std::{
    collections::VecDeque,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

// The Linux native file-drag API still returns the original static messages.
#[derive(Debug)]
pub(super) struct OpenError(&'static str, Option<io::Error>);

impl From<&'static str> for OpenError {
    fn from(message: &'static str) -> Self {
        Self(message, None)
    }
}

impl OpenError {
    pub fn at(self, stage: &'static str) -> Failure {
        match self.1 {
            Some(error) => Failure::io(stage, error),
            None => Failure::new(stage, "unsupported"),
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn pin(path: &Path) -> Result<(File, Metadata, PathBuf), &'static str> {
    open(path).map_err(|error| error.0)
}

#[cfg(target_os = "linux")]
pub(crate) fn pin_folder(path: &Path) -> Result<(PathBuf, Vec<File>), &'static str> {
    open_folder(path).map_err(|error| error.0)
}

// Enumerate through pinned directories. Never resolve the selected names again
// in response to peer reads, even if a path has since been replaced.
#[cfg(target_os = "linux")]
fn open(path: &Path) -> Result<(File, Metadata, PathBuf), OpenError> {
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
        .map_err(|e| OpenError("Cannot open selection", Some(e)))?;
    let meta = handle.metadata().map_err(|e| OpenError("Cannot inspect selection", Some(e)))?;
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    if meta.is_dir() {
        return Ok((handle, meta, pinned));
    }
    if !meta.is_file() || meta.nlink() != 1 {
        return Err("Not an ordinary file".into());
    }
    let file = File::open(&pinned).map_err(|e| OpenError("Cannot open selected file", Some(e)))?;
    Ok((file, meta, pinned))
}

#[cfg(windows)]
pub(super) fn file_info(file: &File) -> io::Result<winapi::um::fileapi::BY_HANDLE_FILE_INFORMATION> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use winapi::um::fileapi::GetFileInformationByHandle;

    let mut info = MaybeUninit::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

#[cfg(windows)]
fn open(path: &Path) -> Result<(File, Metadata, PathBuf), OpenError> {
    open_windows(path, false)
}

#[cfg(windows)]
fn open_windows(path: &Path, folder: bool) -> Result<(File, Metadata, PathBuf), OpenError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use winapi::um::{
        winbase::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        winnt::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ},
    };

    let mut options = OpenOptions::new();
    if folder {
        // Attribute-only opens do not participate in Windows share checks. Keep
        // read access so the pin continues to exclude writers and renames.
        options.access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES);
    } else {
        options.read(true);
    }
    let file = options
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| OpenError("Cannot open selection", Some(e)))?;
    let meta = file.metadata().map_err(|e| OpenError("Cannot inspect selection", Some(e)))?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!meta.is_file() && !meta.is_dir())
    {
        return Err("Not an ordinary file or directory".into());
    }
    if meta.is_file() {
        let info = file_info(&file).map_err(|e| OpenError("Cannot verify selected file", Some(e)))?;
        if info.nNumberOfLinks != 1 {
            return Err("Cannot verify selected file".into());
        }
    }
    Ok((file, meta, path.to_owned()))
}

pub(super) fn directory(path: &Path) -> Result<(File, Metadata, PathBuf), OpenError> {
    #[cfg(windows)]
    let result = open_windows(path, true)?;
    #[cfg(target_os = "linux")]
    let result = open(path)?;
    if !result.1.is_dir() {
        return Err("Not a folder".into());
    }
    Ok(result)
}

pub(super) fn open_folder(path: &Path) -> Result<(PathBuf, Vec<File>), OpenError> {
    if !path.is_absolute() {
        return Err("Expected absolute selection".into());
    }
    let mut guards = Vec::new();
    let mut pinned = PathBuf::new();
    for part in path.components() {
        match part {
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::path::Prefix::{Disk, VerbatimDisk};
                if !matches!(prefix.kind(), Disk(_) | VerbatimDisk(_)) {
                    return Err("Expected local drive".into());
                }
                pinned.push(part);
            }
            Component::RootDir => pinned.push(part),
            Component::Normal(leaf) => {
                #[cfg(windows)]
                validate_component(leaf.to_str().ok_or("Invalid selection name")?)?;
                pinned.push(leaf);
                let (guard, _, next) = directory(&pinned)?;
                guards.push(guard);
                pinned = next;
            }
            _ => return Err("Invalid selection path".into()),
        }
    }
    Ok((pinned, guards))
}

struct Selected {
    index: u32,
    size: u64,
    modified: std::time::SystemTime,
    file: File,
}

pub(super) struct Sender {
    files: VecDeque<Selected>,
    request_id: u32,
    offset: u64,
}

impl Sender {
    pub(super) fn new(paths: Vec<String>) -> Result<(Self, Vec<FileDragEntry>), OpenError> {
        if paths.is_empty() || paths.len() > MAX_ENTRIES {
            return Err("Invalid selection".into());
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
            let (pinned, _guards) = open_folder(path.parent().ok_or("Invalid selection")?)?;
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
    ) -> Result<(), OpenError> {
        if entries.len() >= MAX_ENTRIES
            || name.len() > *budget
            || name.encode_utf16().count() >= 260
        {
            return Err("Selection exceeds transfer limits".into());
        }
        *budget -= name.len();
        let (file, meta, pinned) = open(path)?;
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
            let list_error = |e| OpenError("Cannot list selected folder", Some(e));
            for child in fs::read_dir(pinned).map_err(list_error)? {
                let child = child.map_err(list_error)?;
                let leaf = child.file_name();
                let leaf = leaf.to_str().ok_or("Invalid file name")?;
                validate_component(leaf)?;
                self.visit(&child.path(), format!("{name}\\{leaf}"), entries, budget)?;
            }
        } else if size != 0 {
            let modified = meta.modified().map_err(|e| OpenError("Cannot inspect selection", Some(e)))?;
            self.files.push_back(Selected { index, size, modified, file });
        }
        Ok(())
    }

    pub(super) fn read(&mut self, read: FileDragRead) -> Result<FileDragChunk, Failure> {
        let invalid = || Failure::new("protocol", "invalid");
        let selected = self.files.front_mut().ok_or_else(invalid)?;
        let length = (selected.size - self.offset).min(MAX_READ as u64) as u32;
        if read.request_id != self.request_id
            || read.index != selected.index
            || read.offset != self.offset
            || read.length != length
        {
            return Err(invalid());
        }
        let mut bytes = vec![0; length as usize];
        selected
            .file
            .read_exact(&mut bytes)
            .map_err(|e| Failure::io("read", e))?;
        self.request_id = self.request_id.wrapping_add(1).max(1);
        self.offset += length as u64;
        if self.offset == selected.size {
            let now = selected.file.metadata().map_err(|e| Failure::io("read", e))?;
            if now.len() != selected.size
                || now.modified().map_err(|e| Failure::io("read", e))? != selected.modified
            {
                return Err(Failure::new("read", "invalid"));
            }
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
