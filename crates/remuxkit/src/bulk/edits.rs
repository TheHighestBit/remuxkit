//! The edits of the table's rows, and the questions they leave in the files
//! that they do not fit

use std::mem;

use remuxkit_core::bulk::{BulkFile, Keeping, Loss, RowKey, rows};
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{
    AudioEncode, ExtractRef, Intents, RemuxSpec, TrackFlag, TrackRef, TrackSync,
};

use super::rows::Common;
use super::sync::SyncEdit;
use crate::files::{Edits, FileEntry, FileId, Files, Probe, Session};
use crate::workbench::set::Tracks;
use crate::workbench::{self, AudioEdit, shown_track};

/// What an edit of a row sets on its track in every file
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowEdit {
    /// Kept, or excluded
    Keep(bool),
    /// Taken out of the file it was added to. A file's own track stays
    Remove,
    Flag(TrackFlag, bool),
    /// The tag
    Language(String),
    /// Empty for no name
    Name(String),
    /// What the controls of an audio encode were set to, one after another
    Audio(Vec<AudioEdit>),
    /// An encoded copy of the track beside it, a new one with this done to
    /// it
    Copy(Vec<AudioEdit>),
    /// Also written to a file of its own, or not
    Extract(bool),
    /// The timestamps moved, for sound or subtitles that come early or late
    Sync(SyncEdit),
}

/// `earlier` and then `set`, without the edits that a later one replaces
fn both(earlier: &[AudioEdit], set: &[AudioEdit]) -> Vec<AudioEdit> {
    let mut all = earlier.to_vec();
    for edit in set {
        match edit {
            AudioEdit::Encode(_) => all.clear(),
            _ => all.retain(|of| mem::discriminant(of) != mem::discriminant(edit)),
        }
        all.push(*edit);
    }

    all
}

/// What `encode` is, as the edits that make it
fn edits_of(encode: Option<AudioEncode>) -> Vec<AudioEdit> {
    let Some(encode) = encode else {
        return vec![AudioEdit::Encode(false)];
    };
    let set = [
        AudioEdit::Encode(true),
        AudioEdit::Codec(encode.codec),
        AudioEdit::Downmix(encode.downmix),
    ];

    (set.into_iter())
        .chain(encode.bitrate_kbps.map(AudioEdit::Bitrate))
        .collect()
}

fn sync_of(spec: &RemuxSpec, track: TrackRef) -> Option<TrackSync> {
    spec.transform(track).and_then(Intents::sync)
}

/// Whether `track` is written to a file of its own
fn is_extracted(spec: &RemuxSpec, track: TrackRef) -> bool {
    let mut extracts = spec.extracts.iter();

    extracts.any(|extract| extract.subject() == ExtractRef::Track(track))
}

impl RowEdit {
    fn make(&self, edits: &mut Edits, context: &PlanContext, track: TrackRef) {
        let is_extracted = is_extracted(&edits.spec, track);
        let mut tracks = Tracks::of(edits, context);
        match self {
            // a copy that is left out of the output is of no use, unless it
            // is written to a file of its own
            RowEdit::Keep(false) if track.is_derived() && !is_extracted => {
                workbench::remove_track(edits, track);
            }
            RowEdit::Remove => workbench::remove_track(edits, track),
            RowEdit::Keep(keep) => tracks.keep(track, *keep),
            RowEdit::Flag(flag, set) => tracks.set_flag(track, *flag, *set),
            RowEdit::Language(tag) => tracks.set_language(track, tag.clone()),
            RowEdit::Name(name) => tracks.set_name(track, name.clone()),
            RowEdit::Audio(set) => {
                (set.iter()).for_each(|set| workbench::edit_audio(edits, context, track, *set));
            }
            RowEdit::Copy(set) => workbench::add_copy(edits, context, track, set),
            RowEdit::Extract(on) => workbench::extract_track(edits, context, track, *on),
            RowEdit::Sync(set) => {
                let now = sync_of(&edits.spec, track);
                workbench::set_sync(&mut edits.spec, &edits.parked, track, set.made(now));
            }
        }
    }

