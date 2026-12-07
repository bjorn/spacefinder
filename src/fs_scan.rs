use crate::category::FileCategory;
use crate::i18n::tr;
use chrono::{DateTime, Local};
use humansize::{BINARY, format_size};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Allocated size in bytes, calculated from the Unix count of 512-byte blocks.
#[cfg(unix)]
pub fn on_disk_bytes(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks().saturating_mul(512)
}

/// File length in bytes, used on platforms without Unix block counts.
#[cfg(not(unix))]
pub fn on_disk_bytes(meta: &fs::Metadata) -> u64 {
    meta.len()
}

/// A file's size comes from its metadata. A directory starts as
/// `Calculating` until a cached total or a scan result is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeState {
    /// No size is available yet.
    Calculating,
    /// Size is known in bytes.
    Known(u64),
    /// Could not be determined (e.g. permission denied walking the subtree).
    Unknown(ErrorKind),
}

impl SizeState {
    pub fn display_text(self) -> String {
        match self {
            Self::Known(bytes) => format_size(bytes, BINARY),
            Self::Calculating => "…".into(),
            Self::Unknown(ErrorKind::PermissionDenied) => tr("Access denied"),
            Self::Unknown(ErrorKind::NotFound) => tr("Not found"),
            Self::Unknown(_) => tr("Read error"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// File size from [`on_disk_bytes`]. Directories store zero here and
    /// carry their recursive total in `size_state`.
    pub size: u64,
    /// For directories, this tracks the recursive size computation. For
    /// files it is always `Known(size)`.
    pub size_state: SizeState,
    pub modified: SystemTime,
    pub hidden: bool,
    /// File-type category for color-coding. `None` for directories,
    /// which render with a neutral color.
    pub category: Option<FileCategory>,
}

impl Entry {
    /// Best-known size in bytes, or zero for a directory without a total.
    pub fn effective_size(&self) -> u64 {
        match self.size_state {
            SizeState::Known(n) => n,
            _ => self.size,
        }
    }

    pub fn size_text(&self) -> String {
        if self.is_dir {
            self.size_state.display_text()
        } else {
            format_size(self.size, BINARY)
        }
    }

    pub fn modified_text(&self) -> String {
        let dt: DateTime<Local> = self.modified.into();
        dt.format("%b %-d, %Y %H:%M").to_string()
    }
}

pub fn scan(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy().to_string();
        let hidden = name.starts_with('.');
        let Ok(meta) = entry.metadata() else { continue };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { on_disk_bytes(&meta) };
        let size_state = if is_dir {
            SizeState::Calculating
        } else {
            SizeState::Known(size)
        };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let category = if is_dir {
            None
        } else {
            Some(FileCategory::from_path(&path))
        };
        out.push(Entry {
            name,
            path,
            is_dir,
            size,
            size_state,
            modified,
            hidden,
            category,
        });
    }
    Ok(out)
}

/// Sum up the known sizes across a slice of entries, reporting whether any of
/// them still have a pending or failed size lookup. The boolean is true if any
/// entry is still `Calculating` or `Unknown`, which the caller uses to append a
/// trailing `+` to the formatted total.
pub fn total_known_sizes(entries: &[&Entry]) -> (u64, bool) {
    let mut sum: u64 = 0;
    let mut any_unknown = false;
    for e in entries {
        match e.size_state {
            SizeState::Known(n) => sum = sum.saturating_add(n),
            SizeState::Calculating | SizeState::Unknown(_) => any_unknown = true,
        }
    }
    (sum, any_unknown)
}

#[derive(Copy, Clone)]
pub enum SortCol {
    Name,
    Modified,
    Size,
}

impl SortCol {
    pub fn from_int(i: i32) -> Self {
        match i {
            1 => Self::Modified,
            2 => Self::Size,
            _ => Self::Name,
        }
    }
}
