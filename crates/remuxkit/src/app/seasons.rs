//! Tests of what edits do to the files of a season, from the messages of the
//! panes on

use std::path::{Path, PathBuf};

use iced::keyboard::Modifiers;
use remuxkit_core::bulk::{BulkFile, DvGoal, RowKey, rows};
use remuxkit_core::probe::{Track, TrackKind};
use remuxkit_core::spec::{
    DvTarget, ExtractRef, Intents, PeakSource, TrackFlag, TrackRef, TrackSync,
};
use remuxkit_core::testing::{
    audio, dolby_vision_7, hdr10, numbered_matroska_info, subtitle, video,
};
use remuxkit_core::tools::Tools;

use super::{App, Message};
use crate::bulk::{self, OrderAnswer, RowEdit};
use crate::files::{FileId, JobState, Probe, Session, failed_job};
use crate::jobs;
use crate::workbench::{self, Scope, SyncField};

const EXCLUDE: RowEdit = RowEdit::Keep(false);

/// An app with files of these tracks, all selected. A queued job waits
pub(super) fn season(files: &[Vec<Track>]) -> (App, Vec<FileId>) {
    let mut app = App::new(Tools::default());
    app.paused = true;
    let mut ids = Vec::new();
    for (at, tracks) in files.iter().enumerate() {
        let path = PathBuf::from(format!("m/{at}.mkv"));
        let (id, _) = app.files.open(path.clone());
        let probe = Probe::ready(numbered_matroska_info(tracks.clone()), &path);
        app.files.get_mut(id).unwrap().probe = probe;
        ids.push(id);
    }
    let _ = app.update(Message::SelectAll);

    (app, ids)
}

pub(super) fn session(app: &App, file: FileId) -> &Session {
    match &app.files.get(file).unwrap().probe {
        Probe::Ready(session) => session,
        _ => unreachable!("a read file"),
    }
}

pub(super) fn send(app: &mut App, message: bulk::Message) {
    let _ = app.update(Message::Bulk(message));
}

/// The row that `track` of `file` is on
pub(super) fn row_of(app: &App, file: FileId, track: TrackRef) -> RowKey {
    let files = app.selected_files().into_iter();
    let files = files.filter(|file| file.job.is_none());
    let ids: Vec<FileId> = files.map(|file| file.id).collect();
    let compared = ids.iter().map(|id| {
        let session = session(app, *id);
        BulkFile {
            context: session.context(),
            spec: &session.edits().spec,
            order: &session.edits().order,
        }
    });
    let rows = rows(&compared.collect::<Vec<_>>());
    let place = ids.iter().position(|id| *id == file).unwrap();
    let row = rows
        .iter()
        .find(|row| row.members.contains(&(place, track)));

    row.expect("a row").key.clone()
}

/// Does `edit` to the row that the track `track` of `file` is on
pub(super) fn press(app: &mut App, file: FileId, track: u64, edit: RowEdit) {
    let row = row_of(app, file, TrackRef::input(track));
    send(app, bulk::Message::Edit(row, edit));
}

pub(super) fn kept(app: &App, file: FileId) -> Vec<u64> {
    let tracks = session(app, file).edits().spec.tracks.iter();

    tracks.map(|track| track.track_ref().id).collect()
}

/// What `file` is asked
fn asks(app: &App, file: FileId) -> Vec<String> {
    let questions = session(app, file).edits().questions.iter();

    questions.map(|question| question.words()).collect()
}

/// What the Dolby Vision of the first track of `file` becomes. `None` for
/// what it is
pub(super) fn target(app: &App, file: FileId) -> Option<DvTarget> {
    let transform = (session(app, file).edits().spec).transform(TrackRef::input(0));
    let set = transform.and_then(Intents::video)?.dolby_vision.as_ref()?;

    Some(set.target)
}

/// Picks `goal` in the pane of every video track
pub(super) fn set_goal(app: &mut App, goal: Option<DvGoal>) {
    let every = bulk::Scope::every(TrackKind::Video);
    send(app, bulk::Message::Processing(every));
    send(app, bulk::Message::Pane(workbench::Message::Goal(goal)));
}

/// The files that Apply queues
pub(super) fn will_change(app: &App) -> Vec<FileId> {
    bulk::changing(&app.selected_files(), &app.files)
}

/// A nameless audio track
pub(super) fn sound(id: u32, codec: &str, language: &str) -> Track {
    let mut track = audio(id);
    if let Track::Audio(audio) = &mut track {
        audio.common.codec = codec.to_owned();
        audio.common.language = Some(language.to_owned());
        audio.common.title = None;
    }

    track
}

/// A nameless subtitle track of this size
fn sized(id: u32, bytes: u64) -> Track {
    let mut track = subtitle(id);
    if let Track::Subtitle(subtitle) = &mut track {
        subtitle.common.size_bytes = Some(bytes);
    }

    track
}

/// Presses the row of `file` on the rail with Ctrl or Cmd held
pub(super) fn add_to_selection(app: &mut App, file: FileId) {
    let _ = app.update(Message::Modifiers(Modifiers::COMMAND));
    let _ = app.update(Message::RailRow(file));
    let _ = app.update(Message::Modifiers(Modifiers::empty()));
}