    /// What `track` has now of what the edit sets
    fn now(&self, tracks: &Tracks<'_>, track: TrackRef) -> Option<RowEdit> {
        let encode = |track| {
            let intents = tracks.spec.transform(track);
            intents.and_then(Intents::audio_encode)
        };

        Some(match self {
            RowEdit::Keep(_) => RowEdit::Keep(tracks.is_kept(track)),
            RowEdit::Remove => RowEdit::Keep(tracks.order.contains(&track)),
            RowEdit::Flag(flag, _) => RowEdit::Flag(*flag, tracks.has_flag(track, *flag)?),
            RowEdit::Language(_) => RowEdit::Language(tracks.language(track)?),
            RowEdit::Name(_) => RowEdit::Name(tracks.name(track)?),
            RowEdit::Audio(_) => RowEdit::Audio(edits_of(encode(track))),
            RowEdit::Copy(_) => {
                let copies = tracks.order.iter();
                let copies = copies.filter(|of| of.is_derived() && of.base() == track);
                RowEdit::Copy(copies.flat_map(|copy| edits_of(encode(*copy))).collect())
            }
            RowEdit::Extract(_) => RowEdit::Extract(is_extracted(tracks.spec, track)),
            RowEdit::Sync(_) => RowEdit::Sync(SyncEdit::of(sync_of(tracks.spec, track))),
        })
    }

    /// The edit of a track where `earlier` waits, an edit of the same thing.
    /// The controls of an encode are set one by one, so it takes in what the
    /// others were set to
    fn after(&self, earlier: &RowEdit) -> RowEdit {
        match (earlier, self) {
            (RowEdit::Audio(earlier), RowEdit::Audio(set)) => RowEdit::Audio(both(earlier, set)),
            (RowEdit::Sync(earlier), RowEdit::Sync(set)) => RowEdit::Sync(set.after(*earlier)),
            _ => self.clone(),
        }
    }

    /// Whether `tracks` have what the edit sets
    fn is_made(&self, edits: &Edits, context: &PlanContext, of: &[TrackRef]) -> bool {
        let mut after = edits.clone();
        let now = |edits: &mut Edits| -> Vec<Option<RowEdit>> {
            let tracks = Tracks::of(edits, context);
            of.iter().map(|track| self.now(&tracks, *track)).collect()
        };
        let before = now(&mut after);
        (of.iter()).for_each(|track| self.make(&mut after, context, *track));

        before == now(&mut after)
    }

    /// Whether the edit takes its tracks out of the output
    pub fn takes(&self) -> bool {
        matches!(self, RowEdit::Keep(false) | RowEdit::Remove)
    }

    /// Whether `other` sets the same thing of a track, to whatever value
    fn sets_the_same(&self, other: &RowEdit) -> bool {
        match (self, other) {
            (RowEdit::Flag(flag, _), RowEdit::Flag(other, _)) => flag == other,
            (RowEdit::Keep(_) | RowEdit::Remove, RowEdit::Keep(_) | RowEdit::Remove) => true,
            _ => mem::discriminant(self) == mem::discriminant(other),
        }
    }
}

/// An edit of many files that waits in one of them for an answer. The rest
/// of the file's edits do not wait
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// The row that was edited, as in `PGS en`
    pub about: String,
    pub edit: RowEdit,
    /// The tracks of the file that the edit would reach
    pub tracks: Vec<TrackRef>,
    pub why: Why,
    /// The files that were compared when it was asked. What it takes is
    /// judged again only with all of them, since one that is gone from the
    /// selection may have been the one that keeps it
    among: Vec<FileId>,
    /// What the tracks had when the edit was made. The question ends when
    /// the file itself is edited there
    was: Vec<Option<RowEdit>>,
}

/// Why an edit is not made without an answer
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// Nothing tells which of the tracks is that of the other files
    Alike,
    /// The file would lose this, and another file keeps it
    Loses(Vec<Loss>),
}

/// The tracks that an edit is about
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reach {
    /// What the tracks are together, as in `PGS en`
    pub about: String,
    pub tracks: Vec<(FileId, Vec<TrackRef>)>,
    /// The files where nothing tells which track is meant, with those that
    /// may be
    pub unclear: Vec<(FileId, Vec<TrackRef>)>,
    /// Whether only their order matches the tracks of the files
    pub by_order: bool,
}

impl Reach {
    /// Of `tracks`, every one of `kind` that an edit is for, where those of
    /// a file stand together
    pub fn every(kind: TrackKind, tracks: Vec<(FileId, TrackRef)>) -> Reach {
        let of_files = tracks.chunk_by(|(file, _), (next, _)| file == next);
        let of_files = of_files.map(|of| (of[0].0, of.iter().map(|(_, track)| *track).collect()));

        Reach {
            about: format!("every {kind} track"),
            by_order: false,
            tracks: of_files.collect(),
            unclear: Vec::new(),
        }
    }
}

