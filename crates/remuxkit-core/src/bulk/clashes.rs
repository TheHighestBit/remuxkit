//! The files that two jobs of a bulk edit would write over each other

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use crate::plan::PlanContext;
use crate::spec::{RemuxSpec, path_key};

/// A job whose files are compared with those of the others
#[derive(Debug, Clone, Copy)]
pub struct Job<'a> {
    pub spec: &'a RemuxSpec,
    pub context: &'a PlanContext,
}

impl Job<'_> {
    /// The container, or the input edited in place, and the files of the
    /// extractions
    fn files_written(&self) -> impl Iterator<Item = PathBuf> {
        let Job { spec, context } = *self;
        let container = (spec.destination.writes_container()).then(|| spec.target().to_owned());
        let extracted = (spec.extracts.iter()).flat_map(|e| e.files(spec, &context.sources));

        container.into_iter().chain(extracted)
    }
}

/// A file that one job writes and another writes or reads
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clash {
    /// The place of the job that writes the file, among the jobs compared
    pub writer: usize,
    pub other: usize,
    /// What the other job does with the file
    pub other_does: FileUse,
    /// The file as the writer names it
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileUse {
    Writes,
    Reads,
}

/// `two jobs write /media/show.mkv`
impl fmt::Display for Clash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        match self.other_does {
            FileUse::Writes => write!(f, "two jobs write {path}"),
            FileUse::Reads => write!(f, "one job writes over {path}, which another reads"),
        }
    }
}

impl Clash {
    /// Whether `job` is one of the two
    pub fn involves(&self, job: usize) -> bool {
        self.writer == job || self.other == job
    }
}

/// The files that a job of `jobs` writes and another one writes or reads,
/// extractions included. Paths are compared by name, as `same_path` does.
/// Every job with such a file is in a clash. A file with more than two jobs
/// is not listed for each pair of them
pub fn clashes(jobs: &[Job<'_>]) -> Vec<Clash> {
    let mut writers: HashMap<OsString, (usize, PathBuf)> = HashMap::new();
    let mut clashes = Vec::new();
    let mut clash = |writer, path: PathBuf, other, other_does| {
        let clash = Clash {
            writer,
            other,
            other_does,
            path,
        };
        if !clashes.contains(&clash) {
            clashes.push(clash);
        }
    };

    for (place, job) in jobs.iter().enumerate() {
        for path in job.files_written() {
            let key = path_key(&path);
            match writers.get(&key) {
                Some((first, path)) if *first != place => {
                    clash(*first, path.clone(), place, FileUse::Writes);
                }
                // a job that writes a file twice is refused by itself
                Some(_) => {}
                None => {
                    writers.insert(key, (place, path));
                }
            }
        }
    }
    for (place, job) in jobs.iter().enumerate() {
        for read in job.spec.inputs().chain(job.spec.chapters.file()) {
            if let Some((writer, path)) = writers.get(&path_key(read))
                && *writer != place
            {
                clash(*writer, path.clone(), place, FileUse::Reads);
            }
        }
    }

    clashes
}
