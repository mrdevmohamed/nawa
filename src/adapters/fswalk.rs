//! Shared sorted directory walks.
//!
//! The staged package tree (`pkgdir`) is walked by lint, slim (cleanup/split/
//! strip) and archive in the same sorted order. This module centralises the
//! `WalkDir::new(root).sort_by_file_name()` pattern so a change to sorting or
//! error handling (e.g. `follow_links`) is made once.

use std::path::Path;

/// All entries under `root` (excluding `root` itself) in lexicographic file-name
/// order, with walk errors skipped. Matches the `lint` / `slim` passes that
/// silently ignore a disappearing file mid-build.
#[inline]
pub(crate) fn entries_sorted_ok(root: &Path) -> Vec<walkdir::DirEntry> {
    walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_map(|e| e.ok())
        .collect()
}

/// Entries of a single directory (non-recursive), read errors skipped.
/// For callers that already treat a missing/unreadable directory as "no
/// entries" (optional state dirs). Callers that must fail on a permission
/// error keep `std::fs::read_dir(...)?` instead — do not route those here.
#[inline]
pub(crate) fn read_dir_ok(dir: &Path) -> Vec<std::fs::DirEntry> {
    match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Sorted `Result` entries (errors preserved) for callers that fail on a walk
/// error (e.g. `archive` where a permission error should abort the build).
#[inline]
pub(crate) fn entries_sorted(
    root: &Path,
) -> Vec<std::result::Result<walkdir::DirEntry, walkdir::Error>> {
    walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .collect()
}
