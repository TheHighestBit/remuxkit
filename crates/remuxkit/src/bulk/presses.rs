//! What the buttons of the table send. Each is `None` where its button takes
//! no press, or is not there

use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{TrackFlag, TrackRef};

use super::edits::RowEdit;
use super::file_edits::FileEdit;
use super::rows::{Common, Member, TableRow};
use super::{Message, video};
use crate::files::{FileId, Session};

impl TableRow<'_> {
    fn edit(&self, edit: RowEdit) -> Message {
        Message::Edit(self.key.clone(), edit)
    }

    /// What the tracks that an edit reaches have in common of what `of`
    /// tells. A track that is left out keeps what it has, and must not have
    /// a button do the same over again
    fn reached<T: PartialEq>(&self, of: impl Fn(&Member<'_>) -> Option<T>) -> Option<Common<T>> {
        let reached = self.members.iter().filter(|member| !member.left_out);

        Common::of(reached.filter_map(of))
    }

    /// Whether the tracks were added to their files, and leave by a `×`
    fn is_added(&self) -> bool {
        self.key.added || self.key.copy.is_some()
    }

    /// Keeps the tracks, or excludes them once all are kept. A copy is made
    /// of its encode alone, and leaves by its `×`
    pub fn toggle(&self) -> Option<Message> {
        let kept = self.reached(|member| Some(member.shown.kept));
        let keep = !kept.is_some_and(|kept| kept.is(&true));

        (self.key.copy.is_none()).then(|| self.edit(RowEdit::Keep(keep)))
    }

    /// Gives `flag` to the tracks, or takes it once all have it. Where only
    /// some have it, the others get it
    pub fn toggle_flag(&self, flag: TrackFlag) -> Option<Message> {
        let set_on = |member: &Member<'_>| {
            let mut flags = member.shown.flags.iter();
            flags.find(|(of, _)| *of == flag).map(|(_, set)| *set)
        };
        let has_it = self.members.iter().any(|member| set_on(member).is_some());
        let set = !self.reached(set_on).is_some_and(|set| set.is(&true));

        has_it.then(|| self.edit(RowEdit::Flag(flag, set)))
    }

    /// Extracts the tracks, or no longer once all are
    pub fn toggle_extract(&self) -> Option<Message> {
        self.extracted()?;
        let extracted = self.reached(|member| member.extracted);
        let extract = !extracted.is_some_and(|extracted| extracted.is(&true));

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

/// The tracks of `rows` that an edit of every track of `kind` reaches
fn of_kind<'a>(rows: &'a [TableRow<'_>], kind: TrackKind) -> impl Iterator<Item = &'a Member<'a>> {
    let rows = rows.iter().filter(move |row| row.kind() == kind);
    let members = rows.flat_map(|row| &row.members);

    members.filter(|member| !member.track.is_derived() && !member.left_out)
}

/// Keeps every track of `kind`, or excludes them all
pub fn keep_all(rows: &[TableRow<'_>], kind: TrackKind, keep: bool) -> Option<Message> {
    let changes = of_kind(rows, kind).any(|member| member.shown.kept != keep);

    changes.then_some(Message::EditAll(kind, RowEdit::Keep(keep)))
}

/// Extracts every track of `kind`, or none once all are. The flag says that
/// it extracts them
pub fn extract_all(rows: &[TableRow<'_>], kind: TrackKind) -> Option<(bool, Message)> {
    let extracted = Common::of(of_kind(rows, kind).filter_map(|member| member.extracted))?;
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

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{subtitle, video};

    use super::*;
    use crate::bulk::rows::table_rows;
    use crate::bulk::table::sessions;
    use crate::bulk::testing::rail;
    use crate::files::FileEntry;

    /// Subtitles that can be extracted
    fn srt(id: u32) -> Track {
        let mut track = subtitle(id);
        if let Track::Subtitle(subtitle) = &mut track {
            subtitle.common.codec_id = Some("S_TEXT/UTF8".to_owned());
        }

        track
    }

    #[test]
    fn a_file_that_is_left_out_has_no_say_in_what_a_button_does() {
        let mut files = rail(&[vec![video(0), srt(1)], vec![video(0), srt(1)]]);
        let left_out = TrackRef::input(1);
        let first = files.iter().next().unwrap().id;
        let session = files.get_mut(first).and_then(FileEntry::editable).unwrap();
        session.edit(|_, edits| edits.left_out.push(left_out));

        // every other file has it already, so a press takes it back
        let selected: Vec<_> = files.iter().map(|file| file.id).collect();
        let kind = TrackKind::Subtitle;
        for (edit, back) in [
            (RowEdit::Extract(true), RowEdit::Extract(false)),
            (
                RowEdit::Flag(TrackFlag::Forced, true),
                RowEdit::Flag(TrackFlag::Forced, false),
            ),
            (RowEdit::Keep(false), RowEdit::Keep(true)),
        ] {
            let reach = crate::bulk::class_reach(&files, &selected, kind);
            crate::bulk::make(&mut files, &selected, &reach, &edit);
            let read: Vec<&FileEntry> = files.iter().collect();
            let read: Vec<_> = sessions(&read).collect();
            let rows = table_rows(&read, None).0;
            let press = match edit {
                RowEdit::Extract(_) => rows[1].toggle_extract(),
                RowEdit::Flag(flag, _) => rows[1].toggle_flag(flag),
                _ => rows[1].toggle(),
            };
            assert!(
                matches!(&press, Some(Message::Edit(_, edit)) if *edit == back),
                "{press:?}"
            );
            if let RowEdit::Keep(_) = edit {
                assert!(keep_all(&rows, kind, true).is_some());
                assert!(keep_all(&rows, kind, false).is_none(), "nothing is left");
            }
            if let RowEdit::Extract(_) = edit {
                assert!(matches!(extract_all(&rows, kind), Some((false, _))));
            }
        }
    }
}
