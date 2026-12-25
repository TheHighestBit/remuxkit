use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use crate::MATROSKA_READ_BUFFER;
use crate::dovi::{PROGRESS_STEPS, Progress};

/// How often the watcher of a step's children looks at the cancel
const CANCEL_POLL: Duration = Duration::from_millis(20);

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

/// What the reads of a step's sources hear and tell
pub(crate) struct Watch<'a> {
    cancel: &'a AtomicBool,
    progress: RefCell<Progress<'a>>,
    /// Whether a read's place tells the progress. It does while the
    /// clusters are read, from the first to the last, and not while the
    /// read jumps about the file for what lies beside them
    pub(crate) telling: Cell<bool>,
    /// The bytes told of so far, over every file the step reads
    told: Cell<u64>,
    /// The children whose output the step's reads wait on, which a cancel
    /// kills. `None` where nothing kills them
    killed: Option<&'a KilledAtCancel>,
}

impl<'a> Watch<'a> {
    /// The watch of a step that reads `len` bytes in all: the lengths of
    /// its files, a file counted once for each time it is read through. It
    /// tells nothing until `telling` is set
    pub(crate) fn new(
        cancel: &'a AtomicBool,
        len: u64,
        progress: &'a mut dyn FnMut(f32),
    ) -> Watch<'a> {
        Watch {
            cancel,
            progress: RefCell::new(Progress::new(len, progress)),
            telling: Cell::new(false),
            told: Cell::new(0),
            killed: None,
        }
    }

    /// The watch, whose step's children that `children` holds are killed
    /// at a cancel
    pub(crate) fn killing(self, children: &'a KilledAtCancel) -> Watch<'a> {
        Watch {
            killed: Some(children),
            ..self
        }
    }

    /// Has `child` killed at a cancel, where the step's children are. A
    /// read of its output that waits for ever then ends
    pub(crate) fn kill_at_cancel(&self, child: &Arc<Mutex<Child>>) {
        if let Some(killed) = self.killed {
            killed.add(child);
        }
    }

    /// Fails once the step is cancelled
    pub(crate) fn hear(&self) -> io::Result<()> {
        match self.cancel.load(Relaxed) {
            true => Err(io::Error::other(CancelHeard)),
            false => Ok(()),
        }
    }

    /// Tells that a read came `bytes` further into its file than any
    /// before it
    pub(crate) fn tell(&self, bytes: u64) {
        let told = self.told.get().saturating_add(bytes);
        self.told.set(told);
        self.progress.borrow_mut().at(told);
    }

    /// Makes the bytes the step reads `len` in all. For a step that learns
    /// only from its files which of them it reads through
    pub(crate) fn reads_in_all(&self, len: u64) {
        self.progress.borrow_mut().of(len);
    }

    /// Tells that every byte is read
    pub(crate) fn tell_the_end(&self) {
        self.progress.borrow_mut().at(u64::MAX);
    }
}

/// The children of a step whose output its reads wait on. A read of a pipe
/// on which a child writes nothing hears no cancel. A thread of its own
/// kills each child at a cancel, and the read ends
#[derive(Default)]
pub(crate) struct KilledAtCancel {
    children: Mutex<Vec<Weak<Mutex<Child>>>>,
}

impl KilledAtCancel {
    fn add(&self, child: &Arc<Mutex<Child>>) {
        let mut children = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        children.push(Arc::downgrade(child));
    }

    /// Kills each child once `cancel` is set. Returns then, or once the
    /// sender of `ended` is dropped. A child added later is not killed. A
    /// read hears the cancel itself before it waits on such a child
    pub(crate) fn kill_at_cancel(&self, cancel: &AtomicBool, ended: &Receiver<()>) {
        while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(CANCEL_POLL) {
            if cancel.load(Relaxed) {
                let children = self.children.lock().unwrap_or_else(PoisonError::into_inner);
                for child in children.iter().filter_map(Weak::upgrade) {
                    let _ = child.lock().unwrap_or_else(PoisonError::into_inner).kill();
                }
                return;
            }
        }
    }
}

/// A file a step reads. Each read of its bytes hears the cancel and tells
/// its place, so both hold for a track of few blocks too: the reader gives
/// nothing while it passes over the blocks of the other tracks
pub(crate) struct Watched<'w, 'a> {
    file: File,
    at: u64,
    /// The furthest byte of the file told of. A read that goes back, as
    /// one past damage does, tells nothing
    furthest: u64,
    /// Whether the file's reads tell no place
    untold: Cell<bool>,
    watch: &'w Watch<'a>,
}

