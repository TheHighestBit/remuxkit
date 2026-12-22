//! Taking back the edits of many files, the last one first

use super::edits::settle;
use crate::files::{FileEntry, FileId, Files, Probe, Session, Snapshot};

/// How many edits can be taken back
const KEPT: usize = 20;

/// The edits of many files that can be taken back
#[derive(Debug, Default)]
pub struct Undo {
    edits: Vec<Edit>,
}

/// One edit of many files
#[derive(Debug)]
struct Edit {
    /// The files that it changed, each as it was before
    files: Vec<(FileId, Snapshot)>,
    /// What [`Session::revision`] was in each of them after it
    after: Vec<u64>,
}

fn session(files: &Files, file: FileId) -> Option<&Session> {
    let file = files.get(file)?;
    match &file.probe {
        Probe::Ready(session) if file.job.is_none() => Some(session),
        _ => None,
    }
}

/// How files are ahead of an edit
pub struct Before(Vec<(FileId, Snapshot)>);

impl Before {
    /// `sources` is for an edit that can take the files' sources away
    pub fn of(files: &Files, selected: &[FileId], sources: bool) -> Before {
        let before = selected.iter().filter_map(|&file| {
            let session = session(files, file)?;
            Some((file, session.snapshot(sources)))
        });

        Before(before.collect())
    }
}

impl Undo {
    /// Notes the edit since `before` was taken. A file that it left as it
    /// was is not part of it
    pub fn note(&mut self, files: &mut Files, before: Before) {
        let mut noted = Edit {
            files: Vec::new(),
            after: Vec::new(),
        };
        for (file, before) in before.0 {
            let Some(entry) = files.get_mut(file).filter(|file| file.job.is_none()) else {
                continue;
            };
            if let Probe::Ready(session) = &mut entry.probe
                && session.changed_since(&before)
            {
                noted.files.push((file, before));
                noted.after.push(session.revision());
            }
        }
        if !noted.files.is_empty() {
            self.edits.push(noted);
            let over = self.edits.len().saturating_sub(KEPT);
            self.edits.drain(..over);
        }
    }

    /// Whether the last edit can be taken back while `selected` are edited
    /// together. It cannot once one of its files was edited otherwise, since
    /// that edit would go with it, nor while one is not selected, where no
    /// one would see it. Files that left the rail do not count
    pub fn is_ready(&self, files: &Files, selected: &[FileId]) -> bool {
        self.edits.last().is_some_and(|edit| {
            let noted = edit.files.iter().zip(&edit.after);
            let mut noted = noted
                .filter(|((file, _), _)| files.get(*file).is_some())
                .peekable();
            let any = noted.peek().is_some();

            any && noted.all(|((file, _), after)| {
                let now = session(files, *file).map(Session::revision);
                selected.contains(file) && now == Some(*after)
            })
        })
    }

    /// Takes the last edit back
    pub fn take_back(&mut self, files: &mut Files, selected: &[FileId]) {
        if !self.is_ready(files, selected) {
            return;
        }
        for (file, before) in self.edits.pop().into_iter().flat_map(|edit| edit.files) {
            if let Some(session) = files.get_mut(file).and_then(FileEntry::editable) {
                session.restore(before);
            }
        }

        settle(files, selected);
    }

    /// Forgets the edits, since their jobs were queued
    pub fn clear(&mut self) {
        self.edits.clear();
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::testing::audio;

    use super::*;
    use crate::bulk::testing::rail;

    fn title(files: &mut Files, file: FileId, title: &str) {
        let session = files.get_mut(file).and_then(FileEntry::editable).unwrap();
        session.edit(|_, edits| {
            edits.spec.title = remuxkit_core::spec::Edit::Set(title.to_owned());
        });
    }

    fn titles(files: &Files) -> Vec<Option<String>> {
        let title = |file: &FileEntry| match &session(files, file.id)?.edits().spec.title {
            remuxkit_core::spec::Edit::Set(title) => Some(title.clone()),
            _ => None,
        };

        files.iter().map(title).collect()
    }

    /// Does `edit`, and notes it
    fn note(
        undo: &mut Undo,
        files: &mut Files,
        selected: &[FileId],
        edit: impl FnOnce(&mut Files),
    ) {
        let before = Before::of(files, selected, false);
        edit(files);
        undo.note(files, before);
    }

    fn two() -> (Files, Vec<FileId>, Undo) {
        let files = rail(&[vec![audio(1)], vec![audio(1)]]);
        let ids = files.iter().map(|file| file.id).collect();

        (files, ids, Undo::default())
    }

    #[test]
    fn the_edits_are_taken_back_one_by_one() {
        let (mut files, ids, mut undo) = two();
        assert!(!undo.is_ready(&files, &ids));
        note(&mut undo, &mut files, &ids, |files| {
            ids.iter().for_each(|file| title(files, *file, "One"));
        });
        note(&mut undo, &mut files, &ids, |files| {
            title(files, ids[1], "Two")
        });
        // an edit that leaves the files as they are is none
        note(&mut undo, &mut files, &ids, |_| {});
        note(&mut undo, &mut files, &ids, |files| {
            title(files, ids[1], "Two")
        });

        undo.take_back(&mut files, &ids);
        assert_eq!(titles(&files), [Some("One".into()), Some("One".into())]);
        undo.take_back(&mut files, &ids);
        assert_eq!(titles(&files), [None, None]);
        assert!(!undo.is_ready(&files, &ids));
    }

    #[test]
    fn an_edit_of_one_file_alone_is_never_taken_back_with_the_others() {
        let (mut files, ids, mut undo) = two();
        note(&mut undo, &mut files, &ids, |files| {
            ids.iter().for_each(|file| title(files, *file, "One"));
        });
        title(&mut files, ids[0], "Alone");
        assert!(!undo.is_ready(&files, &ids));

        undo.take_back(&mut files, &ids);
        assert_eq!(titles(&files), [Some("Alone".into()), Some("One".into())]);
    }
}
