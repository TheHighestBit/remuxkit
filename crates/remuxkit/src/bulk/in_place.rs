//! Whether the selected files are edited in place. It is one decision for
//! all of them, so that no season is edited in place by halves

use remuxkit_core::spec::SpecError;

use super::State;
use crate::files::{Container, FileId, Files, Probe, Session};

/// The decision for the selected files, and what it was made on
#[derive(Debug, Default)]
pub struct InPlace {
    stands: Stands,
    /// Some of the files change, and each that does can be edited in place
    possible: bool,
    /// The files that edits reached, with their revisions, and whether each
    /// was edited in place after the decision
    settled: Vec<(FileId, u64, bool)>,
}

/// How the files stand with being edited in place
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Stands {
    /// It was not asked for in each of them
    #[default]
    Off,
    /// It was, and each can be
    On,
    /// It was, but some of them need a new file, so each gets one
    Held {
        /// The files that need one, in the order of the rail
        by: Vec<FileId>,
        /// Why the first of them does
        why: String,
    },
}

/// How the edits of a file can be made
#[derive(Debug, PartialEq, Eq)]
enum Fit {
    /// They leave the container as it is
    Nothing,
    InPlace,
    /// Only in a new file, for this reason
    NewFile(String),
}

/// How the edits of `session` can be made
fn fit(session: &Session) -> Fit {
    let (edits, context) = (session.edits(), session.context());
    let remuxed = edits.remuxes_unchanged(context);
    let blockers = edits.written_anew().in_place_blockers(context);
    if blockers.contains(&SpecError::InPlaceNothingToDo) && !remuxed {
        return Fit::Nothing;
    }

    let container = edits.new_container(context);
    let container = container.filter(|container| remuxed || *container == Container::Webm);
    let why = (blockers.iter())
        .find_map(|blocker| match blocker {
            SpecError::InPlaceNothingToDo => None,
            SpecError::InPlaceNotMatroska => Some("it is not an MKV".to_owned()),
            SpecError::ReadOnly { .. } => Some("it is read-only".to_owned()),
            // the change tells in brackets what it saves
            SpecError::InPlaceNeedsRemux { change } => {
                let change = change
                    .split_once(" (")
                    .map_or(&**change, |(change, _)| change);
                Some(change.to_owned())
            }
            other => Some(other.to_string()),
        })
        .or_else(|| container.map(|container| format!("it becomes {container}")));

    why.map_or(Fit::InPlace, Fit::NewFile)
}

impl InPlace {
    pub fn stands(&self) -> &Stands {
        &self.stands
    }

    /// Whether the switch is there. Once pressed it stays, so that it can be
    /// taken back while some of the files need new ones
    pub fn is_offered(&self) -> bool {
        self.possible || self.stands != Stands::Off
    }
}

/// The session of `file` while edits reach it
fn session(files: &mut Files, file: FileId) -> Option<&mut Session> {
    let file = files.get_mut(file)?;
    match &mut file.probe {
        Probe::Ready(session) if file.job.is_none() => Some(session),
        _ => None,
    }
}

impl State {
    /// Forgets that the selected files were to be edited in place, where some
    /// of them need new files. For files that go to the queue: those that
    /// stay back would be edited in place once the ones that need new files
    /// have their jobs, and the season would be so by halves
    pub fn give_up_in_place(&mut self, files: &mut Files) {
        if !matches!(self.in_place.stands, Stands::Held { .. }) {
            return;
        }

        for file in self.files(files) {
            let session = files.get_mut(file).and_then(|file| match &mut file.probe {
                Probe::Ready(session) => Some(session),
                _ => None,
            });
            if let Some(session) = session.filter(|of| of.edits().in_place_with_others) {
                session.edit(|_, edits| edits.in_place_with_others = false);
            }
        }
        self.settle_in_place(files);
    }

    /// Has the selected files edited in place when that was asked for in each
    /// of them and every one that changes can be, and otherwise written anew.
    /// A file that a job holds stays as its job has it. One that is not
    /// selected stays as it was, and one that was asked alone stays in place
    /// as long as it can
    pub fn settle_in_place(&mut self, files: &mut Files) {
        let selected = self.files(files);
        let read = |files: &mut Files| -> Vec<(FileId, u64, bool)> {
            let read = selected.iter().filter_map(|&file| {
                let session = session(files, file)?;
                let in_place = session.edits().spec.in_place();
                Some((file, session.revision(), in_place))
            });

            read.collect()
        };
        let reached = read(files);
        if reached == self.in_place.settled {
            return;
        }

        let mut asked = !reached.is_empty();
        let mut fits: Vec<(FileId, Fit)> = Vec::new();
        for &(file, ..) in &reached {
            let Some(session) = session(files, file) else {
                continue;
            };
            let edits = session.edits();
            asked &= edits.in_place_with_others || edits.spec.in_place();
            fits.push((file, fit(session)));
        }

        let mut by = Vec::new();
        let mut why = None;
        for (file, fit) in &fits {
            if let Fit::NewFile(reason) = fit {
                by.push(*file);
                why.get_or_insert_with(|| reason.clone());
            }
        }
        let changes = fits.iter().any(|(_, fit)| *fit == Fit::InPlace);
        self.in_place.possible = changes && why.is_none();
        self.in_place.stands = match why {
            _ if !asked => Stands::Off,
            Some(why) => Stands::Held { by, why },
            None => Stands::On,
        };

        let on = self.in_place.stands == Stands::On;
        for (at, &(file, ..)) in reached.iter().enumerate() {
            let changes = matches!(fits.get(at), Some((_, Fit::InPlace)));
            let session = session(files, file);
            if let Some(session) = session.filter(|of| of.edits().in_place_with_others) {
                session.go_in_place(on && changes);
            }
        }
        self.in_place.settled = read(files);
    }
}
