use std::path::{Path, PathBuf};
use std::sync::Arc;

use remuxkit_core::error::Error;
use remuxkit_core::probe::MediaInfo;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "mov", "webm", "ts", "m2ts", "mts", "avi", "wmv", "flv",
];

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

/// Walk `dirs` depth-first in sorted order, handing each directory's video
/// files (sorted) to `emit` as they are found
pub fn find_videos(dirs: &[PathBuf], mut emit: impl FnMut(Vec<PathBuf>) -> bool) {
    // a stack: the last pushed is visited next, so push in reverse
    let mut pending: Vec<PathBuf> = dirs.iter().rev().cloned().collect();

    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };

        let mut files = Vec::new();
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => subdirs.push(path),
                Ok(t) if t.is_file() && is_video(&path) => files.push(path),
                _ => {}
            }
        }

        subdirs.sort();
        pending.extend(subdirs.into_iter().rev());

        if !files.is_empty() {
            files.sort();

            if !emit(files) {
                return;
            }
        }
    }
}

/// Stable identity of an open file
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(u64);

#[derive(Debug)]
pub struct FileEntry {
    pub id: FileId,
    pub path: PathBuf,
    pub probe: Probe,
}

#[derive(Debug)]
pub enum Probe {
    Pending,
    Ready(MediaInfo),
    Failed(Arc<Error>),
}

impl FileEntry {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }
}

#[derive(Debug, Default)]
pub struct Files {
    entries: Vec<FileEntry>,
    next_id: u64,
}

impl Files {
    /// Open `path`, or find it if it is already open. `true` when new
    pub fn open(&mut self, path: PathBuf) -> (FileId, bool) {
        if let Some(existing) = self.entries.iter().find(|f| f.path == path) {
            return (existing.id, false);
        }

        let id = FileId(self.next_id);
        self.next_id += 1;
        self.entries.push(FileEntry {
            id,
            path,
            probe: Probe::Pending,
        });
        (id, true)
    }

    pub fn get(&self, id: FileId) -> Option<&FileEntry> {
        self.entries.iter().find(|f| f.id == id)
    }

    pub fn get_mut(&mut self, id: FileId) -> Option<&mut FileEntry> {
        self.entries.iter_mut().find(|f| f.id == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries.iter()
    }
}