/// Two files with AC-3 and TrueHD, and two with the AC-3 alone, which are
/// asked whether it goes
fn two_with_only_the_ac3() -> (App, Vec<FileId>) {
    let both = || vec![video(0), sound(1, "ac3", "en"), sound(2, "truehd", "en")];
    let one = || vec![video(0), sound(1, "ac3", "en")];
    let (mut app, ids) = season(&[both(), both(), one(), one()]);
    press(&mut app, ids[0], 1, EXCLUDE);
    assert_eq!(will_change(&app), ids[..2]);
    assert_eq!([&ids[2], &ids[3]].map(|id| asks(&app, *id).len()), [1, 1]);

    (app, ids)
}

#[test]
fn a_question_stays_until_it_is_answered_whatever_becomes_of_the_other_files() {
    // their jobs were queued, and the selection was left and came back
    let (mut app, ids) = two_with_only_the_ac3();
    send(&mut app, bulk::Message::Apply);
    assert_eq!(app.queue, ids[..2].to_vec());
    let _ = app.update(Message::Select(ids[2]));
    let _ = app.update(Message::BackToSelection);
    press(&mut app, ids[2], 0, RowEdit::Name("Film".to_owned()));
    assert_eq!(kept(&app, ids[2]), [0, 1]);
    assert_eq!(will_change(&app), []);

    // they are not selected
    let (mut app, ids) = two_with_only_the_ac3();
    let _ = app.update(Message::Select(ids[2]));
    add_to_selection(&mut app, ids[3]);
    assert_eq!(asks(&app, ids[2]), ["Excluding AC-3 en leaves no audio"]);
    assert_eq!(kept(&app, ids[2]), [0, 1]);

    // they are not on the rail
    let (mut app, ids) = two_with_only_the_ac3();
    let _ = app.update(Message::Remove(ids[0]));
    let _ = app.update(Message::Remove(ids[1]));
    press(&mut app, ids[2], 0, RowEdit::Name("Film".to_owned()));
    assert_eq!(kept(&app, ids[2]), [0, 1]);
}

#[test]
fn a_track_that_is_ignored_is_asked_about_no_more() {
    let german = |codec| vec![video(0), sound(1, "ac3", "en"), sound(2, codec, "de")];
    let (mut app, ids) = season(&[german("ac3"), german("dts"), german("dts")]);
    press(&mut app, ids[0], 2, EXCLUDE);
    assert_eq!(asks(&app, ids[0]).len(), 1);
    let ignored = vec![(ids[0], TrackRef::input(2))];
    send(&mut app, bulk::Message::Ignore(ignored, true));
    assert_eq!(asks(&app, ids[0]).len(), 0);

    press(&mut app, ids[1], 2, EXCLUDE);
    assert_eq!(kept(&app, ids[0]), [0, 1, 2]);
    // it keeps its German, so the others are asked about theirs
    assert_eq!(asks(&app, ids[1]).len(), 1);
}

#[test]
fn a_row_that_is_kept_again_leaves_the_question_about_the_other_tracks() {
    let tracks = || vec![video(0), sound(1, "ac3", "en"), sound(2, "dts", "en")];
    let (mut app, ids) = season(&[tracks(), tracks()]);
    // the first file keeps its AC-3, so the other is asked about both of its
    let ignored = vec![(ids[0], TrackRef::input(1))];
    send(&mut app, bulk::Message::Ignore(ignored, true));
    send(&mut app, bulk::Message::EditAll(TrackKind::Audio, EXCLUDE));
    assert_eq!(kept(&app, ids[0]), [0, 1]);
    assert_eq!(kept(&app, ids[1]), [0, 1, 2]);
    assert_eq!(asks(&app, ids[1]).len(), 1);

    // with the AC-3 kept, the DTS is no loss, so it goes as in the other
    press(&mut app, ids[1], 1, RowEdit::Keep(true));
    assert_eq!(kept(&app, ids[1]), [0, 1]);
    assert_eq!(asks(&app, ids[1]).len(), 0);
}

#[test]
fn a_file_that_does_not_know_which_track_goes_loses_nothing_to_that_yet() {
    let one = || {
        vec![
            video(0),
            sound(1, "ac3", "en"),
            sound(2, "truehd", "en"),
            subtitle(4),
        ]
    };
    let two = vec![
        video(0),
        sound(1, "ac3", "en"),
        sound(2, "ac3", "en"),
        subtitle(4),
    ];
    let (mut app, ids) = season(&[one(), one(), two]);
    press(&mut app, ids[0], 1, EXCLUDE);
    press(&mut app, ids[0], 4, EXCLUDE);
    assert_eq!(asks(&app, ids[2]), ["2 tracks match AC-3 en"]);
    assert_eq!(kept(&app, ids[2]), [0, 1, 2]);
}

