use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::dovi::Progress;

/// What a read of a source fails with once its step is cancelled
#[derive(Debug, thiserror::Error)]
#[error("the step was cancelled")]
struct CancelHeard;

/// Whether `error` is a read's that heard a cancel
pub(crate) fn heard_a_cancel(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<CancelHeard>())
}

/// What the read of a source hears and tells
pub(crate) struct Watch<'a> {
    pub(crate) cancel: &'a AtomicBool,
    pub(crate) progress: RefCell<Progress<'a>>,
    /// Whether the read's place tells the progress. It does while the
    /// clusters are read, from the first to the last, and not while the
    /// read jumps about the file for what lies beside them
    pub(crate) telling: Cell<bool>,
    /// The furthest byte told of. A read that goes back, as one past
    /// damage does, tells nothing
    pub(crate) furthest: Cell<u64>,
}

impl Watch<'_> {
    /// Fails once the step is cancelled
    fn hear(&self) -> io::Result<()> {
        match self.cancel.load(Relaxed) {
            true => Err(io::Error::other(CancelHeard)),
            false => Ok(()),
        }
    }

    /// Tells that the read stands at byte `at`
    fn tell(&self, at: u64) {
        if self.telling.get() && at > self.furthest.get() {
            self.furthest.set(at);
            self.progress.borrow_mut().at(at);
        }
    }
}

/// The file a step reads. Each read of its bytes hears the cancel
/// and tells its place, so both hold for a track of few blocks too: the
/// reader gives nothing while it passes over the blocks of the other
/// tracks
pub(crate) struct Watched<'w, 'a> {
    pub(crate) file: File,
    pub(crate) at: u64,
    pub(crate) watch: &'w Watch<'a>,
}

impl Read for Watched<'_, '_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.watch.hear()?;
        let read = self.file.read(bytes)?;
        self.at += read as u64;
        self.watch.tell(self.at);

        Ok(read)
    }
}

impl Seek for Watched<'_, '_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.watch.hear()?;
        self.at = self.file.seek(to)?;
        self.watch.tell(self.at);

        Ok(self.at)
    }
}
