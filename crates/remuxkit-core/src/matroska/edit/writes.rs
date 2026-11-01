use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use super::super::Error;
use super::super::attachments::stream;

/// A drive writes a block of this many bytes whole or not at all
const ATOMIC_BLOCK: u64 = 512;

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

impl Piece {
    pub(super) fn length(&self) -> u64 {
        match self {
            Piece::Bytes(bytes) => bytes.len() as u64,
            Piece::Kept { length, .. } | Piece::Attached { length, .. } => *length,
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
    let mut source = File::open(path)?;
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
            put(file, &mut source, piece)?;
            bytes += piece.length();
            progress(bytes as f32 / total as f32);
        }

        *written += 1;
    }

    Ok(())
}

/// Writes `piece` where `file` is. `source` reads the edited file
fn put(file: &mut File, source: &mut File, piece: &Piece) -> Result<(), Error> {
    let mut unused = crc32fast::Hasher::new();
    match piece {
        Piece::Bytes(bytes) => file.write_all(bytes)?,
        Piece::Kept { from, length } => {
            source.seek(SeekFrom::Start(*from))?;
            stream(source, file, *length, &mut unused)?;
        }
        Piece::Attached { path, length } => {
            let named = |error: io::Error| {
                let path = path.display();
                Error::Io(io::Error::new(error.kind(), format!("{path}: {error}")))
            };
            let mut attached = File::open(path).map_err(named)?;
            stream(&mut attached, file, *length, &mut unused)?;
        }
    }

    Ok(())
}