#[test]
fn files_whose_only_audio_goes_ask_while_an_unclear_one_may_keep_its_own() {
    let one = || vec![video(0), sound(1, "ac3", "en")];
    let two = || vec![video(0), sound(1, "ac3", "en"), sound(2, "ac3", "en")];
    for (yes, left) in [(false, 1), (true, 0)] {
        let (mut app, ids) = season(&[one(), one(), two()]);
        press(&mut app, ids[0], 1, EXCLUDE);
        assert_eq!(asks(&app, ids[0]).len(), 1);
        assert_eq!(kept(&app, ids[0]), [0, 1]);

        let about = session(&app, ids[2]).edits().questions[0].about.clone();
        let answer = bulk::Message::Answer(vec![ids[2]], (about, EXCLUDE), yes);
        send(&mut app, answer);
        // once it goes everywhere, it is what was asked for
        assert_eq!(asks(&app, ids[0]).len(), left);
        assert_eq!(kept(&app, ids[0]).len(), 1 + left);
    }
}

/// Files with two nameless subtitles, the larger one second. The last of the
/// four has them the other way round
fn by_order(files: usize) -> (App, Vec<FileId>) {
    let usual = vec![video(0), sized(1, 1000), sized(2, 2000)];
    let swapped = vec![video(0), sized(1, 2000), sized(2, 1000)];
    let mut season_of = vec![usual; files];
    if let Some(last) = season_of.get_mut(3) {
        *last = swapped;
    }

    season(&season_of)
}

#[test]
fn a_file_that_was_skipped_is_asked_about_again_once_it_is_back() {
    for back in [bulk::Message::Undo, bulk::Message::ResetAll] {
        let (mut app, ids) = by_order(4);
        press(&mut app, ids[0], 2, EXCLUDE);
        send(&mut app, bulk::Message::Order(OrderAnswer::Skip));
        assert_eq!(kept(&app, ids[0]), [0, 1]);
        assert_eq!(kept(&app, ids[3]), [0, 1, 2]);

        send(&mut app, back);
        press(&mut app, ids[0], 2, EXCLUDE);
        assert_eq!(kept(&app, ids[3]), [0, 1, 2]);
        assert!(app.bulk.waits());
    }
}

#[test]
fn an_order_that_held_in_all_files_is_asked_about_again_after_undo() {
    for back in [bulk::Message::Undo, bulk::Message::ResetAll] {
        let (mut app, ids) = by_order(4);
        press(&mut app, ids[0], 2, EXCLUDE);
        send(&mut app, bulk::Message::Order(OrderAnswer::All));
        assert_eq!(kept(&app, ids[3]), [0, 1]);

        send(&mut app, back);
        press(&mut app, ids[0], 2, EXCLUDE);
        assert!(app.bulk.waits());
        assert_eq!(kept(&app, ids[3]), [0, 1, 2]);
    }

    // the answer of an earlier edit stands
    let (mut app, ids) = by_order(3);
    press(&mut app, ids[0], 2, EXCLUDE);
    send(&mut app, bulk::Message::Order(OrderAnswer::All));
    press(&mut app, ids[0], 1, RowEdit::Name("Full".to_owned()));
    send(&mut app, bulk::Message::Undo);
    press(&mut app, ids[0], 1, RowEdit::Name("English".to_owned()));
    assert!(!app.bulk.waits());
}

#[test]
fn an_order_that_held_in_each_half_of_a_season_is_asked_about_for_the_whole() {
    let usual = || vec![video(0), sized(1, 1000), sized(2, 2000)];
    let swapped = || vec![video(0), sized(1, 2000), sized(2, 1000)];
    let (mut app, ids) = season(&[usual(), usual(), swapped(), swapped()]);
    for half in ids.chunks(2) {
        app.bulk.select(half.to_vec());
        press(
            &mut app,
            half[0],
            1,
            RowEdit::Flag(TrackFlag::Original, true),
        );
        send(&mut app, bulk::Message::Order(OrderAnswer::All));
        press(
            &mut app,
            half[0],
            2,
            RowEdit::Flag(TrackFlag::Original, true),
        );
        assert!(!app.bulk.waits(), "one answer is for the half");
    }

    let _ = app.update(Message::SelectAll);
    press(&mut app, ids[0], 2, EXCLUDE);
    assert!(app.bulk.waits());
    assert_eq!(kept(&app, ids[2]), [0, 1, 2]);
}

#[test]
fn undo_gives_up_what_is_typed_or_waits_before_it_takes_an_edit_back() {
    let (mut app, ids) = by_order(2);
    press(&mut app, ids[0], 0, RowEdit::Name("Film".to_owned()));
    let film = |app: &App| session(app, ids[1]).edits().spec.tracks[0].name.clone();
    let named = film(&app);

    let row = row_of(&app, ids[0], TrackRef::input(1));
    send(&mut app, bulk::Message::EditName(row.clone()));
    send(&mut app, bulk::Message::NameTyped(row, "F".to_owned()));
    send(&mut app, bulk::Message::Undo);
    assert!(!app.bulk.waits());
    press(&mut app, ids[0], 2, EXCLUDE);
    assert!(app.bulk.waits());
    send(&mut app, bulk::Message::Undo);
    assert!(!app.bulk.waits());
    assert_eq!(film(&app), named);
    assert_eq!(kept(&app, ids[1]), [0, 1, 2]);

    send(&mut app, bulk::Message::Undo);
    assert_ne!(film(&app), named);
}

