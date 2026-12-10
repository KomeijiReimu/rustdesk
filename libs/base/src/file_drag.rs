use crate::message_proto::FileDragEntry;
use std::collections::HashMap;

pub const MAX_ENTRIES: usize = 4096;
pub const MAX_READ: u32 = 256 * 1024;
pub const MAX_NAME_BYTES: usize = 1024 * 1024;

pub fn validate_component(part: &str) -> Result<(), &'static str> {
    if part.is_empty()
        || part.starts_with(' ')
        || part.ends_with([' ', '.'])
        || part.chars().any(|c| c < ' ' || "<>:\"/\\|?*".contains(c))
    {
        return Err("Invalid Windows file name");
    }
    let stem = part
        .split_once('.')
        .map_or(part, |(stem, _)| stem)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .map_or(false, |n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    {
        return Err("Reserved Windows file name");
    }
    Ok(())
}

/// Validate the relative names that will become Windows FILEDESCRIPTORW entries.
/// A directory is declared before its children; Explorer receives no absolute paths.
pub fn validate_entries(entries: &[FileDragEntry]) -> Result<(), &'static str> {
    if entries.is_empty() || entries.len() > MAX_ENTRIES {
        return Err("Invalid number of dragged items");
    }
    let mut total = 0;
    let mut declared = HashMap::with_capacity(entries.len());
    for entry in entries {
        let name = &entry.name;
        if name.len() > MAX_NAME_BYTES - total || name.encode_utf16().count() >= 260 {
            return Err("Dragged file names exceed the Windows descriptor limit");
        }
        total += name.len();
        if (entry.directory && entry.size != 0) || entry.size > i64::MAX as u64 {
            return Err("Invalid dragged file size");
        }
        for part in name.split('\\') {
            validate_component(part)?;
        }
        let key = name.to_lowercase();
        if let Some((parent, _)) = key.rsplit_once('\\') {
            if declared.get(parent) != Some(&true) {
                return Err("Dragged file has no matching directory");
            }
        }
        if declared.insert(key, entry.directory).is_some() {
            return Err("Duplicate dragged file name");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, directory: bool) -> FileDragEntry {
        FileDragEntry {
            name: name.into(),
            directory,
            ..Default::default()
        }
    }

    #[test]
    fn ordinary_files_and_empty_directories() {
        let entries = [
            entry("工作", true),
            entry("工作\\empty", true),
            entry("工作\\résumé.txt", false),
        ];
        assert_eq!(validate_entries(&entries), Ok(()));
    }

    #[test]
    fn invalid_shell_destinations_are_refused() {
        for name in [
            "",
            "..\\other",
            "C:\\a",
            "\\\\server\\x",
            "dir/file",
            "x:stream",
            "COM¹.txt",
            "nul .txt",
            "a.",
            "unlisted\\x",
        ] {
            assert!(validate_entries(&[entry(name, false)]).is_err(), "{}", name);
        }
        assert!(validate_entries(&[entry("a", false), entry("A", false)]).is_err());
        assert!(validate_entries(&[entry("a", false), entry("a\\b", false)]).is_err());
    }
}