/// The files of `selected` that edits reach, as the table compares them
pub fn compared<'a>(files: &'a Files, selected: &[FileId]) -> Vec<(FileId, &'a Session)> {
    let read = selected.iter().filter_map(|&id| {
        let file = files.get(id)?;
        match &file.probe {
            Probe::Ready(session) if file.job.is_none() => Some((id, &**session)),
            _ => None,
        }
    });

    read.collect()
}

pub fn bulk_files<'a>(read: &[(FileId, &'a Session)]) -> Vec<BulkFile<'a>> {
    let file = |(_, session): &(FileId, &'a Session)| BulkFile {
        context: session.context(),
        spec: &session.edits().spec,
        order: &session.edits().order,
    };

    read.iter().map(file).collect()
}

/// The tracks on the row `key` of `selected`. `None` when there is no such
/// row any more
pub fn row_reach(files: &Files, selected: &[FileId], key: &RowKey) -> Option<Reach> {
    let read = compared(files, selected);
    let row = (rows(&bulk_files(&read)).into_iter()).find(|row| row.key == *key)?;
    let ignored = |place: usize, track: &TrackRef| {
        let (_, session) = read[place];
        session.edits().ignored.contains(track)
    };

    Some(Reach {
        about: key.without_place().to_string(),
        by_order: row.by_order(),
        tracks: (row.members.iter())
            .filter(|(place, track)| !ignored(*place, track))
            .map(|(place, track)| (read[*place].0, vec![*track]))
            .collect(),
        unclear: (row.unclear.into_iter())
            .filter(|(place, tracks)| !tracks.iter().any(|track| ignored(*place, track)))
            .map(|(place, tracks)| (read[place].0, tracks))
            .collect(),
    })
}

/// Whether the tracks on the row `key` of `selected` have different names
pub fn names_differ(files: &Files, selected: &[FileId], key: &RowKey) -> bool {
    let read = compared(files, selected);
    let compared = bulk_files(&read);
    let Some(row) = rows(&compared).into_iter().find(|row| row.key == *key) else {
        return false;
    };
    let names = row.members.iter().map(|(place, track)| {
        let shown = shown_track(*track, read[*place].1);
        shown.and_then(|shown| shown.title)
    });

    Common::of(names) == Some(Common::Mixed)
}

/// Every track of `kind` in `selected` that is not ignored, for `edit`. No
/// file is unclear, since the edit is of all its tracks. A derived track goes
/// with the track it is made from, unless it is extracted: it is then of use
/// without that one
pub fn class_reach(files: &Files, selected: &[FileId], kind: TrackKind, edit: &RowEdit) -> Reach {
    let tracks = compared(files, selected).into_iter();
    let tracks = tracks.flat_map(|(file, session)| {
        let edits = session.edits();
        let all = edits.spec.tracks.iter().chain(&edits.parked);
        let of_kind = all.filter(|track| {
            let r = track.track_ref();
            let passed_by = edits.ignored.contains(&r);
            let extracts = matches!(edit, RowEdit::Extract(_)) || is_extracted(&edits.spec, r);
            track.kind == kind && (!r.is_derived() || extracts) && !passed_by
        });

        of_kind.map(move |track| (file, track.track_ref()))
    });

    Reach::every(kind, tracks.collect())
}