#[test]
fn what_is_typed_and_taken_away_again_leaves_nothing_to_undo() {
    let (mut app, ids) = season(&vec![vec![video(0), audio(1)]; 2]);
    let any = Scope::Track(TrackRef::input(0));
    press(&mut app, ids[0], 1, RowEdit::Name("Main".to_owned()));
    let row = bulk::Scope {
        kind: TrackKind::Audio,
        row: Some(vec![(ids[0], TrackRef::input(1))]),
    };
    send(&mut app, bulk::Message::Processing(row));
    let on = workbench::Message::SyncSwitch(any, true);
    send(&mut app, bulk::Message::Pane(on));
    for typed in ["5", "50", "5", "0"] {
        let typed = workbench::Message::SyncDraft(any, SyncField::Shift, typed.to_owned());
        send(&mut app, bulk::Message::Pane(typed));
    }

    // the switch is the last edit that changed something
    let synced = |app: &App| {
        let spec = &session(app, ids[0]).edits().spec;
        let sync = spec.transform(TrackRef::input(1));
        sync.and_then(Intents::sync).is_some()
    };
    assert!(synced(&app));
    send(&mut app, bulk::Message::Undo);
    assert!(!synced(&app));
}

#[test]
fn a_look_at_a_file_alone_leaves_undo_as_it_was() {
    let (mut app, ids) = season(&vec![vec![video(0), audio(1)]; 2]);
    press(&mut app, ids[0], 1, EXCLUDE);
    let _ = app.update(Message::Select(ids[0]));
    let video = TrackRef::input(0);
    for look in [Some(Scope::Track(video)), None] {
        let look = workbench::Message::Processing(look);
        let _ = app.update(Message::Workbench(look));
    }
    let _ = app.update(Message::BackToSelection);
    send(&mut app, bulk::Message::Undo);
    assert_eq!(kept(&app, ids[1]), [0, 1]);
}

#[test]
fn a_name_that_is_typed_takes_the_place_of_an_edit_that_waits() {
    let (mut app, ids) = by_order(2);
    press(&mut app, ids[0], 2, EXCLUDE);
    assert!(app.bulk.waits());

    // the strip goes with the first key, so no answer to it can be pressed
    let row = row_of(&app, ids[0], TrackRef::input(0));
    send(&mut app, bulk::Message::NameTyped(row, "F".to_owned()));
    assert!(!app.bulk.waits());
}

#[test]
fn no_job_is_queued_and_no_row_edited_while_a_name_waits_for_an_answer() {
    let (mut app, ids) = by_order(2);
    press(&mut app, ids[0], 0, RowEdit::Name("Film".to_owned()));
    let row = row_of(&app, ids[0], TrackRef::input(2));
    send(&mut app, bulk::Message::NameTyped(row, "SDH".to_owned()));
    send(&mut app, bulk::Message::Apply);
    assert!(app.queue.is_empty());

    let video = row_of(&app, ids[0], TrackRef::input(0));
    let edit = RowEdit::Name("Other".to_owned());
    send(&mut app, bulk::Message::Edit(video, edit));
    assert!(app.bulk.name_waits());

    send(&mut app, bulk::Message::Order(OrderAnswer::All));
    send(&mut app, bulk::Message::Apply);
    assert_eq!(app.queue.len(), 2);
    let spec = &session(&app, ids[1]).edits().spec;
    let names: Vec<_> = spec.tracks.iter().map(|track| track.name.clone()).collect();
    let set = |name: &str| remuxkit_core::spec::Edit::Set(name.to_owned());
    assert_eq!((&names[0], &names[2]), (&set("Film"), &set("SDH")));
}

pub(super) const TO_81: DvTarget = DvTarget::Profile81;

#[test]
fn the_goal_passes_a_track_by_that_is_ignored() {
    let (mut app, ids) = season(&[vec![dolby_vision_7(0)], vec![dolby_vision_7(0)]]);
    let ignored = vec![(ids[1], TrackRef::input(0))];
    send(&mut app, bulk::Message::Ignore(ignored.clone(), true));
    set_goal(&mut app, Some(DvGoal::of(TO_81)));
    assert_eq!(
        [target(&app, ids[0]), target(&app, ids[1])],
        [Some(TO_81), None]
    );

    // ignored later, it keeps what it was given
    send(&mut app, bulk::Message::Ignore(ignored.clone(), false));
    assert_eq!(target(&app, ids[1]), Some(TO_81), "the goal still stands");
    send(&mut app, bulk::Message::Ignore(ignored, true));
    set_goal(&mut app, None);
    assert_eq!(
        [target(&app, ids[0]), target(&app, ids[1])],
        [None, Some(TO_81)]
    );
}

#[test]
fn an_excluded_track_has_its_own_dolby_vision_back_with_the_others() {
    let file = || vec![dolby_vision_7(0), video(1)];
    let (mut app, ids) = season(&[file(), file()]);
    set_goal(&mut app, Some(DvGoal::of(TO_81)));
    press(&mut app, ids[0], 0, EXCLUDE);
    set_goal(&mut app, None);
    press(&mut app, ids[0], 0, RowEdit::Keep(true));
    assert_eq!(target(&app, ids[0]), None);
}

