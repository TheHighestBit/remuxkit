//! The pane that edits a row's tracks in every file, in the place of the
//! review

use iced::widget::text::Wrapping;
use iced::widget::{column, text};
use remuxkit_core::bulk::{Row, RowKey, rows};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::TrackRef;

use super::edits::{RowEdit, bulk_files, compared, row_reach};
use super::sync::SyncEdit;
use super::{Message, State, video};
use crate::files::{FileId, Files, LineStanding, Probe, Session};
use crate::focus::Focus;
use crate::jobs::{dim_line, plural};
use crate::theme::{self, Element};
use crate::widgets::{Tone, strip};
use crate::workbench::{
    self, EncodeStart, LineField, ManyTrack, PickFacts, SyncDrafts, Typed, copy_like,
    processing_of_many, standing_of_all,
};

/// The pane that is open
#[derive(Debug)]
pub enum Pane {
    /// Of a row, held by the tracks that it had. The key of a copy's row
    /// changes with its encode. With them comes what is typed of their sync
    Row(Vec<(FileId, TrackRef)>, SyncDrafts),
    /// Of every kept video track. Their encodes share the line of parameters
    /// in the field, while they are in expert mode
    Video(Option<LineField>),
}

impl Pane {
    /// Whether it edits the row that has `tracks`
    pub fn edits(&self, mut tracks: impl Iterator<Item = (FileId, TrackRef)>) -> bool {
        match self {
            Pane::Row(of, _) => tracks.any(|track| of.contains(&track)),
            Pane::Video(_) => false,
        }
    }

    /// The row that it edits. `read` are the files that the table compares.
    /// `None` once a job holds every file that has the row
    fn row(&self, read: &[(FileId, &Session)]) -> Option<Row> {
        let Pane::Row(tracks, _) = self else {
            return None;
        };
        let rows = rows(&bulk_files(read)).into_iter();
        let mut rows: Vec<Row> = rows.collect();
        let at = tracks.iter().find_map(|(file, track)| {
            let holds = |(place, of): &(usize, TrackRef)| read[*place].0 == *file && of == track;
            rows.iter().position(|row| row.members.iter().any(holds))
        })?;

        Some(rows.swap_remove(at))
    }
}

impl State {
    /// The key of the row that the open pane edits
    pub fn row_in_pane(&self, files: &Files) -> Option<RowKey> {
        let pane = self.pane.as_ref()?;
        let row = pane.row(&compared(files, &self.files(files)))?;

        Some(row.key)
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
            self.pane = None;
            return;
        }
        if let Some(Pane::Video(line)) = &mut self.pane {
            let selected = files.iter().map(|file| file.id);
            let selected = selected.filter(|file| self.selected.contains(file));
            let selected: Vec<FileId> = selected.collect();
            if let workbench::Message::DetectCrop(_) = message {
                let press = video::detect_crops(files, &selected);
                self.undo.note_detect(press);
                return;
            }
            video::edit(files, &selected, line, start, message);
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
                if let Some(Pane::Row(_, drafts)) = &mut self.pane {
                    *drafts = SyncDrafts::default();
                }
                RowEdit::Sync(SyncEdit::switched(on))
            }
            workbench::Message::SyncDraft(_, field, typed) => {
                let Some(Pane::Row(_, drafts)) = &mut self.pane else {
                    return;
                };
                // a keystroke the field cannot hold leaves it as it was
                if !field.accepts(&typed) {
                    return;
                }
                let set = SyncEdit::typed(field, &typed);
                drafts.set(field, typed);
                let Some(set) = set else {
                    return;
                };
                RowEdit::Sync(set)
            }
            _ => return,
        };
        if let Some(row) = self.row_in_pane(files) {
            self.edit_row(files, row, edit);
        }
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
            self.pane = Some(Pane::Row(copies, SyncDrafts::default()));
        }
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
            crop_detection: file.crop_detections.get(track),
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
    let tracks = video::encodable(files, &state.files(files));
    let of = format!("Parameters of every kept video track, {}", count(&tracks));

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
    let (kind, title, typed, tracks) = match pane {
        Pane::Row(_, drafts) => {
            let row = pane.row(&read)?;
            let tracks = row.members.iter().filter_map(|(place, track)| {
                let (file, session) = read[*place];
                let left_out = session.edits().left_out.contains(track);

                (!left_out).then_some((file, *track))
            });

            let typed = Typed {
                line: None,
                sync: Some(drafts),
            };

            (row.key.kind(), row.key.to_string(), typed, tracks.collect())
        }
        Pane::Video(line) => {
            let tracks = video::encodable(files, &selected);
            let title = "Every kept video track".to_owned();

            let typed = Typed {
                line: line.as_ref(),
                sync: None,
            };

            (TrackKind::Video, title, typed, tracks)
        }
    };
    if tracks.is_empty() {
        return None;
    }
    let reached = many(files, &tracks);

    let title = text(title)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::WordOrGlyph);
    let about = column![title, dim_line(count(&tracks))].spacing(2).into();
    let pane = processing_of_many(kind, about, &reached, typed, picks, focus).map(Message::Pane);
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
        let tracks = vec![(first, TrackRef::input(track))];
        state.pane = Some(Pane::Row(tracks, SyncDrafts::default()));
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
