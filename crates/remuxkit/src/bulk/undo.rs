//! Taking back the edits of many files, the last one first

use remuxkit_core::spec::{PictureCrop, TrackRef};

use super::Message;
use super::edits::settle;
use crate::files::{DetectPress, FileEntry, FileId, Files, Probe, Session, Snapshot};
use crate::workbench::{self, Luminance, Side, SyncField, VideoEdit};

/// How many edits can be taken back
const KEPT: usize = 20;

/// The edits of many files that can be taken back
#[derive(Debug, Default)]
pub struct Undo {
    edits: Vec<Edit>,
    /// The press of `Detect` that came after the last edit. While its
    /// detections go on, it is what is taken back first
    detects: Option<DetectPress>,
}

/// One edit of many files
#[derive(Debug)]
struct Edit {
    /// The files that it changed, each as it was before
    files: Vec<(FileId, Snapshot)>,
    /// What [`Session::revision`] was in each of them after it
    after: Vec<u64>,
    /// The field that it was typed in
    typed: Option<TypedIn>,
    /// The press of `Detect` between the edit before it and this one
    detects: Option<DetectPress>,
}

/// A field of a pane that edits the files with each key
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedIn {
    Sync(SyncField),
    /// The line of parameters
    Line,
    /// The value of this parameter, on the page of them all
    Parameter(&'static str),
    Quality,
    Width,
    Height,
    /// Of the pictures of this size, or of all of them
    Crop(Option<(u32, u32)>, Side),
    ActiveArea(Side),
    Luminance(Luminance),
}

impl TypedIn {
    /// The field that `message` was typed in
    pub fn of(message: &Message) -> Option<TypedIn> {
        let Message::Pane(message) = message else {
            return None;
        };

        match message {
            workbench::Message::SyncDraft(_, field, _) => Some(TypedIn::Sync(*field)),
            workbench::Message::EncoderLine(..) => Some(TypedIn::Line),
            workbench::Message::VideoEdit(_, edit) => match edit {
                VideoEdit::Quality(_) => Some(TypedIn::Quality),
                VideoEdit::ScaleWidth(_) => Some(TypedIn::Width),
                VideoEdit::ScaleHeight(_) => Some(TypedIn::Height),
                VideoEdit::CropSide(side, _) => Some(TypedIn::Crop(None, *side)),
                VideoEdit::CropSideOf(size, side, _) => Some(TypedIn::Crop(Some(*size), *side)),
                VideoEdit::Offset(side, _) => Some(TypedIn::ActiveArea(*side)),
                VideoEdit::Luminance(of, _) => Some(TypedIn::Luminance(*of)),
                _ => None,
            },
            _ => None,
        }
    }
}

impl Edit {
    /// The edit since `before` was taken. A file that it left as it was is
    /// not part of it. `None` when it left them all so
    fn since(before: Before, files: &mut Files) -> Option<Edit> {
        let mut edit = Edit {
            files: Vec::new(),
            after: Vec::new(),
            typed: None,
            detects: None,
        };
        for (file, before) in before.0 {
            let Some(entry) = files.get_mut(file).filter(|file| file.job.is_none()) else {
                continue;
            };
            if let Probe::Ready(session) = &mut entry.probe
                && session.changed_since(&before)
            {
                edit.files.push((file, before));
                edit.after.push(session.revision());
            }
        }

        (!edit.files.is_empty()).then_some(edit)
    }

    /// Whether `next`, typed in `field`, goes into this edit: it was typed
    /// there too, and nothing else edited the files since
    fn is_typed_on(&self, next: &Edit, field: TypedIn) -> bool {
        let at_end = |(file, before): &(FileId, Snapshot)| {
            let at = self.files.iter().position(|(of, _)| of == file);
            at.is_none_or(|at| self.after[at] == before.revision())
        };

        self.typed == Some(field) && next.files.iter().all(at_end)
    }
}

fn session(files: &Files, file: FileId) -> Option<&Session> {
    let file = files.get(file)?;
    match &file.probe {
        Probe::Ready(session) if file.job.is_none() => Some(session),
        _ => None,
    }
}

/// Puts `file` back as it was `before`. How a detection ended says nothing
/// of a crop that comes back, and a track that is not encoded any more
/// awaits none
fn restore(file: &mut FileEntry, before: Snapshot) {
    let tracks = file.crop_detections.keys();
    let crops: Vec<(TrackRef, Option<Option<PictureCrop>>)> =
        tracks.map(|track| (*track, file.crop_of(*track))).collect();
    let Some(session) = file.editable() else {
        return;
    };
    session.restore(before);

    for (track, crop) in crops {
        let now = file.crop_of(track);
        let awaited = file.crop_detections[&track].is_awaited();
        if now.is_none() || (!awaited && now != crop) {
            file.set_crop_detection(track, None);
        }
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
    /// Notes the edit since `before` was taken
    pub fn note(&mut self, files: &mut Files, before: Before) {
        if let Some(edit) = Edit::since(before, files) {
            self.push(edit);
        }
    }

    /// Notes what was typed in `field` since `before` was taken. All that is
    /// typed there without another edit is taken back together
    pub fn note_typed(&mut self, files: &mut Files, before: Before, field: TypedIn) {
        let Some(edit) = Edit::since(before, files) else {
            return;
        };
        let last = self.edits.last_mut();
        let is_typed_on = |last: &&mut Edit| last.is_typed_on(&edit, field);
        let last = last.filter(|_| self.detects.is_none()).filter(is_typed_on);
        let Some(last) = last else {
            self.push(Edit {
                typed: Some(field),
                ..edit
            });
            return;
        };

        for (of, after) in edit.files.into_iter().zip(edit.after) {
            match last.files.iter().position(|(file, _)| *file == of.0) {
                Some(at) => last.after[at] = after,
                None => {
                    last.files.push(of);
                    last.after.push(after);
                }
            }
        }
    }

    /// Notes that `Detect` was pressed
    pub fn note_detect(&mut self, press: DetectPress) {
        self.detects = Some(press);
    }

    fn push(&mut self, edit: Edit) {
        let detects = self.detects.take();
        self.edits.push(Edit { detects, ..edit });
        let over = self.edits.len().saturating_sub(KEPT);
        self.edits.drain(..over);
    }

    /// Whether the last edit can be taken back while `selected` are edited
    /// together. It cannot once one of its files was edited otherwise, since
    /// that edit would go with it, nor while one is not selected, where no
    /// one would see it. Files that left the rail do not count
    pub fn is_ready(&self, files: &Files, selected: &[FileId]) -> bool {
        let detecting = self.detecting(files);
        if !detecting.is_empty() {
            return detecting.iter().all(|file| selected.contains(file));
        }

        self.last_there(files).is_some_and(|at| {
            let edit = &self.edits[at];
            let noted = edit.files.iter().zip(&edit.after);
            let mut noted = noted.filter(|((file, _), _)| files.get(*file).is_some());

            noted.all(|((file, _), after)| {
                let now = session(files, *file).map(Session::revision);
                selected.contains(file) && now == Some(*after)
            })
        })
    }

    /// The files whose crops are still awaited of a press of `Detect` that
    /// came after the last edit
    fn detecting(&self, files: &Files) -> Vec<FileId> {
        let of_press = files
            .iter()
            .filter(|file| Some(file.detect_press) == self.detects && file.detecting_crop());

        of_press.map(|file| file.id).collect()
    }

    /// The place of the last edit that has a file on the rail. Of one whose
    /// files all left there is nothing to take back
    fn last_there(&self, files: &Files) -> Option<usize> {
        let is_there = |edit: &Edit| {
            edit.files
                .iter()
                .any(|(file, _)| files.get(*file).is_some())
        };

        self.edits.iter().rposition(is_there)
    }

    /// Takes the last edit back, or stops the detections that were asked for
    /// since
    pub fn take_back(&mut self, files: &mut Files, selected: &[FileId]) {
        if !self.is_ready(files, selected) {
            return;
        }
        let detecting = self.detecting(files);
        if !detecting.is_empty() {
            for file in detecting {
                if let Some(file) = files.get_mut(file) {
                    let detections = &mut file.crop_detections;
                    detections.retain(|_, detection| !detection.is_awaited());
                }
            }
            return;
        }

        let last = self.last_there(files).map_or(0, |at| at + 1);
        self.edits.truncate(last);
        let Some(edit) = self.edits.pop() else {
            return;
        };
        self.detects = edit.detects;
        for (file, before) in edit.files {
            if let Some(file) = files.get_mut(file) {
                restore(file, before);
            }
        }

        settle(files, selected);
    }

    /// What is typed from now on is another edit, since it is typed for
    /// other tracks
    pub fn end_typing(&mut self) {
        if let Some(last) = self.edits.last_mut() {
            last.typed = None;
        }
    }

    /// Forgets the edits, since their jobs were queued
    pub fn clear(&mut self) {
        self.edits.clear();
        self.detects = None;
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
