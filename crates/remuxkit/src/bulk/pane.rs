//! The pane that edits the tracks of a row in every file, or every track of
//! a kind, in the place of the review

use iced::widget::text::Wrapping;
use iced::widget::{column, text};
use remuxkit_core::bulk::{Row, RowKey, rows};
use remuxkit_core::encoder_parameters::SavedSet;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::TrackRef;

use super::edits::{self, Reach, RowEdit, bulk_files, compared, row_reach};
use super::order::{Held, Waiting};
use super::sync::SyncEdit;
use super::{Message, State, video};
use crate::files::{FileId, Files, LineStanding, Probe, Session};
use crate::focus::Focus;
use crate::jobs::{dim_line, plural};
use crate::theme::{self, Element};
use crate::widgets::{Tone, strip};
use crate::workbench::{
    self, EncodeStart, LineField, ManyTrack, PickFacts, Subject, SyncDrafts, Typed, VideoEdit,
    copy_like, first_goal, first_hdr10plus, processing_of_many, standing_of_all,
};

/// What an open pane edits
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub kind: TrackKind,
    /// The tracks that its row had, since the key of a copy's row changes
    /// with its encode. `None` for every kept track of the kind
    pub row: Option<Vec<(FileId, TrackRef)>>,
}

impl Scope {
    /// Every kept track of `kind`
    pub fn every(kind: TrackKind) -> Scope {
        Scope { kind, row: None }
    }

    /// The row among `read`, the files that the table compares. `None` once
    /// a job holds every file that has it
    fn row(&self, read: &[(FileId, &Session)]) -> Option<Row> {
        let tracks = self.row.as_ref()?;
        let rows = rows(&bulk_files(read)).into_iter();
        let mut rows: Vec<Row> = rows.collect();
        let at = tracks.iter().find_map(|(file, track)| {
            let holds = |(place, of): &(usize, TrackRef)| read[*place].0 == *file && of == track;
            let is_unclear = |(place, of): &(usize, Vec<TrackRef>)| {
                read[*place].0 == *file && of.contains(track)
            };
            let has_it =
                |row: &Row| row.members.iter().any(holds) || row.unclear.iter().any(is_unclear);

            rows.iter().position(has_it)
        })?;

        Some(rows.swap_remove(at))
    }

    /// The tracks that it is about, also those that an edit passes by. `row`
    /// is the one of the scope
    fn all<'a>(
        &self,
        row: Option<&Row>,
        read: &[(FileId, &'a Session)],
    ) -> Vec<(FileId, &'a Session, TrackRef)> {
        let of_row = row.into_iter().flat_map(|row| {
            let members = row.members.iter();
            members.map(|(place, track)| (read[*place].0, read[*place].1, *track))
        });
        let every = read.iter().filter(|_| self.row.is_none());
        let every = every.flat_map(|(file, session)| {
            let edits = session.edits();
            let tracks = edits.spec.tracks.iter().chain(&edits.parked);
            let of_kind = tracks.filter(|track| track.kind == self.kind);

            of_kind.map(move |track| (*file, *session, track.track_ref()))
        });

        of_row.chain(every).collect()
    }

    /// The tracks that an edit reaches: none that is ignored. A track of a
    /// row is reached while it is excluded too
    fn tracks(&self, row: Option<&Row>, read: &[(FileId, &Session)]) -> Vec<(FileId, TrackRef)> {
        let all = self.all(row, read).into_iter();
        let reached = all.filter(|(_, session, track)| {
            let edits = session.edits();
            let kept = self.row.is_some() || edits.spec.track(*track).is_some();

            kept && !edits.ignored.contains(track)
        });

        reached.map(|(file, _, track)| (file, track)).collect()
    }
}

/// The pane that is open
#[derive(Debug)]
pub struct Pane {
    scope: Scope,
    /// What is typed of the sync of its tracks
    drafts: SyncDrafts,
    /// The field of the line of parameters that the encodes of its video
    /// tracks share, while they are in expert mode
    line: Option<LineField>,
    /// Dolby Vision was switched on. No track tells it while nothing of it is
    /// set
    dolby_vision: bool,
    /// The same of HDR10+
    hdr10plus: bool,
}

impl Pane {
    fn new(scope: Scope) -> Pane {
        Pane {
            scope,
            drafts: SyncDrafts::default(),
            line: None,
            dolby_vision: false,
            hdr10plus: false,
        }
    }