/// Makes `edit` on the tracks of `reach`, and leaves a question in each file
/// it does not fit. An exclusion is a question everywhere at first, and
/// [`settle`] makes it where it takes nothing that other files keep
pub fn make(files: &mut Files, selected: &[FileId], reach: &Reach, edit: &RowEdit) {
    let among = compared(files, selected).into_iter().map(|(file, _)| file);
    let among: Vec<FileId> = among.collect();
    let clear = reach
        .tracks
        .iter()
        .map(|(file, tracks)| (file, tracks, !edit.takes(), Why::Loses(Vec::new())));
    let unclear = reach
        .unclear
        .iter()
        .map(|(file, tracks)| (file, tracks, false, Why::Alike));
    for (file, refs, at_once, why) in clear.chain(unclear) {
        let Some(session) = files.get_mut(*file).and_then(FileEntry::editable) else {
            continue;
        };
        session.edit(|context, edits| {
            // a later edit of the same thing takes the place of a question,
            // which stays for the tracks that this one does not reach
            let mut replaced = None;
            edits.questions.retain_mut(|question| {
                if question.edit.sets_the_same(edit) && question.take_out(refs) {
                    replaced.get_or_insert_with(|| question.edit.clone());
                }
                !question.tracks.is_empty()
            });
            if at_once {
                (refs.iter()).for_each(|track| edit.make(edits, context, *track));
                return;
            }

            let edit = replaced.map_or(edit.clone(), |earlier| edit.after(&earlier));
            if edit.is_made(edits, context, refs) {
                return;
            }
            let tracks = Tracks::of(edits, context);
            let was = refs.iter().map(|track| edit.now(&tracks, *track)).collect();
            edits.questions.push(Question {
                about: reach.about.clone(),
                edit,
                tracks: refs.clone(),
                why,
                among: among.clone(),
                was,
            });
        });
    }

    settle(files, selected);
}

/// Has the copies of the row `key` that wait for an answer follow its edits.
/// `set` is done to them too, and `None` takes them away
pub fn follow_copies(
    files: &mut Files,
    selected: &[FileId],
    key: &RowKey,
    set: Option<&[AudioEdit]>,
) {
    let Some(copy) = key.copy else {
        return;
    };
    let source = key.without_copy().without_place().to_string();
    for &file in selected {
        let Some(session) = files.get_mut(file).and_then(FileEntry::editable) else {
            continue;
        };
        let waits = |question: &Question| match &question.edit {
            RowEdit::Copy(set) => (question.about == source).then(|| set.clone()),
            _ => None,
        };
        if !session
            .edits()
            .questions
            .iter()
            .any(|of| waits(of).is_some())
        {
            continue;
        }

        session.edit(|context, edits| {
            edits.questions = mem::take(&mut edits.questions)
                .into_iter()
                .filter_map(|mut question| {
                    let made = waits(&question);
                    let format = made.as_ref().and_then(|made| {
                        workbench::copy_format(context, *question.tracks.first()?, made)
                    });
                    let of_row =
                        format.is_some_and(|of| (Some(of.0), of.1) == (copy.codec, copy.channels));
                    if let Some(made) = made.filter(|_| of_row) {
                        question.edit = RowEdit::Copy(both(&made, set?));
                    }

                    Some(question)
                })
                .collect();
        });
    }
}

/// Compares the exclusions that wait in `selected` again. One that takes
/// nothing its file alone would lose is made. So the questions of German
/// audio on two rows end once both are excluded. One that was compared with
/// a file that is not among `selected`, or that a job holds, waits on
pub fn settle(files: &mut Files, selected: &[FileId]) {
    // an exclusion that is made can change what another one takes
    while settle_once(files, selected) {}
}

/// Returns whether an exclusion was made
fn settle_once(files: &mut Files, selected: &[FileId]) -> bool {
    let mut any_made = false;
    for (file, stand) in what_stands(files, selected) {
        let Some(session) = files.get_mut(file).and_then(FileEntry::editable) else {
            continue;
        };
        let before = &session.edits().questions;
        let after: Vec<&Question> = stand
            .iter()
            .filter_map(|(q, stands)| stands.then_some(q))
            .collect();
        if before.iter().eq(after) {
            continue;
        }
        if stand.iter().all(|(_, stands)| *stands) {
            session.tell_why(stand.into_iter().map(|(question, _)| question).collect());
            continue;
        }

        session.edit(|context, edits| {
            edits.questions.clear();
            for (question, stands) in stand {
                if stands {
                    edits.questions.push(question);
                } else {
                    question.make(edits, context);
                    any_made = true;
                }
            }
        });
    }

    any_made
}

/// Tracks, each of the file at a place among those compared
type Placed = Vec<(usize, TrackRef)>;

