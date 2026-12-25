//! What the buttons of the table send. Each is `None` where its button takes
//! no press, or is not there

use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{TrackFlag, TrackRef};

use super::edits::RowEdit;
use super::file_edits::FileEdit;
use super::rows::{Common, Member, TableRow};
use super::{Message, Scope};
use crate::files::{FileId, Session};

impl TableRow<'_> {
    fn edit(&self, edit: RowEdit) -> Message {
        Message::Edit(self.key.clone(), edit)
    }

    /// What the tracks that an edit reaches have in common of what `of`
    /// tells. A track that is ignored keeps what it has, and must not have
    /// a button do the same over again
    fn reached<T: PartialEq>(&self, of: impl Fn(&Member<'_>) -> Option<T>) -> Option<Common<T>> {
        let reached = self.seen().filter(|member| !member.ignored);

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
        let has_it = self.seen().any(|member| set_on(member).is_some());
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

    /// Opens the pane of the row, which shows the tracks that an edit
    /// reaches. There is none where each file is unclear or ignored
    pub fn processing(&self) -> Option<Message> {
        let mut reached = self.members.iter().filter(|member| !member.ignored);
        let takes = reached.any(|member| member.shown.transformable);

        takes.then(|| {
            Message::Processing(Scope {
                kind: self.kind(),
                row: Some(self.tracks().collect()),
            })
        })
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

/// The tracks of `rows` that an edit of every track of `kind` reaches, those
/// that a row cannot tell apart too. A copy is among them where it is
/// `extracted`, since it goes with its source otherwise
fn of_kind<'a>(
    rows: &'a [TableRow<'_>],
    kind: TrackKind,
    extracted: bool,
) -> impl Iterator<Item = &'a Member<'a>> {
    let rows = rows.iter().filter(move |row| row.kind() == kind);
    let members = rows.flat_map(TableRow::every);

    members.filter(move |member| {
        let copy = member.track.is_derived();
        let reached = !copy || extracted || member.extracted == Some(true);

        reached && !member.ignored
    })
}

/// Keeps every track of `kind`, or excludes them all
pub fn keep_all(rows: &[TableRow<'_>], kind: TrackKind, keep: bool) -> Option<Message> {
    let changes = of_kind(rows, kind, false).any(|member| member.shown.kept != keep);

    changes.then_some(Message::EditAll(kind, RowEdit::Keep(keep)))
}

/// Extracts every track of `kind`, or none
pub fn extract_all(rows: &[TableRow<'_>], kind: TrackKind, extract: bool) -> Option<Message> {
    let changes = of_kind(rows, kind, true).any(|member| member.extracted == Some(!extract));

    changes.then_some(Message::EditAll(kind, RowEdit::Extract(extract)))
}

/// Opens the pane of every kept track of `kind`, where they are on several
/// rows, or where a file has several on one
pub fn process_all(rows: &[TableRow<'_>], kind: TrackKind) -> Option<Message> {
    let kept = rows
        .iter()
        .filter(|row| row.kind() == kind && row.is_kept());
    let kept: Vec<&TableRow<'_>> = kept.collect();
    let several = kept.len() > 1 || kept.iter().any(|row| !row.unclear.is_empty());
    let mut reached = kept.iter().flat_map(|row| row.every());
    let takes = reached.any(|member| {
        let shown = &member.shown;
        shown.transformable && shown.kept && !member.ignored
    });

    (several && takes).then(|| Message::Processing(Scope::every(kind)))
}

/// Makes `edit` in every one of `files`
pub fn edit_files(edit: FileEdit, files: &[&Session]) -> Option<Message> {
    let changes = files.iter().any(|file| edit.changes(file));

    changes.then_some(Message::EditFiles(edit))
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{audio, subtitle, video};

    use super::*;
    use crate::bulk::rows::table_rows;
    use crate::bulk::table::sessions;
    use crate::bulk::testing::rail;
    use crate::files::{FileEntry, Files};

    /// Subtitles that can be extracted
    fn srt(id: u32) -> Track {
        let mut track = subtitle(id);
        if let Track::Subtitle(subtitle) = &mut track {
            subtitle.common.codec_id = Some("S_TEXT/UTF8".to_owned());
        }

        track
    }

    #[test]
    fn a_row_that_is_unclear_in_every_file_shows_its_tracks_and_takes_presses() {
        // two alike in one file, and three in the other
        let mut files = rail(&[
            vec![video(0), srt(1), srt(2)],
            vec![video(0), srt(1), srt(2), srt(3)],
        ]);
        let ids: Vec<_> = files.iter().map(|file| file.id).collect();
        let press = |files: &crate::files::Files| {
            let read: Vec<&FileEntry> = files.iter().collect();
            let read: Vec<_> = sessions(&read).collect();
            let rows = table_rows(&read, None).0;
            assert!(rows[1].members.is_empty());
            assert!(rows[1].toggle_flag(TrackFlag::Forced).is_some());
            assert!(rows[1].toggle_extract().is_some());

            (rows[1].is_kept(), rows[1].toggle())
        };
        let (kept, toggle) = press(&files);
        assert!(kept);
        assert!(matches!(
            toggle,
            Some(Message::Edit(_, RowEdit::Keep(false)))
        ));

        for id in ids {
            let session = files.get_mut(id).and_then(FileEntry::editable).unwrap();
            session.edit(|_, edits| {
                let (gone, left) = std::mem::take(&mut edits.spec.tracks)
                    .into_iter()
                    .partition(|track| track.kind == TrackKind::Subtitle);
                (edits.spec.tracks, edits.parked) = (left, gone);
            });
        }
        let (kept, toggle) = press(&files);
        assert!(!kept);
        assert!(matches!(
            toggle,
            Some(Message::Edit(_, RowEdit::Keep(true)))
        ));
    }

    #[test]
    fn a_file_that_is_ignored_has_no_say_in_what_a_button_does() {
        let mut files = rail(&[vec![video(0), srt(1)], vec![video(0), srt(1)]]);
        let ignored = TrackRef::input(1);
        let first = files.iter().next().unwrap().id;
        let session = files.get_mut(first).and_then(FileEntry::editable).unwrap();
        session.edit(|_, edits| edits.ignored.push(ignored));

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
            let reach = crate::bulk::class_reach(&files, &selected, kind, &edit);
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
                assert!(extract_all(&rows, kind, true).is_none(), "all are");
                assert!(extract_all(&rows, kind, false).is_some());
            }
        }
    }

    #[test]
    fn an_edit_of_every_track_is_offered_for_files_that_a_row_is_unclear_in() {
        let of = |files: &Files, keep| {
            let read: Vec<&FileEntry> = files.iter().collect();
            let read: Vec<_> = sessions(&read).collect();
            let rows = table_rows(&read, None).0;
            keep_all(&rows, TrackKind::Subtitle, keep).is_some()
        };
        let one = || vec![video(0), srt(1)];
        let two = || vec![video(0), srt(1), srt(2)];
        // no file is clear
        let files = rail(&[one(), two()]);
        assert!(of(&files, false));
        assert!(!of(&files, true));

        // the clear ones are excluded, and the last one was left alone
        let mut files = rail(&[one(), one(), one(), two()]);
        for id in files.iter().map(|file| file.id).take(3).collect::<Vec<_>>() {
            let session = files.get_mut(id).and_then(FileEntry::editable).unwrap();
            session.edit(|_, edits| edits.parked.extend(edits.spec.tracks.pop()));
        }
        assert!(of(&files, false));
    }

    #[test]
    fn a_row_has_no_pane_where_an_edit_reaches_no_track() {
        let takes = |files: &Files| {
            let read: Vec<&FileEntry> = files.iter().collect();
            let read: Vec<_> = sessions(&read).collect();
            let rows = table_rows(&read, None).0;
            let row = rows.iter().find(|row| row.kind() == TrackKind::Audio);
            let of_all = process_all(&rows, TrackKind::Audio);

            (row.unwrap().processing().is_some(), of_all.is_some())
        };
        let one = || vec![video(0), audio(1)];
        let two = || vec![video(0), audio(1), audio(2)];
        assert_eq!(takes(&rail(&[one(), one(), two()])), (true, true));
        // no file is clear. The heading has the pane of them all
        assert_eq!(takes(&rail(&[one(), two()])), (false, true));

        let mut files = rail(&[one(), one()]);
        for id in files.iter().map(|file| file.id).collect::<Vec<_>>() {
            let session = files.get_mut(id).and_then(FileEntry::editable).unwrap();
            session.edit(|_, edits| edits.ignored.push(TrackRef::input(1)));
        }
        assert_eq!(takes(&files), (false, false));
    }
}