    /// Whether it edits the row that has `tracks`
    pub fn edits(&self, mut tracks: impl Iterator<Item = (FileId, TrackRef)>) -> bool {
        let row = self.scope.row.as_ref();

        row.is_some_and(|row| tracks.any(|track| row.contains(&track)))
    }

    /// Whether it edits every kept track of `kind`
    pub fn edits_every(&self, kind: TrackKind) -> bool {
        self.scope == Scope::every(kind)
    }
}

impl State {
    /// Opens the pane of `scope`
    pub fn open_pane(&mut self, scope: Scope) {
        self.undo.end_typing();
        self.behind = None;
        self.close_pane();
        self.pane = Some(Pane::new(scope));
    }

    /// Closes the open pane, and holds what it edits for the page of every
    /// parameter that takes its place
    pub fn leave_pane(&mut self) {
        let left = self.pane.take().map(|pane| pane.scope);
        self.close_pane();
        self.behind = left;
    }

    /// Opens the pane that the page took the place of
    pub fn reopen_pane(&mut self) {
        if let Some(scope) = self.behind.take() {
            self.open_pane(scope);
        }
    }

    /// Whether a pane stands over the review
    pub fn has_pane(&self) -> bool {
        self.pane.is_some()
    }

    /// What the open pane edits
    pub fn in_pane(&self) -> Option<&Scope> {
        self.pane.as_ref().map(|pane| &pane.scope)
    }

    /// The key of the row that the open pane edits
    pub fn row_in_pane(&self, files: &Files) -> Option<RowKey> {
        let row = (self.in_pane()?).row(&compared(files, &self.files(files)))?;

        Some(row.key)
    }

    /// The tracks that the open pane edits, or the page in its place
    fn tracks_in_pane(&self, files: &Files) -> Vec<(FileId, TrackRef)> {
        let Some(scope) = self.in_pane().or(self.behind.as_ref()) else {
            return Vec::new();
        };
        let selected = self.files(files);
        let read = compared(files, &selected);

        scope.tracks(scope.row(&read).as_ref(), &read)
    }

    /// The tracks that the open pane is about, also those that an edit passes
    /// by. A goal holds for these too, once they are reached again
    fn all_in_pane(&self, files: &Files) -> Vec<(FileId, TrackRef)> {
        let selected = self.files(files);
        let read = compared(files, &selected);
        let all = self.in_pane().map(|scope| {
            let row = scope.row(&read);
            scope.all(row.as_ref(), &read)
        });

        (all.into_iter().flatten())
            .map(|(file, _, track)| (file, track))
            .collect()
    }

    /// The first video track of the open pane, or of the page in its place,
    /// that shares its line of parameters with the others there. `None`
    /// unless they all have one line
    pub fn sharer_of_line(&self, files: &Files) -> Option<(FileId, TrackRef)> {
        let tracks = video::encodable(files, self.tracks_in_pane(files));
        let line = video::line_of(None, files, &tracks);

        (tracks.into_iter().next()).filter(|_| line.is_some_and(|line| !line.differs()))
    }

    /// Makes `text` the line of parameters of the video tracks that share
    /// one. `set` is the saved set that it is
    pub fn share_line(&self, files: &mut Files, text: &str, set: Option<&SavedSet>) {
        let tracks = self.tracks_in_pane(files);
        video::share_line(files, &tracks, text, set);
    }

    /// Has the line of parameters in the open pane follow the edits
    pub fn follow_line(&mut self, files: &Files) {
        let is_of_video = |scope: &Scope| scope.kind == TrackKind::Video;
        if !self.in_pane().is_some_and(is_of_video) {
            return;
        }
        let tracks = video::encodable(files, self.tracks_in_pane(files));
        if let Some(pane) = &mut self.pane {
            pane.line = video::line_of(pane.line.take(), files, &tracks);
        }
    }

