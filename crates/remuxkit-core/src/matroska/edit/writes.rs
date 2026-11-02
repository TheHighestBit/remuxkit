use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use super::super::Error;

/// A drive writes a block of this many bytes whole or not at all
const ATOMIC_BLOCK: u64 = 512;

/// The most bytes a write puts into the file at once
const COPY_PART: u64 = 1 << 20;

/// Bytes a write puts into the file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Piece {
    Bytes(Vec<u8>),
    /// Bytes of the edited file that no earlier write changes
    Kept {
        from: u64,
        length: u64,
    },
    /// The whole file at `path`, `length` bytes long
    Attached {
        path: PathBuf,
        length: u64,
    },
}

/// Where the bytes of pieces come from
pub(super) trait PieceSource {
    /// Reads the edited file from `at` into `buf`
    fn read_kept(&mut self, at: u64, buf: &mut [u8]) -> io::Result<usize>;

    fn attached_files(&mut self) -> &mut AttachedFiles;
}

/// The files attached pieces read, each opened once
#[derive(Debug, Default)]
pub(super) struct AttachedFiles(HashMap<PathBuf, File>);

impl AttachedFiles {
    /// The file at `path`. An error names it
    fn open(&mut self, path: &Path) -> io::Result<&mut File> {
        match self.0.entry(path.to_owned()) {
            Entry::Occupied(file) => Ok(file.into_mut()),
            Entry::Vacant(vacant) => {
                let file = File::open(path).map_err(|error| {
                    let path = path.display();
                    io::Error::new(error.kind(), format!("{path}: {error}"))
                })?;
                Ok(vacant.insert(file))
            }
        }
    }
}

impl Piece {
    pub(super) fn length(&self) -> u64 {
        match self {
            Piece::Bytes(bytes) => bytes.len() as u64,
            Piece::Kept { length, .. } | Piece::Attached { length, .. } => *length,
        }
    }

    /// Reads the piece's bytes from `offset` into `buf`, up to its end.
    /// Returns how many it read
    pub(super) fn read_at(
        &self,
        offset: u64,
        buf: &mut [u8],
        source: &mut dyn PieceSource,
    ) -> io::Result<usize> {
        let buf_len = buf.len().min(self.length().saturating_sub(offset) as usize);
        let buf = &mut buf[..buf_len];
        match self {
            Piece::Bytes(bytes) => {
                buf.copy_from_slice(&bytes[offset as usize..][..buf_len]);
                Ok(buf_len)
            }
            Piece::Kept { from, .. } => source.read_kept(from + offset, buf),
            Piece::Attached { path, .. } => {
                let file = source.attached_files().open(path)?;
                file.seek(SeekFrom::Start(offset))?;
                file.read(buf)
            }
        }
    }
}

pub(super) fn in_one_block(at: u64, length: u64) -> bool {
    length == 0 || at / ATOMIC_BLOCK == (at + length - 1) / ATOMIC_BLOCK
}

/// Pieces written one after another from `at`
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Write {
    pub(super) at: u64,
    pub(super) pieces: Vec<Piece>,
}

impl Write {
    pub(super) fn length(&self) -> u64 {
        self.pieces.iter().map(Piece::length).sum()
    }
}

/// What an edit does to the file, in order
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Step {
    Write(Write),
    /// The writes so far reach the drive before any after it
    Sync,
    /// Cuts the file to this length
    Truncate(u64),
}

/// The steps of an edit
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) steps: Vec<Step>,
    /// Undoes the bytes appended past the file's end on a failure
    pub(super) cut_back: Option<CutBack>,
}

/// The file's length before the edit, and how many writes come before the
/// first that lists what lies past it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CutBack {
    pub(super) length: u64,
    pub(super) unlisted_writes: usize,
}

impl Plan {
    /// Adds `writes`, then a sync. Adds nothing for no writes
    pub(super) fn add_phase(&mut self, writes: Vec<Write>) {
        if writes.is_empty() {
            return;
        }

        self.steps.extend(writes.into_iter().map(Step::Write));
        self.steps.push(Step::Sync);
    }

    pub(super) fn writes(&self) -> impl Iterator<Item = &Write> {
        self.steps.iter().filter_map(|step| match step {
            Step::Write(write) => Some(write),
            Step::Sync | Step::Truncate(_) => None,
        })
    }
}

/// The edited file on disk as pieces read it
struct OnDisk {
    file: File,
    attached: AttachedFiles,
}

impl PieceSource for OnDisk {
    fn read_kept(&mut self, at: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read(buf)
    }

    fn attached_files(&mut self) -> &mut AttachedFiles {
        &mut self.attached
    }
}

/// Carries out `plan` on the file at `path`. `progress` hears the share of
/// the bytes written. A failure before anything lists the bytes appended
/// past the file's end cuts them off again
pub(super) fn apply(path: &Path, plan: &Plan, progress: &mut dyn FnMut(f32)) -> Result<(), Error> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut written = 0;
    let applied = apply_steps(&mut file, path, plan, progress, &mut written);
    if let (Err(_), Some(cut_back)) = (&applied, plan.cut_back)
        && written <= cut_back.unlisted_writes
    {
        // the failure that stopped the edit is the one to report
        let _ = file.set_len(cut_back.length);
    }

    applied
}

/// `apply` on the opened `file`. `written` counts the writes done
fn apply_steps(
    file: &mut File,
    path: &Path,
    plan: &Plan,
    progress: &mut dyn FnMut(f32),
    written: &mut usize,
) -> Result<(), Error> {
    let mut on_disk = OnDisk {
        file: File::open(path)?,
        attached: AttachedFiles::default(),
    };
    let total: u64 = plan.writes().map(Write::length).sum::<u64>().max(1);
    let mut bytes = 0;
    for step in &plan.steps {
        let write = match step {
            Step::Sync => {
                file.sync_data()?;
                continue;
            }
            Step::Truncate(length) => {
                file.set_len(*length)?;
                continue;
            }
            Step::Write(write) => write,
        };

        file.seek(SeekFrom::Start(write.at))?;
        for piece in &write.pieces {
            put(file, &mut on_disk, piece)?;
            bytes += piece.length();
            progress(bytes as f32 / total as f32);
        }

        *written += 1;
    }

    Ok(())
}

/// Writes `piece` where `file` is
fn put(file: &mut File, on_disk: &mut OnDisk, piece: &Piece) -> Result<(), Error> {
    let mut part = vec![0; COPY_PART.min(piece.length()) as usize];
    let mut offset = 0;
    while offset < piece.length() {
        let read = piece.read_at(offset, &mut part, on_disk)?;
        if read == 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "a file ends before the bytes read from it",
            )));
        }

        file.write_all(&part[..read])?;
        offset += read as u64;
    }

    Ok(())
}
