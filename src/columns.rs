//! Icicle columns view layout.
//!
//! The root fills column zero. Each directory's children divide its span
//! in the next column in proportion to their sizes. Slint scales these
//! fractional positions to the current view height.
//!
//! The layout reads file sizes with [`crate::fs_scan::on_disk_bytes`] and
//! uses cached recursive totals for child directories. A directory with
//! no fresh total gets no cell. Later size updates trigger a new layout.
//! Traversal stops at [`VISIBLE_COLUMNS`] or when a cell is too thin to draw.

use crate::category::FileCategory;
use crate::dir_size::lookup_cached_size;
use crate::fs_scan::SizeState;
use humansize::{BINARY, format_size};
use std::fs;
use std::path::{Path, PathBuf};

/// How many columns the view renders at once. Anything deeper than this
/// is cut off; the user zooms into a subtree to see its descendants.
pub const VISIBLE_COLUMNS: usize = 5;

/// Any cell whose vertical span is smaller than this fraction of the
/// full column height is skipped. At a typical 800 px column this is
/// about one logical pixel, which keeps rendering cheap and avoids
/// pushing invisible cells into the Slint model when a subtree has
/// thousands of tiny entries.
const MIN_RENDERABLE_FRAC: f32 = 1.0 / 800.0;

/// A positioned cell in the icicle layout. Mirrors the Slint
/// `ColumnCell` struct (see `ui/columns_view.slint`), but carries an
/// owned `PathBuf` rather than the Slint `string` form so callers can
/// pass it back through path APIs without reparsing.
///
/// `y_start` and `y_end` are fractions in `[0.0, 1.0]` of the column's
/// usable height. The Slint side applies the live height to produce
/// pixels.
#[derive(Debug, Clone)]
pub struct LaidCell {
    pub col: usize,
    pub name: String,
    pub size_text: String,
    pub is_dir: bool,
    pub y_start: f32,
    pub y_end: f32,
    pub path: PathBuf,
    pub pending: bool,
    pub is_root: bool,
    /// File-type category for color-coding, mirroring `Entry::category`.
    /// `None` for directories, which keep the neutral fill.
    pub category: Option<FileCategory>,
}

/// Quick snapshot of a directory entry for layout. We only need the
/// basics; the fuller `fs_scan::Entry` is not reused because this code
/// path also runs at deeper levels where we never scanned the parent
/// into the controller's `entries` list.
struct RawChild {
    name: String,
    path: PathBuf,
    is_dir: bool,
    /// File size from metadata, or the directory's cached total (zero on a miss).
    size: u64,
    /// Directory without a fresh cached total.
    pending: bool,
    /// File-type category. `None` for directories.
    category: Option<FileCategory>,
}

/// Expand the visible part of a subtree into the new root's coordinate
/// system while the worker lays out newly visible descendants.
pub fn zoom_into(cells: &[LaidCell], path: &Path) -> Vec<LaidCell> {
    let Some(root) = cells.iter().find(|c| c.is_dir && c.path == path) else {
        return Vec::new();
    };
    let span = root.y_end - root.y_start;
    cells
        .iter()
        .filter(|c| c.path.starts_with(path))
        .cloned()
        .map(|mut c| {
            c.col -= root.col;
            c.is_root = c.col == 0;
            c.y_start = (c.y_start - root.y_start) / span;
            c.y_end = (c.y_end - root.y_start) / span;
            c
        })
        .collect()
}

fn read_children(parent: &Path, show_hidden: bool) -> Vec<RawChild> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir(parent) else {
        return out;
    };
    for entry in dir.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let is_dir = meta.is_dir();
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let (size, pending) = if is_dir {
            match lookup_cached_size(&path) {
                Some(n) => (n, false),
                None => (0, true),
            }
        } else {
            (crate::fs_scan::on_disk_bytes(&meta), false)
        };
        let category = if is_dir {
            None
        } else {
            Some(FileCategory::from_path(&path))
        };
        out.push(RawChild {
            name,
            path,
            is_dir,
            size,
            pending,
            category,
        });
    }
    out
}

/// Build the complete flat cell list for `root` in fractional
/// coordinates. `y_start` and `y_end` on every emitted cell are in
/// `[0.0, 1.0]` relative to the column's usable height; the Slint side
/// multiplies them by its live inner height to place cells. The output
/// always contains exactly one col-0 cell for the root; deeper columns
/// may be sparse.
///
/// When `show_hidden` is false, only non-hidden children share the
/// parent's span. Directory size labels still include hidden contents.
pub fn lay_out(root: &Path, show_hidden: bool, root_size: SizeState) -> Vec<LaidCell> {
    let mut cells = Vec::new();

    let root_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());
    cells.push(LaidCell {
        col: 0,
        name: root_name,
        size_text: root_size.display_text(),
        is_dir: true,
        y_start: 0.0,
        y_end: 1.0,
        path: root.to_path_buf(),
        pending: root_size == SizeState::Calculating,
        is_root: true,
        category: None,
    });

    lay_out_children(root, 0.0, 1.0, 1, show_hidden, &mut cells);
    cells
}

