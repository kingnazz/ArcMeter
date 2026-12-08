//! Source discovery. A full walk lists every directory; the cached walk used by the
//! polling fallback only re-lists directories whose mtime changed (a directory's
//! mtime changes when entries are created, removed or renamed in it), so an idle pass
//! over thousands of archived sessions costs one `stat` per directory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const MAX_DEPTH: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Any file with one of the extensions, up to [`MAX_DEPTH`] below a root.
    Extensions(&'static [&'static str]),
    /// Grok Build: `<root>/<project>/<session>/updates.jsonl` only.
    GrokSessions,
}

impl Layout {
    fn max_dir_depth(self) -> usize {
        match self {
            Self::Extensions(_) => MAX_DEPTH,
            Self::GrokSessions => 2,
        }
    }

    pub fn accepts_file(self, path: &Path, depth: usize) -> bool {
        match self {
            Self::Extensions(extensions) => {
                depth <= MAX_DEPTH
                    && path
                        .extension()
                        .and_then(|value| value.to_str())
                        .is_some_and(|value| {
                            extensions
                                .iter()
                                .any(|candidate| value.eq_ignore_ascii_case(candidate))
                        })
            }
            Self::GrokSessions => {
                depth == 3
                    && path.file_name().and_then(|value| value.to_str()) == Some("updates.jsonl")
            }
        }
    }

    /// Whether a path reported by a filesystem watcher belongs to this layout.
    pub fn accepts_relative(self, root: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let depth = relative.components().count();
        depth > 0 && self.accepts_file(path, depth)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CachedDir {
    mtime_ns: i128,
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct DirCache {
    dirs: HashMap<PathBuf, CachedDir>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DiscoveryStats {
    pub dirs_listed: usize,
    pub dirs_reused: usize,
}

fn mtime_ns(metadata: &fs::Metadata) -> i128 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |value| value.as_nanos() as i128)
}

/// Lists accepted files below `roots`. With `cache`, unchanged directories are not
/// re-listed; without it every directory is read (full reconciliation).
pub fn discover(
    roots: &[PathBuf],
    layout: Layout,
    mut cache: Option<&mut DirCache>,
    stats: &mut DiscoveryStats,
) -> Vec<PathBuf> {
    let mut output = BTreeMap::<String, PathBuf>::new();
    let mut visited = HashSet::new();
    let mut live_dirs = HashSet::new();
    for root in roots {
        walk(
            root,
            0,
            layout,
            &mut cache,
            &mut visited,
            &mut live_dirs,
            &mut output,
            stats,
        );
    }
    if let Some(cache) = cache {
        cache.dirs.retain(|path, _| live_dirs.contains(path));
    }
    output.into_values().collect()
}

#[allow(clippy::too_many_arguments)]
fn walk(
    dir: &Path,
    depth: usize,
    layout: Layout,
    cache: &mut Option<&mut DirCache>,
    visited: &mut HashSet<PathBuf>,
    live_dirs: &mut HashSet<PathBuf>,
    output: &mut BTreeMap<String, PathBuf>,
    stats: &mut DiscoveryStats,
) {
    if depth > layout.max_dir_depth() {
        return;
    }
    let Ok(metadata) = fs::metadata(dir) else {
        return;
    };
    if metadata.is_file() {
        // Only a root can be a file here; children are classified from listings.
        if depth == 0 && matches!(layout, Layout::Extensions(_)) && layout.accepts_file(dir, 1) {
            output.insert(dir.to_string_lossy().to_lowercase(), dir.to_path_buf());
        }
        return;
    }
    if !metadata.is_dir() {
        return;
    }
    // Symlink loops and duplicate roots are detected on the real path.
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    live_dirs.insert(dir.to_path_buf());
    let mtime = mtime_ns(&metadata);
    let listing = match cache.as_deref_mut().and_then(|cache| cache.dirs.get(dir)) {
        Some(cached) if cached.mtime_ns == mtime && mtime != 0 => {
            stats.dirs_reused += 1;
            cached.clone()
        }
        _ => {
            stats.dirs_listed += 1;
            let listing = list(dir, mtime);
            if let Some(cache) = cache.as_deref_mut() {
                cache.dirs.insert(dir.to_path_buf(), listing.clone());
            }
            listing
        }
    };
    for file in &listing.files {
        if layout.accepts_file(file, depth + 1) {
            output.insert(file.to_string_lossy().to_lowercase(), file.clone());
        }
    }
    for child in &listing.dirs {
        walk(
            child,
            depth + 1,
            layout,
            cache,
            visited,
            live_dirs,
            output,
            stats,
        );
    }
}

fn list(dir: &Path, mtime_ns: i128) -> CachedDir {
    let mut listing = CachedDir {
        mtime_ns,
        ..Default::default()
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return listing;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            listing.dirs.push(path);
        } else if file_type.is_file() {
            listing.files.push(path);
        } else if file_type.is_symlink() {
            match fs::metadata(&path) {
                Ok(target) if target.is_dir() => listing.dirs.push(path),
                Ok(target) if target.is_file() => listing.files.push(path),
                _ => {}
            }
        }
    }
    listing
}