    /// Does what a control of the open pane says to its tracks. An encode
    /// that it switches on starts as `start` says
    pub fn edit_in_pane(
        &mut self,
        files: &mut Files,
        start: &EncodeStart,
        message: workbench::Message,
    ) {
        if matches!(message, workbench::Message::Processing(None)) {
            self.close_pane();
            return;
        }
        if self.asks_of_videos(files, &message) {
            return;
        }
        let tracks = self.tracks_in_pane(files);
        let Some(pane) = &mut self.pane else {
            return;
        };
        if pane.scope.kind == TrackKind::Video {
            match message {
                workbench::Message::VideoEdit(_, VideoEdit::DolbyVision(on)) => {
                    pane.dolby_vision = on;
                    let goal = first_goal(&many(files, &tracks));
                    let all = self.all_in_pane(files);
                    match on {
                        true => video::ask(files, &all, goal),
                        false => video::switch_dolby_vision_off(files, &all, start),
                    }
                }
                workbench::Message::VideoEdit(any, VideoEdit::Hdr10Plus(on)) => {
                    pane.hdr10plus = on;
                    let edit = match on {
                        true => first_hdr10plus(&many(files, &tracks)),
                        false => Some(VideoEdit::Hdr10Plus(false)),
                    };
                    if let Some(edit) = edit {
                        let edit = workbench::Message::VideoEdit(any, edit);
                        video::edit(files, &tracks, &mut pane.line, start, edit);
                    }
                }
                workbench::Message::Goal(goal) => {
                    // the section stays open for the edits of the RPUs
                    pane.dolby_vision = true;
                    video::ask(files, &self.all_in_pane(files), goal);
                }
                workbench::Message::GoalWays(goal) => {
                    video::ask_ways(files, &self.all_in_pane(files), goal);
                }
                _ => video::edit(files, &tracks, &mut pane.line, start, message),
            }
            return;
        }

        let edit = match message {
            workbench::Message::AudioEdit(_, edit) => RowEdit::Audio(vec![edit]),
            workbench::Message::AddDerived(_) => {
                self.copy_in_pane(files);
                return;
            }
            workbench::Message::SyncSwitch(_, on) => {
                // the fields start afresh
                pane.drafts = SyncDrafts::default();
                RowEdit::Sync(SyncEdit::switched(on))
            }
            workbench::Message::SyncDraft(_, field, typed) => {
                // a keystroke the field cannot hold leaves it as it was
                if !field.accepts(&typed) {
                    return;
                }
                let set = SyncEdit::typed(field, &typed);
                pane.drafts.set(field, typed);
                let Some(set) = set else {
                    return;
                };
                RowEdit::Sync(set)
            }
            _ => return,
        };
        match pane.scope.row {
            Some(_) => {
                if let Some(row) = self.row_in_pane(files) {
                    self.edit_row(files, row, edit);
                }
            }
            None => {
                let reach = Reach::every(pane.scope.kind, tracks);
                let selected = self.files(files);
                self.waiting = None;
                edits::make(files, &selected, &reach, &edit);
            }
        }
    }

    /// Has `message` wait where it edits video tracks that only their order
    /// matches, unless that was said to hold. What waited before is given up
    pub fn asks_of_videos(&mut self, files: &Files, message: &workbench::Message) -> bool {
        let is_of_video = |scope: &Scope| scope.kind == TrackKind::Video;
        if !self.in_pane().is_some_and(is_of_video) || !edits_videos(message) {
            return false;
        }
        self.waiting = None;
        let Some(row) = self.row_in_pane(files) else {
            return false;
        };
        let reach = row_reach(files, &self.files(files), &row);
        if reach.is_none_or(|reach| self.order_holds(&row, &reach)) {
            return false;
        }

        self.waiting = Some(Waiting {
            row,
            edit: Held::Pane(message.clone()),
        });

        true
    }

    /// Has the sections of the open pane that nothing is set in be off again,
    /// after what they were opened with was taken back
    pub fn close_unset_sections(&mut self) {
        if let Some(pane) = &mut self.pane {
            (pane.dolby_vision, pane.hdr10plus) = (false, false);
        }
    }

    /// Whether a section of the open pane was switched on by a press
    #[cfg(test)]
    pub fn has_open_section(&self) -> bool {
        let pane = self.pane.as_ref();

        pane.is_some_and(|pane| pane.dolby_vision || pane.hdr10plus)
    }

    /// Closes the open pane once no track is left that it edits. The answer
    /// is whether it did
    pub fn close_empty_pane(&mut self, files: &Files) -> bool {
        let empty = self.pane.is_some() && self.tracks_in_pane(files).is_empty();
        if empty {
            self.close_pane();
        }

        empty
    }

