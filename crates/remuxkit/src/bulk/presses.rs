//! What the buttons of the table send. Each is `None` where its button takes
//! no press, or is not there

use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{TrackFlag, TrackRef};

use super::edits::RowEdit;
use super::file_edits::FileEdit;
use super::rows::{Common, TableRow};
use super::{Message, video};
use crate::files::{FileId, Session};

impl TableRow<'_> {
    fn edit(&self, edit: RowEdit) -> Message {
        Message::Edit(self.key.clone(), edit)
    }

    /// Whether the tracks were added to their files, and leave by a `×`
    fn is_added(&self) -> bool {
        self.key.added || self.key.copy.is_some()
    }

    /// Keeps the tracks, or excludes them once all are kept. A copy is made
    /// of its encode alone, and leaves by its `×`
    pub fn toggle(&self) -> Option<Message> {
        let keep = !self.kept().is_some_and(|kept| kept.is(&true));

        (self.key.copy.is_none()).then(|| self.edit(RowEdit::Keep(keep)))
    }

    /// Gives `flag` to the tracks, or takes it once all have it. Where only
    /// some have it, the others get it
    pub fn toggle_flag(&self, flag: TrackFlag) -> Option<Message> {
        let flags = self.flags();
        let (_, state) = flags.iter().find(|(of, _)| *of == flag)?;

        Some(self.edit(RowEdit::Flag(flag, !state.is(&true))))
    }

    /// Extracts the tracks, or no longer once all are
    pub fn toggle_extract(&self) -> Option<Message> {
        let extract = !self.extracted()?.is(&true);

        Some(self.edit(RowEdit::Extract(extract)))
    }

    /// Takes the tracks that were added out of their files again
    pub fn remove(&self) -> Option<Message> {
        self.is_added().then(|| self.edit(RowEdit::Remove))
    }

    /// Puts the tracks back as their files have them. One that was added has
    /// nothing to go back to
    pub fn put_back(&self) -> Option<Message> {
        let edited: Vec<_> = self.edited_tracks().collect();

        (!self.is_added() && !edited.is_empty()).then_some(Message::PutBack(edited))
    }

    /// Opens the pane of the row. That of the video tracks is for them all
    /// (`video_processing`)
    pub fn processing(&self) -> Option<Message> {
        let has_own = self.kind() != TrackKind::Video;

        has_own.then(|| Message::Processing(self.tracks().collect()))
    }

    /// The track that holds the row open. `open` are those that hold one
    pub fn open_by(&self, open: &[(FileId, TrackRef)]) -> Option<(FileId, TrackRef)> {
        self.tracks().find(|track| open.contains(track))
    }

    /// Opens the row, or closes it. `held` is the track that holds it open
    pub fn unfold(&self, held: Option<(FileId, TrackRef)>, open: bool) -> Option<Message> {
        let track = held.or_else(|| self.tracks().next())?;

        Some(Message::Unfold(track, open))
    }
}

/// Keeps every track of `kind`, or excludes them all
pub fn keep_all(rows: &[TableRow<'_>], kind: TrackKind, keep: bool) -> Option<Message> {
    let mut of_kind = rows.iter().filter(|row| row.kind() == kind);
    let changes = of_kind.any(|row| !row.kept().is_none_or(|kept| kept.is(&keep)));

    changes.then_some(Message::EditAll(kind, RowEdit::Keep(keep)))
}

/// Extracts every track of `kind`, or none once all are. The flag says that
/// it extracts them
pub fn extract_all(rows: &[TableRow<'_>], kind: TrackKind) -> Option<(bool, Message)> {
    let own = |row: &&TableRow<'_>| row.kind() == kind && row.key.copy.is_none();
    let members = rows.iter().filter(own).flat_map(|row| &row.members);
    let extracted = Common::of(members.filter_map(|member| member.extracted))?;
    let extract = !extracted.is(&true);

    Some((extract, Message::EditAll(kind, RowEdit::Extract(extract))))
}

/// Opens the pane of every kept video track of `files`
pub fn video_processing(files: &[&Session]) -> Option<Message> {
    let mut files = files.iter();
    let encodes = files.any(|file| {
        let mut tracks = video::encodable_in(file.edits(), file.context());
        tracks.next().is_some()
    });

    encodes.then_some(Message::VideoProcessing)
}

/// Makes `edit` in every one of `files`
pub fn edit_files(edit: FileEdit, files: &[&Session]) -> Option<Message> {
    let changes = files.iter().any(|file| edit.changes(file));

    changes.then_some(Message::EditFiles(edit))
}