/// Recursive helper. `depth` is the target column for the children of
/// `parent_path`. Bails out at `VISIBLE_COLUMNS`. `y_start` and `y_end`
/// are fractions of the column's usable height.
fn lay_out_children(
    parent_path: &Path,
    y_start: f32,
    y_end: f32,
    depth: usize,
    show_hidden: bool,
    cells: &mut Vec<LaidCell>,
) {
    if depth >= VISIBLE_COLUMNS {
        return;
    }
    let span = y_end - y_start;
    if span < MIN_RENDERABLE_FRAC {
        return;
    }

    let mut entries = read_children(parent_path, show_hidden);
    // Sort largest-first for visual clarity and deterministic ordering.
    entries.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));

    entries.retain(|e| e.size > 0 || e.pending);

    let total: u64 = entries.iter().map(|e| e.size).sum();
    if total == 0 {
        return;
    }

    let mut cursor = y_start;
    for e in entries {
        if e.size == 0 {
            continue;
        }
        let frac = e.size as f32 / total as f32;
        let h = span * frac;
        let cell_y_end = (cursor + h).min(y_end);
        if h < MIN_RENDERABLE_FRAC {
            // Too small to render. Advance the cursor so siblings
            // remain proportional, but push no cell and do not recurse.
            cursor = cell_y_end;
            continue;
        }
        cells.push(LaidCell {
            col: depth,
            name: e.name.clone(),
            size_text: format_cell_size(e.size, e.pending),
            is_dir: e.is_dir,
            y_start: cursor,
            y_end: cell_y_end,
            path: e.path.clone(),
            pending: e.pending,
            is_root: false,
            category: e.category,
        });
        if e.is_dir {
            lay_out_children(&e.path, cursor, cell_y_end, depth + 1, show_hidden, cells);
        }
        cursor = cell_y_end;
    }
}

fn format_cell_size(size: u64, pending: bool) -> String {
    if pending && size == 0 {
        "…".to_string()
    } else if pending {
        format!("{}+", format_size(size, BINARY))
    } else {
        format_size(size, BINARY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_cell_always_spans_full_view() {
        // A root whose size is still being calculated gets the full span.
        let dir = std::env::temp_dir();
        let cells = lay_out(&dir, true, SizeState::Calculating);
        assert!(!cells.is_empty(), "lay_out must always emit the root cell");
        let root = &cells[0];
        assert_eq!(root.col, 0);
        assert_eq!(root.y_start, 0.0);
        assert!((root.y_end - 1.0).abs() < 1e-6);
        assert!(root.is_root);
        assert!(root.is_dir);
    }

    #[test]
    fn cells_stay_within_unit_interval() {
        let dir = std::env::temp_dir();
        let cells = lay_out(&dir, true, SizeState::Calculating);
        for c in &cells {
            assert!(c.y_start >= 0.0);
            assert!(c.y_end <= 1.0 + 1e-5);
            assert!(c.y_end >= c.y_start);
        }
    }

    /// Build a small fixture tree and check that dot-files are filtered
    /// out iff `show_hidden == false`. We write a regular file and a
    /// hidden file; both carry non-zero bytes so the layout math has a
    /// positive `total` and actually considers them for emission.
    #[test]
    fn hidden_entries_filtered_when_show_hidden_false() {
        let base = std::env::temp_dir().join(format!(
            "space-col-hidden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&base).expect("create fixture dir");
        fs::write(base.join("visible.txt"), b"visible content bytes").expect("write visible");
        fs::write(base.join(".hidden.txt"), b"hidden content bytes").expect("write hidden");

        let hidden_off = lay_out(&base, false, SizeState::Calculating);
        let names_off: Vec<&str> = hidden_off.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names_off.contains(&"visible.txt"),
            "visible.txt must appear with show_hidden=false, got {:?}",
            names_off
        );
        assert!(
            !names_off.contains(&".hidden.txt"),
            ".hidden.txt must NOT appear with show_hidden=false, got {:?}",
            names_off
        );

        let hidden_on = lay_out(&base, true, SizeState::Calculating);
        let names_on: Vec<&str> = hidden_on.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names_on.contains(&".hidden.txt"),
            ".hidden.txt must appear with show_hidden=true, got {:?}",
            names_on
        );

        let _ = fs::remove_dir_all(&base);
    }
}