    /// Closes the open pane. What one of its controls said, and what waits
    /// for an answer, goes with it
    fn close_pane(&mut self) {
        self.pane = None;
        self.waiting
            .take_if(|waiting| matches!(waiting.edit, Held::Pane(_)));
    }

    /// Gives each track of the pane's row an encoded copy, and opens the
    /// pane on the copies. An edit that asks about the order first leaves
    /// the pane as it is
    fn copy_in_pane(&mut self, files: &mut Files) {
        let Some(row) = self.row_in_pane(files) else {
            return;
        };
        self.edit_row(files, row.clone(), RowEdit::Copy(Vec::new()));
        if self.waiting.is_some() {
            return;
        }

        let selected = self.files(files);
        let copies = row_reach(files, &selected, &row).into_iter();
        let copies = copies.flat_map(|reach| reach.tracks);
        let copies =
            copies.flat_map(|(file, tracks)| tracks.into_iter().map(move |track| (file, track)));
        let copy = |(file, track): (FileId, TrackRef)| match &files.get(file)?.probe {
            Probe::Ready(session) => {
                let copy = copy_like(session.edits(), session.context(), track, &[])?;
                Some((file, copy))
            }
            _ => None,
        };
        let copies: Vec<_> = copies.filter_map(copy).collect();
        if !copies.is_empty() {
            self.pane = Some(Pane::new(Scope {
                kind: TrackKind::Audio,
                row: Some(copies),
            }));
        }
    }
}

/// Whether `message`, from a pane of video tracks, edits them or what is
/// extracted from them. The page of every parameter is there to edit them
fn edits_videos(message: &workbench::Message) -> bool {
    use workbench::Message::{
        EncoderLine, ExtractHdr10Plus, ExtractRpu, Goal, GoalWays, OpenParameterEditor,
        PickEncodeOn, TakeSet, VideoEdit,
    };

    match message {
        VideoEdit(..) | Goal(_) | GoalWays(_) | PickEncodeOn(..) | TakeSet(..) => true,
        ExtractRpu(_) | ExtractHdr10Plus(_) | OpenParameterEditor(_) => true,
        EncoderLine(_, action) => action.is_edit(),
        _ => false,
    }
}

/// What the pane shows of each of `tracks`
fn many<'a>(files: &'a Files, tracks: &[(FileId, TrackRef)]) -> Vec<ManyTrack<'a>> {
    let tracks = tracks.iter().filter_map(|(file, track)| {
        let file = files.get(*file)?;
        let Probe::Ready(session) = &file.probe else {
            return None;
        };

        Some(ManyTrack {
            track: *track,
            file: file.name(),
            context: session.context(),
            edits: session.edits(),
            line_trial: file.line_trial.as_ref(),
        })
    });

    tracks.collect()
}

/// `in 12 files`, or `13 tracks in 12 files` where a file has several of
/// `tracks`
fn count(tracks: &[(FileId, TrackRef)]) -> String {
    let mut files: Vec<FileId> = tracks.iter().map(|(file, _)| *file).collect();
    files.dedup();
    let count = plural(files.len(), "file");

    match tracks.len() == files.len() {
        true => format!("in {count}"),
        false => format!("{} in {count}", plural(tracks.len(), "track")),
    }
}

/// Which encodes the page of every parameter edits, and how `line`, the line
/// that they share, stands
pub fn line_of_videos(state: &State, files: &Files, line: &LineField) -> (String, LineStanding) {
    let selected = state.files(files);
    let read = compared(files, &selected);
    let row = (state.behind.as_ref()).and_then(|scope| scope.row(&read));
    let subject = row.map_or("every kept video track".to_owned(), |row| {
        row.key.to_string()
    });
    let tracks = video::encodable(files, state.tracks_in_pane(files));
    let of = format!("Parameters of {subject}, {}", count(&tracks));

    (of, standing_of_all(line, &many(files, &tracks)))
}