impl<'w, 'a> Watched<'w, 'a> {
    /// `file`, read from its start under `watch`
    pub(crate) fn new(file: File, watch: &'w Watch<'a>) -> Watched<'w, 'a> {
        Watched {
            file,
            at: 0,
            furthest: 0,
            untold: Cell::new(false),
            watch,
        }
    }

    /// Makes the file's reads tell no place from here on. They still hear
    /// the cancel. For a file whose read jumps from one block to the next
    /// and so says nothing of how far its step has come
    pub(crate) fn tell_nothing(&self) {
        self.untold.set(true);
    }

    /// Tells the read's place once it is further than any before it
    fn tell(&mut self) {
        if self.untold.get() {
            return;
        }

        if self.watch.telling.get() && self.at > self.furthest {
            self.watch.tell(self.at - self.furthest);
            self.furthest = self.at;
        }
    }
}

/// The read buffer of a watched Matroska file of `len` bytes. Each read
/// tells the progress once, so a read takes one step of the progress at
/// most. Else the progress of a slow encode of a small file would stand
/// still and jump
pub(crate) fn watched_read_buffer(len: u64) -> usize {
    let step = usize::try_from(len / u64::from(PROGRESS_STEPS));

    step.map_or(MATROSKA_READ_BUFFER, |step| step.min(MATROSKA_READ_BUFFER))
}

impl Read for Watched<'_, '_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.watch.hear()?;
        let read = self.file.read(bytes)?;
        self.at += read as u64;
        self.tell();

        Ok(read)
    }
}

impl Seek for Watched<'_, '_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.watch.hear()?;
        self.at = self.file.seek(to)?;
        self.tell();

        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_of(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();

        file
    }

    /// A reader of few blocks seeks from one to the next and reads little,
    /// so a seek hears the cancel as a read does
    #[test]
    fn a_seek_and_a_read_hear_the_cancel() {
        let cancel = AtomicBool::new(false);
        let mut progress = |_: f32| {};
        let watch = Watch::new(&cancel, 8, &mut progress);
        let mut watched = Watched::new(file_of(b"01234567"), &watch);
        assert_eq!(watched.seek(SeekFrom::Start(4)).unwrap(), 4);
        let mut byte = [0];
        watched.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"4");

        cancel.store(true, Relaxed);
        let stopped = watched.seek(SeekFrom::Start(0)).unwrap_err();
        assert!(heard_a_cancel(&stopped));
        let stopped = watched.read(&mut byte).unwrap_err();
        assert!(heard_a_cancel(&stopped));
    }

    #[test]
    fn a_read_of_a_small_file_takes_one_step_of_the_progress_at_most() {
        assert_eq!(watched_read_buffer(200 << 20), 1 << 20);
        assert_eq!(watched_read_buffer(80 << 30), MATROSKA_READ_BUFFER);
    }

    /// Each file tells how much further its read came, and the watch adds
    /// the files up. A file that is told to tell nothing adds nothing, and
    /// the end is told whatever was read
    #[test]
    fn the_files_of_a_step_tell_their_places_between_them() {
        let cancel = AtomicBool::new(false);
        let told = RefCell::new(Vec::new());
        let mut progress = |share: f32| told.borrow_mut().push(share);
        let watch = Watch::new(&cancel, 16, &mut progress);
        let mut first = Watched::new(file_of(b"01234567"), &watch);
        let mut second = Watched::new(file_of(b"01234567"), &watch);
        let mut half = [0; 4];

        // nothing is told until the step says so
        first.read_exact(&mut half).unwrap();
        assert_eq!(*told.borrow(), [0.0f32; 0]);
        watch.telling.set(true);
        first.read_exact(&mut half).unwrap();
        second.read_exact(&mut half).unwrap();
        // a read that goes back tells nothing
        first.seek(SeekFrom::Start(0)).unwrap();
        assert_eq!(*told.borrow(), [0.5, 0.75]);

        // the second file's read jumps about, and the step reads the first
        // one through
        second.tell_nothing();
        watch.reads_in_all(8);
        second.read_exact(&mut half).unwrap();
        assert_eq!(*told.borrow(), [0.5, 0.75]);
        watch.tell_the_end();
        assert_eq!(told.borrow().last(), Some(&1.0));
    }
}