#[test]
fn another_way_to_the_goal_brings_no_file_back_to_it() {
    let (mut app, ids) = season(&[
        vec![dolby_vision_7(0)],
        vec![dolby_vision_7(0)],
        vec![hdr10(0)],
    ]);
    let goal = DvGoal::of(TO_81);
    set_goal(&mut app, Some(goal));
    // the second file is to keep its P7
    let _ = app.update(Message::Select(ids[1]));
    let change = session(&app, ids[1]).plan().changes[0].clone();
    let _ = app.update(Message::Jobs(crate::jobs::Message::Reset(change)));
    let _ = app.update(Message::BackToSelection);
    assert_eq!(target(&app, ids[1]), None);

    let measuring = DvGoal {
        by_measuring: Some(PeakSource::MEASUREMENT_DEFAULT),
        ..goal
    };
    send(
        &mut app,
        bulk::Message::Pane(workbench::Message::GoalWays(measuring)),
    );
    assert_eq!(target(&app, ids[1]), None);
    let asked = |file| session(&app, file).edits().asked.first();
    assert_eq!(asked(ids[2]).map(|asked| asked.goal), Some(measuring));
}

#[test]
fn a_file_that_would_be_left_without_video_does_not_run() {
    let small = |id| {
        let mut track = video(id);
        if let Track::Video(video) = &mut track {
            (video.width, video.height) = (640, 480);
        }
        track
    };
    let with_an_extra = || vec![video(0), small(1), audio(2)];
    let (mut app, ids) = season(&[with_an_extra(), with_an_extra(), vec![small(0), audio(1)]]);
    press(&mut app, ids[0], 1, EXCLUDE);
    assert_eq!(kept(&app, ids[2]), [1]);
    assert_eq!(will_change(&app), ids[..2]);
}

/// Gives the track `track` of each file an encoded copy, one file at a time
fn add_copies(app: &mut App, files: &[FileId], track: u64) {
    for file in files {
        let _ = app.update(Message::Select(*file));
        let add = crate::workbench::Message::AddDerived(TrackRef::input(track));
        let _ = app.update(Message::Workbench(add));
    }
    let _ = app.update(Message::BackToSelection);
}

/// Presses the × of the row with the first copy of `track` of `file`
fn remove_copies(app: &mut App, file: FileId, track: u64) {
    let row = row_of(app, file, TrackRef::input(track).nth_derived(1));
    send(app, bulk::Message::Edit(row, RowEdit::Remove));
}

#[test]
fn a_copy_that_is_the_last_audio_of_a_file_is_not_removed_unasked() {
    let (mut app, ids) = season(&[
        vec![video(0), sound(1, "truehd", "en"), sound(2, "dts", "en")],
        vec![video(0), sound(1, "truehd", "en")],
    ]);
    add_copies(&mut app, &ids, 1);
    press(&mut app, ids[0], 1, EXCLUDE);
    assert_eq!(kept(&app, ids[1]), [0, 1], "its copy");

    remove_copies(&mut app, ids[1], 1);
    assert_eq!(kept(&app, ids[0]), [0, 2]);
    assert_eq!(kept(&app, ids[1]), [0, 1]);
    assert_eq!(
        asks(&app, ids[1]),
        ["Removing AC-3 from TrueHD en leaves no audio"]
    );
}

#[test]
fn copies_are_removed_with_the_same_care_as_other_edits() {
    // only their order tells the tracks they are made from apart
    let two = || vec![video(0), sound(1, "truehd", "en"), sound(2, "truehd", "en")];
    let (mut app, ids) = season(&[two(), two()]);
    add_copies(&mut app, &ids, 1);
    add_copies(&mut app, &ids, 2);
    remove_copies(&mut app, ids[0], 1);
    assert!(app.bulk.waits());
    assert_eq!(kept(&app, ids[1]).len(), 5);

    // the last file does not tell which of its tracks is that of the others
    let one = || vec![video(0), sound(1, "truehd", "en")];
    let (mut app, ids) = season(&[one(), one(), two()]);
    add_copies(&mut app, &ids, 1);
    remove_copies(&mut app, ids[0], 1);
    assert_eq!(kept(&app, ids[0]), [0, 1]);
    assert_eq!(asks(&app, ids[2]).len(), 1);
}

#[test]
fn an_edit_of_every_track_reaches_the_copies_that_are_extracted() {
    let one = || {
        let mut track = sound(1, "truehd", "en");
        if let Track::Audio(audio) = &mut track {
            audio.common.codec_id = Some("A_TRUEHD".to_owned());
        }
        vec![video(0), track]
    };
    let (mut app, ids) = season(&[one(), one()]);
    add_copies(&mut app, &ids, 1);
    let of = |app: &App| {
        let spec = &session(app, ids[0]).edits().spec;
        (spec.tracks.len(), spec.extracts.len())
    };
    let all = |edit| bulk::Message::EditAll(TrackKind::Audio, edit);
    send(&mut app, all(RowEdit::Extract(true)));
    assert_eq!(of(&app), (3, 2));

    // as in one file, both leave the output and are written beside it
    send(&mut app, all(EXCLUDE));
    assert_eq!(of(&app), (1, 2));
    send(&mut app, all(RowEdit::Extract(false)));
    assert_eq!(of(&app).1, 0);
}

