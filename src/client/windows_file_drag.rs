use base::{
    file_drag::{validate_component, validate_entries, MAX_ENTRIES, MAX_NAME_BYTES, MAX_READ},
    message_proto::{FileDragEntry, FileDragRead},
};
use std::{
    fs::{self, File},
    path::Path,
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
        #[cfg(target_os = "linux")]
        for path in &paths {
            if cancelled.load(Ordering::Acquire) {
                return Err("Cancelled");
            }
            if path.len() >= hbb_common::libc::PATH_MAX as usize {
                return Err("Selection path too long");
            }
            let path = Path::new(path);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Missing selected file name")?;
            validate_component(name)?;
            let (parent, _guards) =
                crate::session_drop::pin_folder(path.parent().ok_or("Invalid selection path")?)?;
            source.visit(
                &parent.join(name),
                name.to_owned(),
                &mut name_bytes,
                cancelled,
            )?;
        }
        #[cfg(not(target_os = "linux"))]
        for path in &paths {
            use std::path::Component;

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
        // Keep the directory handle alive through recursion: child.path() must
        // resolve under /proc/self/fd, not a replaceable selection path.
        #[cfg(target_os = "linux")]
        let (file, meta, path) = crate::session_drop::pin(path)?;
        #[cfg(not(target_os = "linux"))]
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

#[cfg(not(target_os = "linux"))]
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
        fs::create_dir(root.join("nested")).unwrap();
        let selected = root.join("nested/résumé.txt");
        fs::write(&selected, b"selected").unwrap();
        fs::write(dir.join("other.txt"), b"unselected").unwrap();
        let source =
            Source::collect(vec![root.to_str().unwrap().into()], &AtomicBool::new(false)).unwrap();
        assert_eq!(source.entries.len(), 4);
        assert_eq!(source.entries[0].name, "工作");
        assert!(source
            .entries
            .iter()
            .any(|e| e.directory && e.name == "工作\\empty"));
        let i = source
            .entries
            .iter()
            .position(|e| !e.directory && e.name == "工作\\nested\\résumé.txt" && e.size == 8)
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
        assert_eq!(
            source.read(&FileDragRead { offset: 0, ..req }).unwrap(),
            b"sele"
        );
        for (index, offset, length) in [
            (0, 0, 1),
            (4, 0, 1),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_linked_files() {
        let dir = fixture("linked-files");
        let outside = dir.join("outside");
        fs::write(&outside, b"outside").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let hard_link = dir.join("hard-link");
        fs::hard_link(&outside, &hard_link).unwrap();
        for path in [link, hard_link] {
            assert!(
                Source::collect(vec![path.to_str().unwrap().into()], &AtomicBool::new(false))
                    .is_err()
            );
        }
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