/// The open pane of `state`. `None` without one
pub fn view<'a>(
    state: &'a State,
    files: &Files,
    picks: PickFacts<'_>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let selected = state.files(files);
    let read = compared(files, &selected);
    let pane = state.pane.as_ref()?;
    let row = pane.scope.row(&read);
    let tracks = pane.scope.tracks(row.as_ref(), &read);
    if tracks.is_empty() {
        return None;
    }
    let reached = many(files, &tracks);

    let title = row.as_ref().map(|row| {
        let title = text(row.key.to_string());

        title
            .font(theme::font::UI_SEMIBOLD)
            .wrapping(Wrapping::WordOrGlyph)
    });
    // the edits of a video row ask nothing, so they pass these by
    let unclear = row.map_or(0, |row| row.unclear.len());
    let unclear = (pane.scope.kind == TrackKind::Video && unclear > 0).then(|| {
        let files = plural(unclear, "file");
        dim_line(format!(
            "Passes {files} by, where several tracks look like this one"
        ))
    });
    let about = column![]
        .push(title)
        .push(dim_line(count(&tracks)))
        .push(unclear)
        .spacing(2);
    let typed = Typed {
        line: pane.line.as_ref(),
        sync: Some(&pane.drafts),
        dolby_vision: pane.dolby_vision,
        hdr10plus: pane.hdr10plus,
    };
    let subject = Subject {
        kind: pane.scope.kind,
        every: pane.scope.row.is_none(),
        about: about.into(),
    };
    let pane = processing_of_many(subject, &reached, typed, picks, focus).map(Message::Pane);
    // the review tells of these, and the pane stands over it
    let asked = read
        .iter()
        .filter(|(_, session)| !session.edits().questions.is_empty());
    let asked = match asked.count() {
        0 => None,
        1 => Some("1 file needs a decision".to_owned()),
        count => Some(format!("{count} files need a decision")),
    };
    let asked = asked.map(|words| strip(words, Tone::Warning));

    Some(column![pane].extend(asked).spacing(12).into())
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::spec::{AudioCodec, AudioEncode, Intents};
    use remuxkit_core::testing::{audio, video};

    use super::*;
    use crate::bulk::edits::answer;
    use crate::bulk::testing::rail;
    use crate::files::FileEntry;
    use crate::workbench::AudioEdit;

    /// A TrueHD track in `language`
    fn truehd(id: u32, language: &str) -> Track {
        let mut track = audio(id);
        if let Track::Audio(audio) = &mut track {
            audio.common.codec = "truehd".to_owned();
            audio.common.language = Some(language.to_owned());
            audio.common.title = None;
            (audio.channels, audio.channel_layout) = (Some(8), Some("7.1".to_owned()));
        }
        track
    }

    /// The selection of `files`, with the pane open on the row that has the
    /// track `track` of the first file
    fn pane_on(files: &Files, track: u64) -> State {
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        let mut state = State::default();
        let first = ids[0];
        state.select(ids);
        state.open_pane(Scope {
            kind: TrackKind::Audio,
            row: Some(vec![(first, TrackRef::input(track))]),
        });
        state
    }

    fn press(files: &mut Files, state: &mut State, edit: AudioEdit) {
        let any = TrackRef::input(0);
        let start = EncodeStart::default();
        state.edit_in_pane(files, &start, workbench::Message::AudioEdit(any, edit));
    }

    /// The encode of each of these tracks, by the file's place
    fn encodes<const N: usize>(files: &Files, of: [(usize, u64); N]) -> [Option<AudioEncode>; N] {
        let files: Vec<&FileEntry> = files.iter().collect();
        of.map(|(file, track)| match &files[file].probe {
            Probe::Ready(session) => {
                let spec = &session.edits().spec;
                (spec.transform(TrackRef::input(track))).and_then(Intents::audio_encode)
            }
            _ => None,
        })
    }

    const AC3: AudioEncode = AudioEncode {
        codec: AudioCodec::Ac3,
        bitrate_kbps: Some(448),
        downmix: None,
    };

    #[test]
    fn the_pane_edits_the_track_of_its_row_in_each_file() {
        let mut files = rail(&[
            vec![video(0), truehd(1, "en"), truehd(2, "ja")],
            vec![video(0), truehd(1, "ja"), truehd(2, "en")],
        ]);
        let mut state = pane_on(&files, 1);
        press(&mut files, &mut state, AudioEdit::Encode(true));
        press(&mut files, &mut state, AudioEdit::Codec(AudioCodec::Ac3));
        press(&mut files, &mut state, AudioEdit::Bitrate(448));
        let of = [(0, 1), (0, 2), (1, 1), (1, 2)];
        assert_eq!(encodes(&files, of), [Some(AC3), None, None, Some(AC3)]);

        press(&mut files, &mut state, AudioEdit::Encode(false));
        assert_eq!(encodes(&files, of), [None; 4]);
    }

    #[test]
    fn a_sync_of_every_audio_track_reaches_the_kept_ones_of_each_file() {
        let mut files = rail(&[
            vec![video(0), truehd(1, "en"), truehd(2, "ja")],
            vec![truehd(1, "ja"), truehd(2, "en")],
        ]);
        let session = files.iter_mut().nth(1).unwrap().editable().unwrap();
        session.edit(|context, edits| {
            workbench::set::Tracks::of(edits, context).keep(TrackRef::input(1), false);
        });
        let mut state = pane_on(&files, 1);
        state.open_pane(Scope::every(TrackKind::Audio));
        let any = workbench::Scope::Track(TrackRef::input(0));
        let later = "250".to_owned();
        for message in [
            workbench::Message::SyncSwitch(any, true),
            workbench::Message::SyncDraft(any, workbench::SyncField::Shift, later),
        ] {
            state.edit_in_pane(&mut files, &EncodeStart::default(), message);
        }

        let shifts = files.iter().map(|file| {
            let Probe::Ready(session) = &file.probe else {
                unreachable!("a read file")
            };
            let spec = &session.edits().spec;
            let shift = |track| {
                let sync = spec.transform(TrackRef::input(track));
                Some(sync.and_then(Intents::sync)?.shift_ms)
            };
            [0, 1, 2].map(shift)
        });
        let shifts: Vec<_> = shifts.collect();
        let late = Some(250);
        assert_eq!(shifts, [[None, late, late], [None, None, late]]);
    }

    #[test]
    fn a_value_that_differs_stays_until_it_is_set() {
        let mut files = rail(&[vec![truehd(1, "en")], vec![truehd(1, "en")]]);
        let mut state = pane_on(&files, 1);
        press(&mut files, &mut state, AudioEdit::Encode(true));
        press(&mut files, &mut state, AudioEdit::Codec(AudioCodec::Ac3));
        // the second file is edited alone
        let session = files.iter_mut().nth(1).unwrap().editable().unwrap();
        session.edit(|context, edits| {
            let track = TrackRef::input(1);
            workbench::edit_audio(edits, context, track, AudioEdit::Bitrate(448));
        });
        press(&mut files, &mut state, AudioEdit::Codec(AudioCodec::Ac3));
        let rates = |files: &Files| {
            encodes(files, [(0, 1), (1, 1)]).map(|encode| encode.and_then(|e| e.bitrate_kbps))
        };
        assert_eq!(rates(&files), [Some(640), Some(448)]);

        press(&mut files, &mut state, AudioEdit::Bitrate(448));
        assert_eq!(rates(&files), [Some(448), Some(448)]);
    }

    #[test]
    fn an_unclear_file_is_asked_once_and_takes_every_edit_since() {
        for yes in [true, false] {
            let mut files = rail(&[
                vec![video(0), truehd(1, "en")],
                vec![video(0), truehd(1, "en")],
                vec![video(0), truehd(1, "en"), truehd(2, "en")],
            ]);
            let mut state = pane_on(&files, 1);
            press(&mut files, &mut state, AudioEdit::Encode(true));
            press(&mut files, &mut state, AudioEdit::Codec(AudioCodec::Ac3));
            press(&mut files, &mut state, AudioEdit::Bitrate(448));
            let in_all = [(0, 1), (1, 1), (2, 1), (2, 2)];
            assert_eq!(encodes(&files, in_all), [Some(AC3), Some(AC3), None, None]);

            let ids = state.files(&files);
            let asked = match &files.get(ids[2]).unwrap().probe {
                Probe::Ready(session) => session.edits().questions.clone(),
                _ => unreachable!("a read file"),
            };
            let [question] = &asked[..] else {
                panic!("one question, not {}", asked.len());
            };
            let about = (question.about.as_str(), &question.edit);
            answer(&mut files, &ids, &ids, about, yes);
            let answered = yes.then_some(AC3);
            assert_eq!(encodes(&files, in_all)[2..], [answered, answered]);
        }
    }

    /// The encodes of the copies in each file
    fn copies(files: &Files) -> Vec<Vec<(TrackRef, AudioCodec, Option<u32>)>> {
        let copies = |file: &FileEntry| match &file.probe {
            Probe::Ready(session) => {
                let spec = &session.edits().spec;
                let copies = spec.derived_tracks().into_iter();
                copies
                    .filter_map(|copy| {
                        let encode = spec.transform(copy)?.audio_encode()?;
                        Some((copy, encode.codec, encode.bitrate_kbps))
                    })
                    .collect()
            }
            _ => Vec::new(),
        };

        files.iter().map(copies).collect()
    }

    fn add_copies(files: &mut Files, state: &mut State) {
        let add = workbench::Message::AddDerived(TrackRef::input(0));
        state.edit_in_pane(files, &EncodeStart::default(), add);
    }

    #[test]
    fn each_file_gets_a_copy_of_its_own_track_and_the_pane_edits_the_copies() {
        let mut files = rail(&[
            vec![truehd(1, "en"), truehd(2, "ja")],
            vec![truehd(1, "ja"), truehd(2, "en")],
        ]);
        let mut state = pane_on(&files, 1);
        add_copies(&mut files, &mut state);
        press(&mut files, &mut state, AudioEdit::Codec(AudioCodec::Opus));
        press(&mut files, &mut state, AudioEdit::Bitrate(384));

        let copy = |id| {
            vec![(
                TrackRef::input(id).nth_derived(1),
                AudioCodec::Opus,
                Some(384),
            )]
        };
        assert_eq!(copies(&files), [copy(1), copy(2)]);
        assert_eq!(encodes(&files, [(0, 1), (1, 2)]), [None, None]);
    }

    #[test]
    fn a_file_with_such_a_copy_gets_no_second_one() {
        let mut files = rail(&[vec![truehd(1, "en")], vec![truehd(1, "en")]]);
        let mut state = pane_on(&files, 1);
        let session = files.iter_mut().nth(1).unwrap().editable().unwrap();
        session.edit(|context, edits| {
            let low = [AudioEdit::Bitrate(448)];
            workbench::add_copy(edits, context, TrackRef::input(1), &low);
        });

        add_copies(&mut files, &mut state);
        let copy = (
            TrackRef::input(1).nth_derived(1),
            AudioCodec::Ac3,
            Some(640),
        );
        assert_eq!(copies(&files), [[copy], [copy]]);
    }

    #[test]
    fn a_copy_that_waits_for_an_answer_follows_the_edits_of_the_others() {
        let one = vec![video(0), truehd(1, "en")];
        let two = vec![video(0), truehd(1, "en"), truehd(2, "en")];
        for removed in [false, true] {
            let mut files = rail(&[one.clone(), one.clone(), two.clone()]);
            let mut state = pane_on(&files, 1);
            add_copies(&mut files, &mut state);
            press(&mut files, &mut state, AudioEdit::Codec(AudioCodec::Opus));
            press(&mut files, &mut state, AudioEdit::Bitrate(384));
            assert_eq!(copies(&files).pop(), Some(Vec::new()));

            let ids = state.files(&files);
            if removed {
                let row = state.row_in_pane(&files).unwrap();
                state.edit_row(&mut files, row, RowEdit::Remove);
            }
            let asked = match &files.get(ids[2]).unwrap().probe {
                Probe::Ready(session) => session.edits().questions.clone(),
                _ => unreachable!("a read file"),
            };
            assert_eq!(asked.len(), usize::from(!removed));
            for question in asked {
                let about = (question.about.as_str(), &question.edit);
                answer(&mut files, &ids, &ids, about, true);
                let copy = |id| {
                    (
                        TrackRef::input(id).nth_derived(1),
                        AudioCodec::Opus,
                        Some(384),
                    )
                };
                assert_eq!(copies(&files).pop(), Some(vec![copy(1), copy(2)]));
            }
        }
    }

    #[test]
    fn an_edit_taken_back_before_its_answer_asks_nothing() {
        let one = vec![video(0), truehd(1, "en")];
        let two = vec![video(0), truehd(1, "en"), truehd(2, "en")];
        let mut files = rail(&[one.clone(), one, two]);
        let mut state = pane_on(&files, 1);
        press(&mut files, &mut state, AudioEdit::Encode(true));
        press(&mut files, &mut state, AudioEdit::Encode(false));
        for file in files.iter() {
            if let Probe::Ready(session) = &file.probe {
                assert!(session.edits().questions.is_empty());
            }
        }
    }
}