#[test]
fn a_row_that_is_put_back_leaves_the_defaults_of_the_other_rows() {
    let of = |id, codec, default| {
        let mut track = sound(id, codec, "en");
        if let Track::Audio(audio) = &mut track {
            audio.common.default = default;
        }
        track
    };
    let defaults = |app: &App, file| -> Vec<Option<bool>> {
        let tracks = session(app, file).edits().spec.tracks.iter();
        tracks.map(|track| track.default).collect()
    };
    let put_back = |app: &mut App, files: &[FileId], track| {
        let tracks = files.iter().map(|file| (*file, TrackRef::input(track)));
        send(app, bulk::Message::PutBack(tracks.collect()));
    };

    let all = || {
        vec![
            of(1, "ac3", true),
            of(2, "dts", true),
            of(3, "truehd", true),
        ]
    };
    let (mut app, ids) = season(&[all(), all()]);
    let clear = || RowEdit::Flag(TrackFlag::Default, false);
    press(&mut app, ids[0], 1, clear());
    press(&mut app, ids[0], 2, clear());
    put_back(&mut app, &ids, 1);
    assert_eq!(defaults(&app, ids[1]), [None, Some(false), None]);

    // a default that was moved to the track goes back where it was
    let one = || vec![of(1, "ac3", true), of(2, "dts", false)];
    let (mut app, ids) = season(&[one(), one()]);
    press(&mut app, ids[0], 2, RowEdit::Flag(TrackFlag::Default, true));
    assert_ne!(defaults(&app, ids[1]), [None; 2]);
    put_back(&mut app, &ids, 2);
    assert_eq!(defaults(&app, ids[1]), [None; 2]);
}

#[test]
fn an_edit_is_taken_back_only_while_its_files_are_selected() {
    let (mut app, ids) = season(&vec![vec![audio(1)]; 4]);
    let ready = |app: &App| {
        app.bulk
            .undo
            .is_ready(&app.files, &app.bulk.files(&app.files))
    };
    press(&mut app, ids[0], 1, RowEdit::Name("Main".to_owned()));
    assert!(ready(&app));
    let _ = app.update(Message::Select(ids[2]));
    add_to_selection(&mut app, ids[3]);
    assert!(!ready(&app));
    send(&mut app, bulk::Message::Undo);
    assert!(!session(&app, ids[0]).plan().changes.is_empty());

    // a file that left the rail holds up none of the others
    let _ = app.update(Message::SelectAll);
    let _ = app.update(Message::Remove(ids[2]));
    assert!(ready(&app));
    send(&mut app, bulk::Message::Undo);
    assert!(session(&app, ids[0]).plan().changes.is_empty());
}

#[test]
fn edits_that_a_failed_edit_in_place_lost_are_there_to_edit_again() {
    let (mut app, ids) = season(&vec![vec![audio(1)]; 2]);
    press(&mut app, ids[0], 1, RowEdit::Name("Main".to_owned()));
    let file = app.files.get_mut(ids[0]).unwrap();
    let read_again = numbered_matroska_info(vec![audio(1)]);
    let read_again = Probe::ready(read_again, Path::new("m/0.mkv"));
    let Probe::Ready(before) = std::mem::replace(&mut file.probe, read_again) else {
        unreachable!("a read file")
    };
    let mut job = failed_job();
    if let JobState::Failed { lost, .. } = &mut job {
        *lost = Some(before);
    }
    file.job = Some(job);
    assert!(file.can_retry());

    send(&mut app, bulk::Message::EditAgain(vec![ids[0]]));
    assert!(!session(&app, ids[0]).plan().changes.is_empty());
}