/// The questions of each file that has one, each with what the file loses
/// now, and with whether it stands
fn what_stands(files: &Files, selected: &[FileId]) -> Vec<(FileId, Vec<(Question, bool)>)> {
    let read = compared(files, selected);
    let compared = bulk_files(&read);
    let waiting = |is: fn(&Why) -> bool| -> Placed {
        let of_file = |place: usize| {
            let questions = read[place].1.edits().questions.iter();
            let questions =
                questions.filter(move |question| question.edit.takes() && is(&question.why));
            questions
                .flat_map(move |question| question.tracks.iter().map(move |track| (place, *track)))
        };
        (0..read.len()).flat_map(of_file).collect()
    };
    let asked = waiting(|why| matches!(why, Why::Loses(_)));
    let unclear = waiting(|why| *why == Why::Alike);
    if asked.is_empty() {
        return Vec::new();
    }

    let mut losing = Losing::of(&compared, &asked, &unclear);
    let mut found = Vec::new();
    for (place, (file, session)) in read.iter().enumerate() {
        let questions = &session.edits().questions;
        if questions.is_empty() {
            continue;
        }

        let own = |tracks: &Placed| -> Vec<TrackRef> {
            let of_file = tracks.iter().filter(|(of, _)| *of == place);
            of_file.map(|(_, track)| *track).collect()
        };
        let loses_together = losing.lost_by(place, &own(&asked), &own(&unclear));
        // of several, each is asked about for what it takes itself. Those
        // that wait in the file for another reason take nothing yet
        let several = questions.len() > 1;
        let mut gone = Vec::new();
        let mut stand = Vec::new();
        for question in questions {
            let mut question = question.clone();
            if question.why == Why::Alike {
                stand.push((question, true));
                continue;
            }

            let loses = if several && !loses_together.is_empty() {
                let with_own = [&gone[..], &question.tracks].concat();
                let loses = losing.lost_by(place, &with_own, &[]);
                if loses.is_empty() {
                    gone = with_own;
                }
                loses
            } else {
                loses_together.clone()
            };
            let all_there = question
                .among
                .iter()
                .all(|of| read.iter().any(|(file, _)| file == of));
            let stands = !loses.is_empty() || !all_there;
            if !loses.is_empty() {
                question.why = Why::Loses(loses);
            }
            stand.push((question, stands));
        }
        found.push((*file, stand));
    }
    hold_with_most(&mut found, &read, &asked, &unclear);

    found
}

/// Has a question stand in the files where nothing would be lost, once it
/// stands in at least half of those that wait for the same exclusion. These
/// may well keep the track, and the file would then be the one that lost it
/// unasked. Where few of them ask, the exclusion holds for the others.
/// `found` is of `read`, and has the files that have a question
fn hold_with_most(
    found: &mut [(FileId, Vec<(Question, bool)>)],
    read: &[(FileId, &Session)],
    asked: &Placed,
    unclear: &Placed,
) {
    let same = |a: &Question, b: &Question| a.about == b.about && a.edit == b.edit;
    let mut waiting: Vec<Question> = Vec::new();
    for (question, _) in found.iter().flat_map(|(_, stand)| stand) {
        if question.why != Why::Alike && !waiting.iter().any(|of| same(of, question)) {
            waiting.push(question.clone());
        }
    }

    for question in waiting {
        let of_it = |(of, _): &&mut (Question, bool)| of.why != Why::Alike && same(of, &question);
        let mut stands: Vec<(usize, &mut (Question, bool))> = Vec::new();
        for (file, stand) in found.iter_mut() {
            let Some(place) = read.iter().position(|(of, _)| of == file) else {
                continue;
            };
            stands.extend(stand.iter_mut().filter(of_it).map(|of| (place, of)));
        }
        let (refused, made): (Vec<_>, Vec<_>) = stands.into_iter().partition(|(_, of)| of.1);
        if made.is_empty() || refused.len() < made.len() {
            continue;
        }

        // what is lost if the files that ask say no
        let is_kept = |(place, track): &(usize, TrackRef)| {
            let mut refused = refused.iter();
            refused.any(|(at, (of, _))| at == place && of.tracks.contains(track))
        };
        let gone: Placed = asked.iter().filter(|of| !is_kept(of)).copied().collect();
        let mut losing = Losing::of(&bulk_files(read), &gone, unclear);
        for (place, (question, stands)) in made {
            let loses = losing.lost_by(place, &question.tracks, &[]);
            if !loses.is_empty() {
                question.why = Why::Loses(loses);
                *stands = true;
            }
        }
    }
}

/// What files lose while some of them do not yet know which of their tracks
/// goes
struct Losing {
    /// With those tracks gone too. Such a file does not count as one that
    /// keeps them, or else every other file would ask
    with_unclear: Keeping,
    /// With those tracks kept, as they are if the answer is no
    without: Keeping,
}