/// The names of the files that `file` writes tracks to
fn extracts(app: &App, file: FileId) -> Vec<String> {
    let extracts = session(app, file).edits().spec.extracts.iter();
    let names = extracts.map(|extract| extract.path().file_name().unwrap());

    names
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn the_tracks_of_a_row_are_extracted_to_each_files_own_path() {
    let written = |id: u32, language: &str| {
        let mut track = sound(id, "ac3", language);
        if let Track::Audio(audio) = &mut track {
            audio.common.codec_id = Some("A_AC3".to_owned());
        }

        track
    };
    let (mut app, ids) = season(&[
        vec![video(0), written(1, "eng"), written(2, "ger")],
        vec![video(0), written(1, "ger"), written(2, "eng")],
    ]);
    press(&mut app, ids[0], 1, RowEdit::Extract(true));
    let names = [extracts(&app, ids[0]), extracts(&app, ids[1])];
    assert_eq!(names.each_ref().map(Vec::len), [1, 1]);
    assert!(
        names[0][0].starts_with("0.") && names[0][0].ends_with(".ac3"),
        "{names:?}"
    );
    assert!(names[1][0].starts_with("1."), "{names:?}");
    let subject = |at: usize| session(&app, ids[at]).edits().spec.extracts[0].subject();
    assert_eq!(subject(0), ExtractRef::Track(TrackRef::input(1)));
    assert_eq!(subject(1), ExtractRef::Track(TrackRef::input(2)));

    // all of them, once, and then none
    let all = |on| bulk::Message::EditAll(TrackKind::Audio, RowEdit::Extract(on));
    send(&mut app, all(true));
    assert_eq!(
        [extracts(&app, ids[0]).len(), extracts(&app, ids[1]).len()],
        [2, 2]
    );
    send(&mut app, bulk::Message::Undo);
    assert_eq!(extracts(&app, ids[0]).len(), 1);
    send(&mut app, all(false));
    assert!(extracts(&app, ids[0]).is_empty());
    assert!(will_change(&app).is_empty());
}

/// The sync of these tracks, each of the file at a place
fn syncs<const N: usize>(
    app: &App,
    ids: &[FileId],
    of: [(usize, u64); N],
) -> [Option<TrackSync>; N] {
    of.map(|(at, track)| {
        let spec = &session(app, ids[at]).edits().spec;
        spec.transform(TrackRef::input(track))
            .and_then(Intents::sync)
    })
}

#[test]
fn a_row_is_synced_by_what_is_typed_in_its_pane() {
    let any = Scope::Track(TrackRef::input(0));
    let typed = |field, text: &str| {
        bulk::Message::Pane(workbench::Message::SyncDraft(any, field, text.to_owned()))
    };
    let switch = |on| bulk::Message::Pane(workbench::Message::SyncSwitch(any, on));
    let sync = |shift_ms, stretch: Option<&str>| {
        let stretch = stretch.map(|ratio| ratio.parse().unwrap());
        Some(TrackSync { shift_ms, stretch })
    };
    // the third file has two that nothing tells apart
    let (mut app, ids) = season(&[
        vec![video(0), subtitle(1)],
        vec![video(0), sound(1, "ac3", "eng"), subtitle(2)],
        vec![video(0), subtitle(1), subtitle(2)],
    ]);
    let of = [(0, 1), (1, 2), (2, 1), (2, 2)];
    send(
        &mut app,
        bulk::Message::Processing(bulk::Scope {
            kind: TrackKind::Audio,
            row: Some(vec![(ids[0], TrackRef::input(1))]),
        }),
    );

    send(&mut app, switch(true));
    for text in ["-", "-1", "-15", "-15x"] {
        send(&mut app, typed(SyncField::Shift, text));
    }
    send(&mut app, typed(SyncField::Stretch, "25/23.976"));
    let set = sync(-15, Some("25/23.976"));
    assert_eq!(syncs(&app, &ids, of), [set, set, None, None]);
    assert_eq!(will_change(&app), ids[..2]);

    // one question for all that was typed, and its answer syncs both
    assert_eq!(asks(&app, ids[2]).len(), 1);
    let question = &session(&app, ids[2]).edits().questions[0];
    let asked = (question.about.clone(), question.edit.clone());
    send(&mut app, bulk::Message::Answer(vec![ids[2]], asked, true));
    assert_eq!(syncs(&app, &ids, of), [set; 4]);

    // the shift of one file is its own until another is typed, and the
    // stretch stays
    let _ = app.update(Message::Select(ids[1]));
    let own = Scope::Track(TrackRef::input(2));
    let own = workbench::Message::SyncDraft(own, SyncField::Stretch, String::new());
    let _ = app.update(Message::Workbench(own));
    let _ = app.update(Message::BackToSelection);
    send(&mut app, typed(SyncField::Shift, "40"));
    assert_eq!(
        syncs(&app, &ids, [(0, 1), (1, 2)]),
        [sync(40, Some("25/23.976")), sync(40, None)]
    );
    send(&mut app, bulk::Message::Undo);
    assert_eq!(syncs(&app, &ids, [(0, 1)]), [set]);

    // what is typed in one field is one edit
    for text in ["-", "-7", "-75"] {
        send(&mut app, typed(SyncField::Shift, text));
    }
    send(&mut app, typed(SyncField::Stretch, ""));
    assert_eq!(syncs(&app, &ids, [(0, 1)]), [sync(-75, None)]);
    send(&mut app, bulk::Message::Undo);
    assert_eq!(syncs(&app, &ids, [(0, 1)]), [sync(-75, Some("25/23.976"))]);
    send(&mut app, bulk::Message::Undo);
    assert_eq!(syncs(&app, &ids, [(0, 1)]), [set]);

    send(&mut app, switch(false));
    assert_eq!(syncs(&app, &ids, [(0, 1), (1, 2)]), [None, None]);
}

#[test]
fn what_is_typed_for_two_rows_is_two_edits() {
    let file = || vec![video(0), sound(1, "ac3", "en"), sound(2, "truehd", "en")];
    let (mut app, ids) = season(&[file(), file()]);
    let any = Scope::Track(TrackRef::input(0));
    let shift = |app: &App, track| {
        let spec = &session(app, ids[0]).edits().spec;
        let sync = spec.transform(TrackRef::input(track));
        sync.and_then(Intents::sync).map(|sync| sync.shift_ms)
    };
    let row = |track| {
        bulk::Message::Processing(bulk::Scope {
            kind: TrackKind::Audio,
            row: Some(vec![(ids[0], TrackRef::input(track))]),
        })
    };
    for track in [1, 2] {
        send(&mut app, row(track));
        let on = workbench::Message::SyncSwitch(any, true);
        send(&mut app, bulk::Message::Pane(on));
    }
    for (track, typed) in [(1, "2"), (1, "250"), (2, "-4"), (2, "-40")] {
        if shift(&app, track) == Some(0) {
            send(&mut app, row(track));
        }
        let typed = workbench::Message::SyncDraft(any, SyncField::Shift, typed.to_owned());
        send(&mut app, bulk::Message::Pane(typed));
    }
    assert_eq!(
        [1, 2].map(|track| shift(&app, track)),
        [Some(250), Some(-40)]
    );

    for left in [[250, 0], [0, 0]] {
        send(&mut app, bulk::Message::Undo);
        assert_eq!([1, 2].map(|track| shift(&app, track)), left.map(Some));
    }
}

#[test]
fn undo_goes_on_with_the_edits_of_the_files_that_are_still_there() {
    let file = || vec![video(0), audio(1)];
    let odd = vec![video(0), audio(1), subtitle(2)];
    let (mut app, ids) = season(&[file(), file(), odd]);
    press(&mut app, ids[0], 1, RowEdit::Name("Main".to_owned()));
    press(&mut app, ids[2], 2, RowEdit::Name("Full".to_owned()));
    let _ = app.update(Message::Remove(ids[2]));
    assert_eq!(will_change(&app), ids[..2]);
    send(&mut app, bulk::Message::Undo);
    assert!(will_change(&app).is_empty());
}

#[test]
fn an_apply_that_queues_nothing_leaves_the_edits_to_take_back() {
    let file = || vec![sound(0, "ac3", "en"), sound(1, "ac3", "de")];
    let (mut app, ids) = season(&[file(), file()]);
    press(&mut app, ids[0], 1, EXCLUDE);
    for id in &ids {
        app.files
            .get_mut(*id)
            .unwrap()
            .crop_detections
            .insert(TrackRef::input(0), crate::files::CropDetection::Running);
    }
    send(&mut app, bulk::Message::Apply);
    assert!(app.queue.is_empty());
    send(&mut app, bulk::Message::Undo);
    assert_eq!(kept(&app, ids[0]), [0, 1]);
}

#[test]
fn nothing_waits_for_an_answer_about_files_that_left() {
    let two = || vec![video(0), subtitle(1), subtitle(2)];
    let none = || vec![video(0), audio(1)];
    let leave: [fn(&mut App, FileId); 2] = [
        |app, file| {
            let _ = app.update(Message::Remove(file));
        },
        // its job is queued from the view of it alone
        |app, file| {
            let _ = app.update(Message::Select(file));
            let _ = app.update(Message::Jobs(jobs::Message::Remux));
            let _ = app.update(Message::BackToSelection);
        },
    ];
    for leave in leave {
        let (mut app, ids) = season(&[two(), two(), none(), none()]);
        press(&mut app, ids[0], 2, RowEdit::Name("SDH".to_owned()));
        assert!(app.bulk.waits());
        for file in &ids[..2] {
            leave(&mut app, *file);
        }
        assert!(!app.bulk.waits());

        // the edit of another row, and Apply, go through again
        press(&mut app, ids[2], 1, RowEdit::Name("Main".to_owned()));
        send(&mut app, bulk::Message::Apply);
        assert!(app.queue.iter().rev().take(2).rev().eq(&ids[2..]));
    }
}

#[test]
fn undo_goes_on_when_a_question_only_gets_another_reason() {
    // the second file has a question about each of two rows, and the first
    // is why it is asked about one of them
    let with_questions = || {
        let german = || sound(1, "ac3", "de");
        let french = || sound(2, "dts", "fr");
        let files = [
            vec![video(0), german(), sound(3, "truehd", "de")],
            vec![video(0), german(), french()],
            vec![video(0), german(), french(), sound(3, "truehd", "fr")],
        ];
        let (mut app, ids) = season(&files);
        press(&mut app, ids[1], 1, EXCLUDE);
        press(&mut app, ids[1], 2, EXCLUDE);
        assert_eq!(session(&app, ids[1]).edits().questions.len(), 2);
        (app, ids)
    };
    let undo_both = |app: &mut App, file| {
        send(app, bulk::Message::Undo);
        assert_eq!(session(app, file).edits().questions.len(), 1);
        send(app, bulk::Message::Undo);
        assert!(session(app, file).edits().questions.is_empty());
    };

    let (mut app, ids) = with_questions();
    let _ = app.update(Message::Remove(ids[0]));
    undo_both(&mut app, ids[1]);

    // out of the selection, and in again
    let (mut app, ids) = with_questions();
    for _ in 0..2 {
        add_to_selection(&mut app, ids[0]);
    }
    undo_both(&mut app, ids[1]);
}