impl Losing {
    fn of(files: &[BulkFile<'_>], gone: &Placed, unclear: &Placed) -> Losing {
        let with_unclear: Placed = gone.iter().chain(unclear).copied().collect();

        Losing {
            with_unclear: Keeping::of(files, &with_unclear),
            without: Keeping::of(files, gone),
        }
    }

    /// What the file at `place` loses when `gone` go of its own tracks, and
    /// perhaps `unclear`. A file that would be left without audio or main
    /// audio asks even where only the answer of an unclear one leaves some
    /// there
    fn lost_by(&mut self, place: usize, gone: &[TrackRef], unclear: &[TrackRef]) -> Vec<Loss> {
        let mut lost = self.without.lost_by(place, gone);
        lost.retain(|loss| matches!(loss, Loss::Audio | Loss::MainAudio));
        // a file that loses all its audio is not told of each language
        let audio_told = !lost.is_empty();
        let with_unclear = [gone, unclear].concat();
        let more = self.with_unclear.lost_by(place, &with_unclear).into_iter();
        lost.extend(more.filter(|loss| !audio_told || matches!(loss, Loss::SubtitlesIn(_))));

        lost
    }
}

/// Answers the question about `edit` on `about` in each file of `of`: the
/// edit is made there too, or it is not
pub fn answer(
    files: &mut Files,
    selected: &[FileId],
    of: &[FileId],
    (about, edit): (&str, &RowEdit),
    yes: bool,
) {
    for &file in of {
        let Some(session) = files.get_mut(file).and_then(FileEntry::editable) else {
            continue;
        };
        session.edit(|context, edits| {
            let is_it = |question: &mut Question| question.about == about && question.edit == *edit;
            let answered: Vec<Question> = edits.questions.extract_if(.., is_it).collect();
            for question in answered.into_iter().filter(|_| yes) {
                question.make(edits, context);
            }
        });
    }

    settle(files, selected);
}

impl Question {
    #[cfg(test)]
    pub fn for_tests(edit: RowEdit, tracks: Vec<TrackRef>, why: Why) -> Question {
        Question {
            about: "PGS en".to_owned(),
            among: Vec::new(),
            was: Vec::new(),
            edit,
            tracks,
            why,
        }
    }

    /// Has the question be about `tracks` no more. Returns whether it was
    /// about one of them
    pub fn take_out(&mut self, tracks: &[TrackRef]) -> bool {
        let before = self.tracks.len();
        let mut was = self.was.iter();
        let mut left = Vec::new();
        self.tracks.retain(|track| {
            let was = was.next();
            let stays = !tracks.contains(track);
            left.extend(was.filter(|_| stays).cloned());
            stays
        });
        self.was = left;

        self.tracks.len() != before
    }

    /// Makes the edit it is about
    fn make(&self, edits: &mut Edits, context: &PlanContext) {
        for track in &self.tracks {
            self.edit.make(edits, context, *track);
        }
    }
}

/// Ends each question whose tracks were edited in the file itself. Every
/// edit of a file ends here (`Session::refresh`)
pub fn follow(edits: &mut Edits, context: &PlanContext) {
    if edits.questions.is_empty() {
        return;
    }

    let mut questions = mem::take(&mut edits.questions);
    let tracks = Tracks::of(edits, context);
    questions.retain(|question| {
        let now = question
            .tracks
            .iter()
            .map(|track| question.edit.now(&tracks, *track));
        now.eq(question.was.iter().cloned())
    });
    edits.questions = questions;
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{audio, subtitle, video};

    use super::*;
    use crate::bulk::testing::rail;

    /// An audio track of `codec`, in `language`
    fn sound(id: u32, codec: &str, language: &str) -> Track {
        let mut track = audio(id);
        if let Track::Audio(audio) = &mut track {
            audio.common.codec = codec.to_owned();
            audio.common.language = Some(language.to_owned());
            audio.common.title = None;
        }
        track
    }

    fn ids(files: &Files) -> Vec<FileId> {
        files.iter().map(|file| file.id).collect()
    }

    /// Does `edit` to the row that the track `track` of the first file is on
    fn press(files: &mut Files, track: (usize, u64), edit: &RowEdit) {
        let selected = ids(files);
        let of = (selected[track.0], TrackRef::input(track.1));
        let read = compared(files, &selected);
        let rows = rows(&bulk_files(&read));
        let holds = |members: &[(usize, TrackRef)]| {
            members
                .iter()
                .any(|(place, track)| (read[*place].0, *track) == of)
        };
        let row = rows.iter().find(|row| holds(&row.members)).expect("a row");
        let reach = row_reach(files, &selected, &row.key).expect("the row");
        make(files, &selected, &reach, edit);
    }

    /// The tracks each file keeps
    fn kept(files: &Files) -> Vec<Vec<u64>> {
        let kept = |file: &FileEntry| match &file.probe {
            Probe::Ready(session) => {
                let tracks = session.edits().spec.tracks.iter();
                tracks.map(|track| track.track_ref().id).collect()
            }
            _ => Vec::new(),
        };

        files.iter().map(kept).collect()
    }

    fn questions(files: &Files) -> Vec<usize> {
        let count = |file: &FileEntry| match &file.probe {
            Probe::Ready(session) => session.edits().questions.len(),
            _ => 0,
        };

        files.iter().map(count).collect()
    }

    fn answer_all(files: &mut Files, about: &str, edit: &RowEdit, yes: bool) {
        let selected = ids(files);
        answer(files, &selected, &selected, (about, edit), yes);
    }

    const EXCLUDE: RowEdit = RowEdit::Keep(false);

    #[test]
    fn a_press_reaches_the_track_of_each_file_whatever_its_number() {
        let mut files = rail(&[
            vec![video(0), sound(1, "ac3", "en"), sound(2, "truehd", "en")],
            vec![video(0), sound(1, "truehd", "en"), sound(2, "ac3", "en")],
        ]);
        press(&mut files, (0, 1), &EXCLUDE);
        assert_eq!(kept(&files), [[0, 2], [0, 1]]);
        // a press says what it sets, so again changes nothing
        press(&mut files, (0, 1), &EXCLUDE);
        assert_eq!(kept(&files), [[0, 2], [0, 1]]);
        assert_eq!(questions(&files), [0, 0]);
    }

    /// Three files have one such track, and the fourth has two alike
    fn with_an_unclear_file() -> Files {
        let one = vec![video(0), sound(1, "ac3", "en"), subtitle(2)];
        let two = vec![video(0), sound(1, "ac3", "en"), subtitle(2), subtitle(3)];
        rail(&[one.clone(), one.clone(), one, two])
    }

    /// Files whose two English sounds are both excluded, one row after the
    /// other. `more` has German sound too, and `only` nothing else
    fn without_english(only: usize, more: usize) -> Files {
        let english = [video(0), sound(1, "ac3", "en"), sound(2, "truehd", "en")];
        let mut tracks = vec![english.to_vec(); only];
        tracks.extend(vec![
            [&english[..], &[sound(3, "ac3", "de")]].concat();
            more
        ]);
        let mut files = rail(&tracks);
        press(&mut files, (0, 1), &EXCLUDE);
        press(&mut files, (0, 2), &EXCLUDE);

        files
    }

    #[test]
    fn a_file_is_asked_with_most_of_the_others_before_it_loses_what_they_may_keep() {
        let mut files = without_english(2, 1);
        assert_eq!(questions(&files), [1; 3]);
        let selected = ids(&files);
        let Probe::Ready(session) = &files.iter().next().unwrap().probe else {
            unreachable!()
        };
        let about = session.edits().questions[0].about.clone();
        answer(&mut files, &selected, &selected, (&about, &EXCLUDE), false);
        assert_eq!(kept(&files), [vec![0, 2], vec![0, 2], vec![0, 2, 3]]);
        assert_eq!(questions(&files), [0; 3]);

        // one odd file does not have the whole season ask
        let files = without_english(1, 3);
        assert_eq!(questions(&files), [1, 0, 0, 0]);
        assert_eq!(kept(&files)[1..], vec![vec![0, 3]; 3]);
    }

    #[test]
    fn a_file_whose_tracks_are_alike_is_left_as_it_is_until_it_is_answered() {
        for (yes, left) in [(true, vec![0, 1]), (false, vec![0, 1, 2, 3])] {
            let mut files = with_an_unclear_file();
            press(&mut files, (0, 2), &EXCLUDE);
            assert_eq!(kept(&files)[..3], [[0, 1], [0, 1], [0, 1]]);
            assert_eq!(kept(&files)[3], [0, 1, 2, 3]);
            assert_eq!(questions(&files), [0, 0, 0, 1]);

            let about = match &files.iter().last().unwrap().probe {
                Probe::Ready(session) => session.edits().questions[0].about.clone(),
                _ => unreachable!("a read file"),
            };
            answer_all(&mut files, &about, &EXCLUDE, yes);
            assert_eq!(kept(&files)[3], left);
            assert_eq!(questions(&files), [0; 4]);
        }
    }

    #[test]
    fn a_later_press_of_the_same_kind_takes_the_place_of_a_question() {
        let mut files = with_an_unclear_file();
        press(&mut files, (0, 2), &EXCLUDE);
        let forced = RowEdit::Flag(TrackFlag::Forced, true);
        press(&mut files, (0, 2), &forced);
        assert_eq!(
            questions(&files),
            [0, 0, 0, 2],
            "another kind asks beside it"
        );

        press(&mut files, (0, 2), &RowEdit::Keep(true));
        assert_eq!(questions(&files), [0, 0, 0, 1], "all are kept, as asked");
        assert_eq!(kept(&files)[0], [0, 1, 2]);
    }

    #[test]
    fn an_edit_in_the_file_itself_ends_the_question_it_is_about() {
        let mut files = with_an_unclear_file();
        press(&mut files, (0, 2), &EXCLUDE);
        let edit = |files: &mut Files, edit: RowEdit, track| {
            let session = files.iter_mut().last().unwrap().editable().unwrap();
            session.edit(|context, edits| {
                edit.make(edits, context, TrackRef::input(track));
            });
        };
        edit(&mut files, RowEdit::Language("ja".to_owned()), 3);
        edit(&mut files, EXCLUDE, 1);
        assert_eq!(questions(&files)[3], 1, "neither is what it asks about");
        edit(&mut files, EXCLUDE, 3);
        assert_eq!(questions(&files)[3], 0);
        assert_eq!(kept(&files)[3], [0, 2]);
    }

    #[test]
    fn a_file_that_would_lose_its_last_main_audio_asks() {
        let both = vec![video(0), sound(1, "ac3", "en"), sound(2, "truehd", "en")];
        let mut files = rail(&[both.clone(), both, vec![video(0), sound(1, "ac3", "en")]]);
        press(&mut files, (0, 1), &EXCLUDE);

        assert_eq!(kept(&files), [vec![0, 2], vec![0, 2], vec![0, 1]]);
        assert_eq!(questions(&files), [0, 0, 1]);
    }

    /// Both rows of the German audio go. The first press asks, since other
    /// files still have it, and the second answers by itself
    #[test]
    fn a_question_ends_once_no_other_file_keeps_what_its_file_would_lose() {
        let with = |codec| vec![video(0), sound(1, "ac3", "en"), sound(2, codec, "de")];
        let mut files = rail(&[with("ac3"), with("dts"), with("ac3"), with("dts")]);
        press(&mut files, (0, 2), &EXCLUDE);
        assert_eq!(questions(&files), [1, 0, 1, 0]);
        assert_eq!(kept(&files), vec![vec![0, 1, 2]; 4]);

        press(&mut files, (1, 2), &EXCLUDE);
        assert_eq!(questions(&files), [0; 4]);
        assert_eq!(kept(&files), vec![vec![0, 1]; 4]);
    }

    #[test]
    fn a_loss_holds_back_no_other_exclusion_of_its_file() {
        let both = vec![
            video(0),
            sound(1, "ac3", "en"),
            sound(2, "truehd", "en"),
            subtitle(3),
        ];
        let one = vec![video(0), sound(1, "ac3", "en"), subtitle(3)];
        let mut files = rail(&[both.clone(), both, one]);
        press(&mut files, (0, 1), &EXCLUDE);
        press(&mut files, (0, 3), &EXCLUDE);

        assert_eq!(questions(&files), [0, 0, 1]);
        assert_eq!(kept(&files), [vec![0, 2], vec![0, 2], vec![0, 1]]);
    }

    #[test]
    fn to_exclude_every_track_of_a_kind_asks_nothing() {
        let mut files = with_an_unclear_file();
        let selected = ids(&files);
        let reach = class_reach(&files, &selected, TrackKind::Subtitle, &EXCLUDE);
        make(&mut files, &selected, &reach, &EXCLUDE);

        assert_eq!(kept(&files), vec![vec![0, 1]; 4]);
        assert_eq!(questions(&files), [0; 4]);
    }
}
