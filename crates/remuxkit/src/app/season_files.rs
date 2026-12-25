//! Tests of the edits of whole files of a season: their outputs, titles,
//! chapters and attachments

use std::path::{Path, PathBuf};

use iced::widget::Id;
use remuxkit_core::probe::{
    MediaInfo, SourceChapter, SourceChapters, Track, TrackCommon, TrackKind,
};
use remuxkit_core::spec::{
    Destination, Edit, Extraction, ListedChapters, RemuxSpec, TrackRef, attachment_name,
};
use remuxkit_core::testing::{
    attachment, audio, dolby_vision_7, green_mile_in_av1, mp4_pass_facts, numbered_chapters,
    numbered_matroska_info, png_header, video,
};
use remuxkit_core::tools::Tools;

use super::seasons::{
    add_to_selection, press, row_of, season, send, session, set_goal, sound, will_change,
};
use super::test_window::Window;
use super::{App, Message};
use crate::bulk::{self, FileEdit, Group, RowEdit, Stands};
use crate::files::{Container, Edits, FileId, JobState, Probe, failed_job};
use crate::{jobs, workbench};

/// `count` files with a video and an audio track each, all selected
fn files(count: usize) -> (App, Vec<FileId>) {
    season(&vec![vec![video(0), audio(1)]; count])
}

/// Makes `edit` in every selected file
fn edit(app: &mut App, edit: FileEdit) {
    send(app, bulk::Message::EditFiles(edit));
}

fn undo(app: &mut App) {
    send(app, bulk::Message::Undo);
}

/// Has a job of `file` wait in the queue
fn hold(app: &mut App, file: FileId) {
    app.files.get_mut(file).unwrap().job = Some(JobState::Queued(Tools::default()));
}

/// What `of` finds in the spec of each of `ids`
fn each<T>(app: &App, ids: &[FileId], of: impl Fn(&RemuxSpec) -> T) -> Vec<T> {
    let specs = ids.iter().map(|id| &session(app, *id).edits().spec);

    specs.map(of).collect()
}

/// Edits `file` as the view of it alone does
fn alone(app: &mut App, file: FileId, edit: impl FnOnce(&mut Edits)) {
    let session = app.files.get_mut(file).unwrap().editable().unwrap();
    session.edit(|_, edits| edit(edits));
}

/// Where the outputs of `ids` go
fn outputs(app: &App, ids: &[FileId]) -> Vec<PathBuf> {
    each(app, ids, |spec| spec.target().to_owned())
}

/// The group of `file` in the review, and the reasons it is there
fn placed(app: &App, file: FileId) -> (Group, Vec<String>) {
    let placed = bulk::place_all(&app.selected_files(), &app.files);
    let of_file = placed.into_iter().find(|placed| placed.file.id == file);
    let of_file = of_file.expect("a selected file");

    (of_file.group, of_file.reasons)
}

/// Gives the video of every selected file a name, so that each changes
fn name_videos(app: &mut App, first: FileId) {
    press(app, first, 0, RowEdit::Name("Film".to_owned()));
}

#[test]
fn overwrite_is_set_in_every_file_that_no_job_holds() {
    let overwrite = |app: &App, ids: &[FileId]| each(app, ids, |spec| spec.overwrite);
    let (mut app, ids) = files(3);
    hold(&mut app, ids[2]);
    edit(&mut app, FileEdit::Overwrite(true));
    assert_eq!(overwrite(&app, &ids), [true, true, false]);

    // the second press changes nothing, so one Undo takes it all back
    edit(&mut app, FileEdit::Overwrite(true));
    undo(&mut app);
    assert_eq!(overwrite(&app, &ids), [false, false, false]);
}

#[test]
fn undo_gives_each_file_its_own_overwrite_back() {
    let overwrite = |app: &App, ids: &[FileId]| each(app, ids, |spec| spec.overwrite);
    let (mut app, ids) = files(3);
    alone(&mut app, ids[1], |edits| edits.spec.overwrite = true);

    edit(&mut app, FileEdit::Overwrite(true));
    assert_eq!(overwrite(&app, &ids), [true, true, true]);
    undo(&mut app);
    assert_eq!(overwrite(&app, &ids), [false, true, false]);
}

#[test]
fn overwrite_lets_no_two_files_write_the_same_one() {
    let (mut app, ids) = files(3);
    name_videos(&mut app, ids[0]);
    for id in &ids[..2] {
        alone(&mut app, *id, |edits| {
            edits.spec.destination = Destination::new_file("m/same.mkv");
        });
    }
    edit(&mut app, FileEdit::Overwrite(true));

    assert_eq!(will_change(&app), ids[2..]);
    let (group, reasons) = placed(&app, ids[0]);
    assert_eq!(group, Group::CannotRun);
    assert!(reasons[0].starts_with("1.mkv writes the same file"));
}

#[test]
fn a_retry_writes_over_no_output_of_a_job_that_waits() {
    let (mut app, ids) = files(3);
    name_videos(&mut app, ids[0]);
    for id in &ids[..2] {
        alone(&mut app, *id, |edits| {
            edits.spec.destination = Destination::new_file("m/same.mkv");
        });
    }
    edit(&mut app, FileEdit::Overwrite(true));
    app.files.get_mut(ids[0]).unwrap().job = Some(failed_job());
    app.files.get_mut(ids[2]).unwrap().job = Some(failed_job());
    send(&mut app, bulk::Message::Apply);
    assert_eq!(app.queue, &ids[1..2]);

    // the review says why, and the other failed job runs again
    send(&mut app, bulk::Message::Retry(vec![ids[0], ids[2]]));
    assert_eq!(app.queue, &ids[1..]);
    let (group, reasons) = placed(&app, ids[0]);
    assert_eq!(group, Group::CannotRun);
    assert!(reasons[0].starts_with("1.mkv writes the same file"));

    // nor does it from the view of the file alone, where the pane says so
    app.files.get_mut(ids[0]).unwrap().job = Some(failed_job());
    let _ = app.update(Message::Select(ids[0]));
    let clash = app.clash_in_queue(ids[0]);
    assert!(clash.is_some_and(|why| why.starts_with("1.mkv writes the same file")));
    let _ = app.update(Message::Jobs(jobs::Message::Remux));
    assert_eq!(app.queue, &ids[1..]);
    assert_eq!(app.clash_in_queue(ids[1]), None, "its job waits already");
}

#[test]
fn one_of_the_failed_jobs_that_write_the_same_file_runs_again() {
    let (mut app, ids) = files(4);
    for (id, output) in ids.iter().zip(["same", "same", "same", "other"]) {
        alone(&mut app, *id, |edits| {
            edits.spec.destination = Destination::new_file(format!("m/{output}.mkv"));
        });
        app.files.get_mut(*id).unwrap().job = Some(failed_job());
    }
    send(&mut app, bulk::Message::Retry(ids.clone()));
    assert_eq!(app.queue, [ids[0], ids[3]]);
}

fn to_folder(folder: &str) -> FileEdit {
    FileEdit::Folder(folder.into())
}

#[test]
fn every_output_goes_to_the_folder_under_its_own_name_and_back() {
    let (mut app, ids) = files(4);
    alone(&mut app, ids[1], |edits| {
        edits.spec.destination = Destination::new_file("other/Second.mkv");
    });
    // named as its input, which it can only be elsewhere
    alone(&mut app, ids[2], |edits| {
        edits.spec.destination = Destination::new_file("other/2.mkv");
    });
    hold(&mut app, ids[3]);
    let before = outputs(&app, &ids);

    edit(&mut app, to_folder("out"));
    let moved = [
        "out/0.remux.mkv",
        "out/Second.mkv",
        "out/2.mkv",
        "m/3.remux.mkv",
    ]
    .map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), moved);
    edit(&mut app, to_folder("out"));
    undo(&mut app);
    assert_eq!(outputs(&app, &ids), before);

    edit(&mut app, FileEdit::BesideInput);
    let beside = [
        "m/0.remux.mkv",
        "m/Second.mkv",
        "m/2.remux.mkv",
        "m/3.remux.mkv",
    ]
    .map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), beside);
}

#[test]
fn a_picked_folder_is_for_the_files_that_were_selected_when_the_dialog_opened() {
    let (mut app, ids) = files(4);
    let asked_for = ids[..2].to_vec();
    let _ = app.update(Message::Select(ids[2]));
    add_to_selection(&mut app, ids[3]);
    hold(&mut app, ids[1]);
    app.dialog_open = true;

    let picked = bulk::Message::Picked(asked_for.clone(), Some(to_folder("out")));
    send(&mut app, picked);
    assert!(!app.dialog_open);
    let moved = [
        "out/0.remux.mkv",
        "m/1.remux.mkv",
        "m/2.remux.mkv",
        "m/3.remux.mkv",
    ]
    .map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), moved);

    // a dialog that was closed without a pick
    app.dialog_open = true;
    send(&mut app, bulk::Message::Picked(asked_for, None));
    assert!(!app.dialog_open);
    assert_eq!(outputs(&app, &ids), moved);
}

#[test]
fn files_of_one_name_from_two_folders_cannot_go_to_one_folder() {
    let (mut app, ids) = files(2);
    let path = PathBuf::from("n/0.mkv");
    let (same_name, _) = app.files.open(path.clone());
    let probe = Probe::ready(numbered_matroska_info(vec![video(0), audio(1)]), &path);
    app.files.get_mut(same_name).unwrap().probe = probe;
    let _ = app.update(Message::SelectAll);
    name_videos(&mut app, ids[0]);
    assert_eq!(will_change(&app).len(), 3);

    edit(&mut app, to_folder("out"));
    assert_eq!(will_change(&app), [ids[1]]);
    assert_eq!(placed(&app, same_name).0, Group::CannotRun);
    edit(&mut app, FileEdit::BesideInput);
    assert_eq!(will_change(&app).len(), 3);
}

#[test]
fn no_output_goes_over_a_file_that_is_open() {
    let (mut app, ids) = files(2);
    name_videos(&mut app, ids[0]);
    // on a disk that knows no case it is the output of the first file
    let path = match cfg!(any(windows, target_os = "macos")) {
        true => PathBuf::from("m/0.REMUX.mkv"),
        false => PathBuf::from("m/0.remux.mkv"),
    };
    let (open, _) = app.files.open(path.clone());
    let probe = Probe::ready(numbered_matroska_info(vec![video(0), audio(1)]), &path);
    app.files.get_mut(open).unwrap().probe = probe;
    assert_eq!(will_change(&app), ids);

    // the file is no part of the batch, and has nothing to do
    edit(&mut app, FileEdit::Overwrite(true));
    assert_eq!(will_change(&app), ids[1..]);
    let (group, reasons) = placed(&app, ids[0]);
    assert_eq!(group, Group::CannotRun);
    assert!(reasons[0].contains("0.remux.mkv, which is open here"));
    send(&mut app, bulk::Message::Apply);
    assert_eq!(app.queue, ids[1..].to_vec());

    // nor does the file alone go over it
    let _ = app.update(Message::Select(ids[0]));
    let _ = app.update(Message::Jobs(jobs::Message::Remux));
    assert_eq!(app.queue, ids[1..].to_vec());

    let _ = app.update(Message::Remove(open));
    let _ = app.update(Message::Jobs(jobs::Message::Remux));
    assert_eq!(app.queue, [ids[1], ids[0]]);
}

const TO_WEBM: FileEdit = FileEdit::Container(Container::Webm);
const TO_MKV: FileEdit = FileEdit::Container(Container::Mkv);

fn common_mut(track: &mut Track) -> &mut TrackCommon {
    match track {
        Track::Video(video) => &mut video.common,
        Track::Audio(audio) => &mut audio.common,
        _ => unreachable!("a picture or a sound"),
    }
}

pub(super) fn coded(mut track: Track, codec_id: &str) -> Track {
    common_mut(&mut track).codec_id = Some(codec_id.to_owned());

    track
}

/// The tracks of a file that a WebM can hold
fn vp9_and_opus() -> Vec<Track> {
    vec![coded(video(0), "V_VP9"), coded(audio(1), "A_OPUS")]
}

/// Has `file` be the one at `path`, read as `probe`
fn reread(app: &mut App, file: FileId, path: &str, probe: MediaInfo) {
    app.files.get_mut(file).unwrap().probe = Probe::ready(probe, Path::new(path));
}

fn mp4(tracks: Vec<Track>) -> MediaInfo {
    let mut probe = numbered_matroska_info(tracks);
    probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    for track in &mut probe.tracks {
        common_mut(track).mp4 = Some(mp4_pass_facts());
    }

    probe
}

/// Three files that a WebM can hold: an MKV, an MP4 and a WebM
fn of_three_containers() -> (App, Vec<FileId>) {
    let (mut app, ids) = season(&vec![vp9_and_opus(); 3]);
    reread(&mut app, ids[1], "m/1.mp4", mp4(vp9_and_opus()));
    let webm = numbered_matroska_info(vp9_and_opus());
    reread(&mut app, ids[2], "m/2.webm", webm);

    (app, ids)
}

#[test]
fn every_file_in_another_container_is_remuxed_to_the_chosen_one() {
    let (mut app, ids) = of_three_containers();
    assert_eq!(will_change(&app), []);

    edit(&mut app, TO_WEBM);
    let webm = ["m/0.remux.webm", "m/1.remux.webm", "m/2.remux.webm"].map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), webm);
    assert_eq!(will_change(&app), ids[..2], "the third is a WebM already");
    edit(&mut app, TO_WEBM);
    undo(&mut app);
    assert_eq!(will_change(&app), []);
    let mkv = ["m/0.remux.mkv", "m/1.remux.mkv", "m/2.remux.mkv"].map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), mkv);

    edit(&mut app, TO_WEBM);
    edit(&mut app, TO_MKV);
    assert_eq!(outputs(&app, &ids), mkv);
    assert_eq!(will_change(&app), ids[1..], "the first is an MKV already");
}

#[test]
fn the_container_changes_in_no_file_that_a_job_holds() {
    let (mut app, ids) = season(&vec![vp9_and_opus(); 3]);
    hold(&mut app, ids[1]);
    alone(&mut app, ids[2], |edits| {
        edits.set_output_path("other/2.webm".into());
    });

    edit(&mut app, TO_WEBM);
    let expected = ["m/0.remux.webm", "m/1.remux.mkv", "other/2.webm"].map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), expected);
    undo(&mut app);
    let before = ["m/0.remux.mkv", "m/1.remux.mkv", "other/2.webm"].map(PathBuf::from);
    assert_eq!(outputs(&app, &ids), before);
}

#[test]
fn a_file_with_a_track_that_no_webm_holds_cannot_run_and_says_so() {
    let ac3 = || vec![coded(video(0), "V_VP9"), coded(audio(1), "A_AC3")];
    let (mut app, ids) = season(&[vp9_and_opus(), ac3()]);
    edit(&mut app, TO_WEBM);

    assert_eq!(will_change(&app), ids[..1]);
    let (group, reasons) = placed(&app, ids[1]);
    assert_eq!(group, Group::CannotRun);
    // the codec of a test track is called this
    assert_eq!(reasons, ["WebM cannot hold test"]);
}

#[test]
fn a_file_that_also_extracts_is_still_remuxed_to_the_chosen_container() {
    let (mut app, ids) = of_three_containers();
    edit(&mut app, TO_WEBM);
    for id in &ids {
        alone(&mut app, *id, |edits| {
            let to = edits.spec.input.with_extension("ivf");
            let track = TrackRef::input(0);
            edits.spec.extracts.push(Extraction::track(track, to));
        });
    }

    let destination = |app: &App, at: usize| session(app, ids[at]).edits().spec.destination.clone();
    assert_eq!(
        destination(&app, 0),
        Destination::new_file("m/0.remux.webm")
    );
    assert_eq!(
        destination(&app, 1),
        Destination::new_file("m/1.remux.webm")
    );
    assert_eq!(destination(&app, 2), Destination::Untouched);

    // left out of the remux, a file still extracts
    send(&mut app, bulk::Message::RemuxUnchanged(vec![ids[0]], false));
    assert_eq!(destination(&app, 0), Destination::Untouched);
}

const IN_PLACE: FileEdit = FileEdit::InPlace(true);

/// Whether each of `ids` is edited in place
fn in_place(app: &App, ids: &[FileId]) -> Vec<bool> {
    each(app, ids, RemuxSpec::in_place)
}

/// Excludes the audio of `file` in the view of it alone, or keeps it again.
/// Without it the file has to be written anew
fn toggle_audio(app: &mut App, file: FileId) {
    let _ = app.update(Message::Select(file));
    let toggle = workbench::Message::Toggle(TrackRef::input(1));
    let _ = app.update(Message::Workbench(toggle));
}

/// Shows the selected files again after one was open alone
fn back(app: &mut App) {
    let _ = app.update(Message::BackToSelection);
}

/// The files that keep the others from being edited in place
fn held_by(app: &App) -> Vec<FileId> {
    match app.bulk.in_place() {
        Stands::Held { by, .. } => by.clone(),
        _ => Vec::new(),
    }
}

/// Whether the button is there that has the selected files edited in place
fn is_offered(window: &mut Window) -> bool {
    let button = Id::new("review.in_place");

    window.stops().stops.iter().any(|stop| stop.id == button)
}

#[test]
fn in_place_is_offered_once_every_file_that_changes_can_be() {
    let (app, ids) = files(3);
    let mut window = Window::new(app);
    assert!(!is_offered(&mut window), "nothing changes");
    name_videos(&mut window.app, ids[0]);
    assert!(is_offered(&mut window));

    let toggle_audio = |window: &mut Window| {
        toggle_audio(&mut window.app, ids[1]);
        back(&mut window.app);
    };
    toggle_audio(&mut window);
    assert!(!is_offered(&mut window), "one needs a new file");
    toggle_audio(&mut window);
    assert!(is_offered(&mut window));

    // once pressed it stays, to be taken back
    edit(&mut window.app, IN_PLACE);
    toggle_audio(&mut window);
    assert_eq!(held_by(&window.app), ids[1..2]);
    assert!(is_offered(&mut window));
    edit(&mut window.app, FileEdit::InPlace(false));
    assert!(!is_offered(&mut window));
}

#[test]
fn a_file_that_does_not_change_keeps_no_other_from_being_edited_in_place() {
    let (mut app, ids) = files(2);
    let tracks = vec![video(0), audio(1)];
    reread(&mut app, ids[1], "m/1.mp4", mp4(tracks));
    let mut window = Window::new(app);
    let _ = window.app.update(Message::Select(ids[0]));
    alone(&mut window.app, ids[0], |edits| {
        edits.spec.title = Edit::Set("Film".to_owned());
    });
    back(&mut window.app);
    assert_eq!(will_change(&window.app), ids[..1]);
    assert!(is_offered(&mut window));

    name_videos(&mut window.app, ids[0]);
    assert_eq!(will_change(&window.app), ids);
    assert!(!is_offered(&mut window), "an MP4 is always written anew");
}

#[test]
fn every_file_that_changes_is_edited_in_place() {
    let (mut app, ids) = files(4);
    hold(&mut app, ids[3]);
    edit(&mut app, IN_PLACE);
    assert_eq!(*app.bulk.in_place(), Stands::On);
    assert_eq!(in_place(&app, &ids), [false; 4], "nothing changes yet");

    name_videos(&mut app, ids[0]);
    assert_eq!(in_place(&app, &ids), [true, true, true, false]);
    assert_eq!(will_change(&app), ids[..3]);
    edit(&mut app, IN_PLACE);
    undo(&mut app);
    assert_eq!(in_place(&app, &ids), [false; 4]);
    assert_eq!(*app.bulk.in_place(), Stands::On);
    undo(&mut app);
    assert_eq!(*app.bulk.in_place(), Stands::Off);

    // the switch can come last too, and ends what it began
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [true, true, true, false]);
    edit(&mut app, FileEdit::InPlace(false));
    assert_eq!(in_place(&app, &ids), [false; 4]);
    undo(&mut app);
    assert_eq!(in_place(&app, &ids), [true, true, true, false]);
}

#[test]
fn one_file_that_needs_a_new_one_keeps_the_others_from_it_until_it_does_not() {
    let (mut app, ids) = files(3);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);

    toggle_audio(&mut app, ids[1]);
    assert_eq!(
        in_place(&app, &ids),
        [false; 3],
        "with the file open alone too"
    );
    back(&mut app);
    let Stands::Held { by, why } = app.bulk.in_place() else {
        panic!("{:?}", app.bulk.in_place());
    };
    assert_eq!(*by, ids[1..2]);
    assert!(why.contains("drop"), "{why}");
    assert_eq!(will_change(&app), ids);

    toggle_audio(&mut app, ids[1]);
    assert_eq!(in_place(&app, &ids), [true; 3]);
}

#[test]
fn files_that_stay_back_are_not_edited_in_place_once_the_others_are_queued() {
    let (mut app, ids) = files(3);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);
    toggle_audio(&mut app, ids[0]);
    back(&mut app);
    // what keeps the last file back is gone after the others are queued
    alone(&mut app, ids[2], |edits| edits.ignored.clear());
    app.files.get_mut(ids[2]).unwrap().job = Some(failed_job());
    assert_eq!(held_by(&app), ids[..1]);

    send(&mut app, bulk::Message::Apply);
    assert_eq!(app.queue, ids[..2].to_vec());
    send(&mut app, bulk::Message::EditAgain(vec![ids[2]]));
    assert_eq!(*app.bulk.in_place(), Stands::Off);
    assert_eq!(in_place(&app, &ids), [false; 3]);
    // it takes a new press
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [false, false, true]);
}

#[test]
fn a_waiting_job_does_not_write_over_a_file_that_is_opened_since() {
    let (mut app, ids) = files(2);
    app.paused = true;
    name_videos(&mut app, ids[0]);
    edit(&mut app, FileEdit::Overwrite(true));
    send(&mut app, bulk::Message::Apply);
    assert_eq!(app.queue, ids);

    let output = session(&app, ids[0]).edits().spec.target().to_owned();
    app.files.open(output);
    app.paused = false;
    let _ = app.pump();
    let (group, reasons) = placed(&app, ids[0]);
    assert_eq!(group, Group::CannotRun);
    assert!(reasons[0].contains("which is open here"), "{reasons:?}");
    let next = &app.files.get(ids[1]).unwrap().job;
    assert!(matches!(next, Some(JobState::Running { .. })));
}

#[test]
fn undo_puts_the_files_back_in_place_that_the_edit_of_another_took_out() {
    let mut tracks = vec![vec![video(0), audio(1)]; 3];
    tracks[2].push(sound(2, "dts", "de"));
    let (mut app, ids) = season(&tracks);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);

    press(&mut app, ids[2], 2, RowEdit::Keep(false));
    assert_eq!(in_place(&app, &ids), [false; 3]);
    assert_eq!(held_by(&app), ids[2..]);
    undo(&mut app);
    assert_eq!(in_place(&app, &ids), [true; 3]);
}

#[test]
fn a_file_counts_only_while_it_is_selected_and_no_job_holds_it() {
    let held = || {
        let (mut app, ids) = files(4);
        name_videos(&mut app, ids[0]);
        edit(&mut app, IN_PLACE);
        toggle_audio(&mut app, ids[0]);
        back(&mut app);
        assert_eq!(held_by(&app), ids[..1]);

        (app, ids)
    };

    let (mut app, ids) = held();
    let _ = app.update(Message::Remove(ids[0]));
    assert_eq!(in_place(&app, &ids[1..]), [true; 3]);

    // the file left out of the selection stays as it was
    let (mut app, ids) = held();
    add_to_selection(&mut app, ids[0]);
    assert_eq!(in_place(&app, &ids), [false, true, true, true]);
    add_to_selection(&mut app, ids[0]);
    assert_eq!(in_place(&app, &ids), [false; 4]);

    let (mut app, ids) = held();
    let _ = app.update(Message::Select(ids[0]));
    let _ = app.update(Message::Jobs(jobs::Message::Remux));
    assert!(session(&app, ids[0]).edits().spec.target() != Path::new("m/0.mkv"));
    // the others take a new press, as after Apply
    assert_eq!(in_place(&app, &ids), [false; 4]);
    back(&mut app);
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [false, true, true, true]);
    // and a queued one stays as its job was made
    toggle_audio(&mut app, ids[1]);
    assert_eq!(in_place(&app, &ids[1..]), [false; 3]);
    toggle_audio(&mut app, ids[1]);
    back(&mut app);
    send(&mut app, bulk::Message::Apply);
    edit(&mut app, FileEdit::InPlace(false));
    assert_eq!(in_place(&app, &ids), [false, true, true, true]);
}

#[test]
fn a_file_that_was_not_asked_joins_the_others_only_with_a_press() {
    let (mut app, ids) = files(3);
    let _ = app.update(Message::Select(ids[0]));
    add_to_selection(&mut app, ids[1]);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [true, true, false]);

    add_to_selection(&mut app, ids[2]);
    assert_eq!(*app.bulk.in_place(), Stands::Off);
    assert_eq!(in_place(&app, &ids), [false; 3]);
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [true, true, false]);
    assert_eq!(*app.bulk.in_place(), Stands::On);
}

#[test]
fn what_is_chosen_for_a_file_alone_stands_until_the_switch_is_pressed() {
    let (mut app, ids) = files(3);
    name_videos(&mut app, ids[0]);
    let alone = |app: &mut App, message| {
        let _ = app.update(Message::Select(ids[0]));
        let _ = app.update(Message::Jobs(message));
        back(app);
    };
    alone(&mut app, jobs::Message::InPlace(true));
    assert_eq!(in_place(&app, &ids), [true, false, false]);
    assert_eq!(*app.bulk.in_place(), Stands::Off);
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [true; 3]);

    // one that goes to a new file takes the others with it
    alone(&mut app, jobs::Message::InPlace(false));
    assert_eq!(*app.bulk.in_place(), Stands::Off);
    assert_eq!(in_place(&app, &ids), [false; 3]);
    edit(&mut app, IN_PLACE);
    alone(&mut app, jobs::Message::InPlace(true));
    assert_eq!(in_place(&app, &ids), [true; 3]);
    edit(&mut app, FileEdit::InPlace(false));
    assert_eq!(in_place(&app, &ids), [false; 3]);
}

#[test]
fn reset_all_ends_in_place() {
    let (mut app, ids) = files(2);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);
    send(&mut app, bulk::Message::ResetAll);
    name_videos(&mut app, ids[0]);
    assert_eq!(in_place(&app, &ids), [false; 2]);
    assert_eq!(*app.bulk.in_place(), Stands::Off);
}

#[test]
fn reset_all_takes_the_webm_back_that_the_button_made() {
    let named = |app: &mut App, file, path: &str| {
        alone(app, file, |edits| {
            edits.spec.destination = Destination::new_file(path);
        });
    };
    let outputs = |app: &App, ids: &[FileId]| -> Vec<PathBuf> {
        let output = |id: &FileId| session(app, *id).edits().output_path();
        ids.iter().map(output).collect()
    };

    let (mut app, ids) = files(3);
    edit(&mut app, to_folder("out"));
    named(&mut app, ids[1], "m/pilot.mkv");
    edit(&mut app, TO_WEBM);
    // edited in place, a file still has the path for later
    alone(&mut app, ids[2], |edits| edits.set_in_place(true));
    send(&mut app, bulk::Message::ResetAll);
    let before = ["out/0.remux.mkv", "m/pilot.mkv", "out/2.remux.mkv"];
    assert_eq!(outputs(&app, &ids), before.map(PathBuf::from));

    // one that was named so in its own view stays
    named(&mut app, ids[1], "m/pilot.webm");
    send(&mut app, bulk::Message::ResetAll);
    assert_eq!(outputs(&app, &ids[1..2]), [PathBuf::from("m/pilot.webm")]);
}

#[test]
fn a_name_that_apply_ends_goes_in_place_too() {
    let (mut app, ids) = files(2);
    edit(&mut app, IN_PLACE);
    let row = row_of(&app, ids[0], TrackRef::input(0));
    send(&mut app, bulk::Message::NameTyped(row, "Film".to_owned()));
    send(&mut app, bulk::Message::Apply);

    assert_eq!(app.queue, ids);
    assert_eq!(in_place(&app, &ids), [true; 2]);
}

#[test]
fn a_file_that_becomes_another_container_needs_a_new_file() {
    let (mut app, ids) = of_three_containers();
    edit(&mut app, IN_PLACE);
    name_videos(&mut app, ids[0]);
    // the MP4. The WebM can be edited in place, whatever its output is named
    assert_eq!(held_by(&app), ids[1..2]);

    let _ = app.update(Message::Remove(ids[1]));
    assert_eq!(in_place(&app, &[ids[0], ids[2]]), [true; 2]);
    edit(&mut app, TO_WEBM);
    assert_eq!(held_by(&app), ids[..1]);
    assert_eq!(in_place(&app, &[ids[0], ids[2]]), [false; 2]);
}

#[test]
fn a_conversion_is_never_left_out_to_edit_in_place() {
    use remuxkit_core::bulk::DvGoal;
    use remuxkit_core::spec::DvTarget;

    let (mut app, ids) = season(&vec![vec![dolby_vision_7(0), audio(1)]; 2]);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);
    for id in &ids {
        alone(&mut app, *id, |edits| {
            let to = edits.spec.input.with_extension("hevc");
            let track = TrackRef::input(0);
            edits.spec.extracts.push(Extraction::track(track, to));
        });
    }
    assert_eq!(in_place(&app, &ids), [true; 2]);
    let goal = DvGoal::of(DvTarget::Profile81);
    set_goal(&mut app, Some(goal));
    assert_eq!(in_place(&app, &ids), [false; 2]);
    assert_eq!(held_by(&app), ids);
}

/// The AV1 has RPUs, and a WebM takes no edit of them. An edit in place
/// leaves the track as it is
#[test]
fn an_edit_that_a_webm_left_out_stays_out_in_place() {
    let av1 = || vec![green_mile_in_av1().tracks[0].clone(), audio(1)];
    let (mut app, ids) = season(&[av1(), av1()]);
    for (at, id) in ids.iter().enumerate() {
        let probe = numbered_matroska_info(av1());
        reread(&mut app, *id, &format!("m/{at}.webm"), probe);
    }
    send(
        &mut app,
        bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
    );
    let area = workbench::VideoEdit::Area(workbench::ActiveAreaPick::Crop);
    let area = workbench::Message::VideoEdit(TrackRef::input(0), area);
    send(&mut app, bulk::Message::Pane(area));
    let edited = |app: &App| each(app, &ids, |spec| spec.transforms.len());
    assert_eq!(edited(&app), [1; 2]);

    edit(&mut app, TO_WEBM);
    name_videos(&mut app, ids[0]);
    edit(&mut app, IN_PLACE);
    assert_eq!(in_place(&app, &ids), [true; 2]);
    assert_eq!(edited(&app), [0; 2]);
    assert_eq!(will_change(&app), ids);

    // an MKV holds the edit again, and is a new file
    edit(&mut app, TO_MKV);
    assert_eq!(in_place(&app, &ids), [false; 2]);
    assert_eq!(edited(&app), [1; 2]);
    assert_eq!(will_change(&app), ids);
}

/// The titles of the outputs of `ids`
pub(super) fn titles(app: &App, ids: &[FileId]) -> Vec<String> {
    let title = |id: &FileId| {
        let session = session(app, *id);
        let input = &session.context().sources[0];
        workbench::shown_title(input, &session.edits().spec).to_owned()
    };

    ids.iter().map(title).collect()
}

/// Three files. The first came without a title, and the others have these
fn titled(second: &str, third: &str) -> (App, Vec<FileId>) {
    let (mut app, ids) = files(3);
    for (at, title) in [(1, second), (2, third)] {
        let mut probe = numbered_matroska_info(vec![video(0), audio(1)]);
        probe.container.title = Some(title.to_owned());
        reread(&mut app, ids[at], &format!("m/{at}.mkv"), probe);
    }

    (app, ids)
}

/// The names of the video tracks of the outputs of `ids`
fn video_names(app: &App, ids: &[FileId]) -> Vec<String> {
    let name = |id: &FileId| {
        let video = workbench::shown_track(TrackRef::input(0), session(app, *id));
        video.and_then(|video| video.title).unwrap_or_default()
    };

    ids.iter().map(name).collect()
}

/// Types `name` for the video of every file, and does not end the typing
fn type_name(app: &mut App, first: FileId, name: &str) {
    let row = row_of(app, first, TrackRef::input(0));
    send(app, bulk::Message::NameTyped(row, name.to_owned()));
}

#[test]
fn the_pointer_over_a_row_ends_no_typing() {
    let (mut app, ids) = files(3);
    let row = row_of(&app, ids[0], TrackRef::input(0));
    type_name(&mut app, ids[0], "Film");
    for over in [true, false] {
        send(&mut app, bulk::Message::Hover(row.clone(), over));
    }
    send(&mut app, bulk::Message::PointerLeftMap);
    assert_eq!(video_names(&app, &ids), [""; 3]);
    type_name(&mut app, ids[0], "Films");
    send(&mut app, bulk::Message::NameDone(row));
    assert_eq!(video_names(&app, &ids), ["Films"; 3]);
}

#[test]
fn a_name_that_was_typed_is_there_before_what_is_pressed_next() {
    let (mut app, ids) = files(3);
    type_name(&mut app, ids[0], "Film");
    edit(&mut app, FileEdit::Overwrite(true));
    assert_eq!(video_names(&app, &ids), ["Film"; 3]);
    // each is an edit of its own
    undo(&mut app);
    assert_eq!(video_names(&app, &ids), ["Film"; 3]);
    undo(&mut app);
    assert_eq!(video_names(&app, &ids), [""; 3]);

    // other files are selected
    type_name(&mut app, ids[0], "Film");
    add_to_selection(&mut app, ids[2]);
    assert_eq!(video_names(&app, &ids), ["Film"; 3]);
}

#[test]
fn every_file_takes_its_own_name_as_its_title_or_none_or_its_own() {
    let (mut app, ids) = titled("One", "2");
    hold(&mut app, ids[1]);
    edit(&mut app, FileEdit::TitleFromFileName);
    assert_eq!(titles(&app, &ids), ["0", "One", "2"]);
    assert_eq!(will_change(&app), ids[..1], "the third is named so already");
    undo(&mut app);
    assert_eq!(titles(&app, &ids), ["", "One", "2"]);

    edit(&mut app, FileEdit::ClearTitle);
    assert_eq!(titles(&app, &ids), ["", "One", ""]);
    assert_eq!(will_change(&app), ids[2..]);
    edit(&mut app, FileEdit::OwnTitle);
    assert_eq!(titles(&app, &ids), ["", "One", "2"]);
    assert_eq!(will_change(&app), []);
}

/// Five files: with numbered chapters, with named ones, with none, with some
/// that are no plain list, and one with named ones that a job holds
pub(super) fn with_chapters() -> (App, Vec<FileId>) {
    let named = || {
        let chapter = |(uid, name): (u64, &str)| SourceChapter {
            uid: Some(uid),
            nanos: uid * 60_000_000_000,
            name: name.to_owned(),
        };

        SourceChapters::Plain([(1, "Intro"), (2, "End")].map(chapter).to_vec())
    };
    let other = SourceChapters::Other {
        editions: 2,
        chapters: 4,
    };
    let chapters = [
        numbered_chapters(2),
        named(),
        SourceChapters::None,
        other,
        named(),
    ];
    let (mut app, ids) = files(5);
    for (at, chapters) in chapters.into_iter().enumerate() {
        let mut probe = numbered_matroska_info(vec![video(0), audio(1)]);
        probe.chapters = chapters;
        reread(&mut app, ids[at], &format!("m/{at}.mkv"), probe);
    }
    hold(&mut app, ids[4]);

    (app, ids)
}

/// The names of the chapters of each output, or how many it has where they
/// are no plain list
pub(super) fn chapters(app: &App, ids: &[FileId]) -> Vec<String> {
    let chapters = |id: &FileId| {
        let session = session(app, *id);
        let input = &session.context().sources[0].chapters;
        let plan = &session.edits().spec.chapters;
        match plan.listed_in_output(input, &session.context().chapter_files) {
            ListedChapters::None => "-".to_owned(),
            ListedChapters::Counted { chapters, .. } => chapters.to_string(),
            ListedChapters::Plain(list) => {
                let names: Vec<&str> = list.iter().map(|(_, name)| name.as_str()).collect();
                names.join("|")
            }
        }
    };

    ids.iter().map(chapters).collect()
}

const NUMBERED: &str = "Chapter 01|Chapter 02";

#[test]
fn the_names_of_every_list_of_chapters_are_numbered_or_cleared() {
    let (mut app, ids) = with_chapters();
    let before = [NUMBERED, "Intro|End", "-", "4", "Intro|End"];
    assert_eq!(chapters(&app, &ids), before);

    edit(&mut app, FileEdit::NumberChapterNames);
    let numbered = [NUMBERED, NUMBERED, "-", "4", "Intro|End"];
    assert_eq!(chapters(&app, &ids), numbered);
    assert_eq!(will_change(&app), ids[1..2], "the others stay as they are");
    edit(&mut app, FileEdit::NumberChapterNames);
    undo(&mut app);
    assert_eq!(chapters(&app, &ids), before);

    edit(&mut app, FileEdit::ClearChapterNames);
    assert_eq!(chapters(&app, &ids), ["|", "|", "-", "4", "Intro|End"]);
    edit(&mut app, FileEdit::OwnChapters);
    assert_eq!(chapters(&app, &ids), before);
    assert_eq!(will_change(&app), []);
}

#[test]
fn the_chapters_go_from_every_file_that_has_some() {
    let (mut app, ids) = with_chapters();
    let before = chapters(&app, &ids);
    edit(&mut app, FileEdit::RemoveChapters);
    assert_eq!(chapters(&app, &ids), ["-", "-", "-", "-", "Intro|End"]);
    assert_eq!(will_change(&app), [ids[0], ids[1], ids[3]]);

    edit(&mut app, FileEdit::RemoveChapters);
    undo(&mut app);
    assert_eq!(chapters(&app, &ids), before);
}

/// How many files each of `ids` extracts
pub(super) fn extractions(app: &App, ids: &[FileId]) -> Vec<usize> {
    each(app, ids, |spec| spec.extracts.len())
}

#[test]
fn the_chapters_are_extracted_from_every_file_that_has_some() {
    let (mut app, ids) = with_chapters();
    let own_path = Extraction::chapters("other/second.xml");
    alone(&mut app, ids[1], |edits| {
        edits.spec.extracts.push(own_path.clone())
    });

    let extract = FileEdit::ExtractChapters(true);
    edit(&mut app, extract.clone());
    assert_eq!(extractions(&app, &ids), [1, 1, 0, 1, 0]);
    let of = |app: &App, at: usize| session(app, ids[at]).edits().spec.extracts.clone();
    assert_eq!(of(&app, 1), [own_path], "it was extracted already");
    assert_eq!(of(&app, 0)[0].path().parent(), Some(Path::new("m")));
    edit(&mut app, extract);
    undo(&mut app);
    assert_eq!(extractions(&app, &ids), [0, 1, 0, 0, 0]);

    edit(&mut app, FileEdit::ExtractChapters(false));
    assert_eq!(extractions(&app, &ids), [0; 5]);
}

#[test]
fn chapters_that_are_extracted_and_removed_hold_their_file_back() {
    let (mut app, ids) = with_chapters();
    edit(&mut app, FileEdit::ExtractChapters(true));
    edit(&mut app, FileEdit::RemoveChapters);
    assert_eq!(will_change(&app), []);
    let (group, reasons) = placed(&app, ids[0]);
    assert_eq!(group, Group::CannotRun);
    assert_eq!(
        reasons,
        [session(&app, ids[0]).plan().errors[0].to_string()]
    );
}

/// Five files with these attachments: two fonts, a font and a cover of which
/// the font was excluded alone, none, a cover, and a font in a file that a
/// job holds
pub(super) fn with_attachments() -> (App, Vec<FileId>) {
    let names: [&[&str]; 5] = [
        &["a.ttf", "b.ttf"],
        &["a.ttf", "cover.jpg"],
        &[],
        &["cover.png"],
        &["a.ttf"],
    ];
    let (mut app, ids) = files(5);
    for (at, names) in names.into_iter().enumerate() {
        let mut probe = numbered_matroska_info(vec![video(0), audio(1)]);
        for (id, name) in (1..).zip(names) {
            let mut attached = attachment(id);
            attached.filename = Some((*name).to_owned());
            probe.attachments.push(attached);
        }
        reread(&mut app, ids[at], &format!("m/{at}.mkv"), probe);
    }
    alone(&mut app, ids[1], |edits| {
        edits.spec.attachments.remove(0);
    });
    hold(&mut app, ids[4]);

    (app, ids)
}

/// The names of what each output has attached
pub(super) fn attachments(app: &App, ids: &[FileId]) -> Vec<String> {
    let names = |id: &FileId| {
        let session = session(app, *id);
        let input = &session.context().sources[0].attachments;
        let spec = &session.edits().spec;
        let kept = input
            .iter()
            .filter(|a| spec.kept_attachments().any(|id| id == a.id));
        let kept = kept.map(|a| a.filename.clone().unwrap());
        let attached = spec.attached_files();
        let attached = attached.map(|(path, name)| attachment_name(path, name).to_string());

        kept.chain(attached).collect::<Vec<_>>().join("|")
    };

    ids.iter().map(names).collect()
}

const ATTACHED: [&str; 5] = ["a.ttf|b.ttf", "cover.jpg", "", "cover.png", "a.ttf"];

#[test]
fn the_attachments_of_every_file_are_excluded_or_kept_again() {
    let (mut app, ids) = with_attachments();
    assert_eq!(attachments(&app, &ids), ATTACHED);

    edit(&mut app, FileEdit::ExcludeAttachments);
    assert_eq!(attachments(&app, &ids), ["", "", "", "", "a.ttf"]);
    edit(&mut app, FileEdit::ExcludeAttachments);
    undo(&mut app);
    assert_eq!(attachments(&app, &ids), ATTACHED);

    edit(&mut app, FileEdit::KeepAttachments);
    let kept = ["a.ttf|b.ttf", "a.ttf|cover.jpg", "", "cover.png", "a.ttf"];
    assert_eq!(attachments(&app, &ids), kept);
    assert_eq!(will_change(&app), []);
}

#[test]
fn a_file_is_attached_once_to_every_file() {
    let (mut app, ids) = with_attachments();
    let font = PathBuf::from("fonts/c.ttf");
    alone(&mut app, ids[2], |edits| {
        workbench::attach(edits, &[], font.clone());
        workbench::attach(edits, &[], "fonts/d.ttf".into());
    });
    let before = attachments(&app, &ids);

    let reached = ids[..4].to_vec();
    let picked = bulk::Message::Picked(reached, Some(FileEdit::Attach(vec![font.clone()])));
    send(&mut app, picked.clone());
    let attached = [
        "a.ttf|b.ttf|c.ttf",
        "cover.jpg|c.ttf",
        "c.ttf|d.ttf",
        "cover.png|c.ttf",
        "a.ttf",
    ];
    assert_eq!(attachments(&app, &ids), attached);
    send(&mut app, picked);
    assert_eq!(attachments(&app, &ids), attached);
    undo(&mut app);
    assert_eq!(attachments(&app, &ids), before);

    edit(&mut app, FileEdit::Attach(vec![font.clone()]));
    edit(&mut app, FileEdit::Detach(font));
    let detached = ["a.ttf|b.ttf", "cover.jpg", "d.ttf", "cover.png", "a.ttf"];
    assert_eq!(attachments(&app, &ids), detached);
}

#[test]
fn files_picked_together_are_attached_and_taken_back_together() {
    let (mut app, ids) = with_attachments();
    let fonts = vec![PathBuf::from("fonts/c.ttf"), "fonts/d.ttf".into()];
    // one of them is there already
    edit(&mut app, FileEdit::Attach(vec![fonts[1].clone()]));
    let before = attachments(&app, &ids);
    assert_eq!(before[2], "d.ttf");

    edit(&mut app, FileEdit::Attach(fonts));
    assert_eq!(attachments(&app, &ids)[2], "d.ttf|c.ttf");
    undo(&mut app);
    assert_eq!(attachments(&app, &ids), before);
}

#[test]
fn an_attached_image_is_the_cover_of_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let art = dir.path().join("art.png");
    std::fs::write(&art, png_header(200, 300)).unwrap();
    let (mut app, ids) = with_attachments();

    edit(&mut app, FileEdit::Attach(vec![art.clone()]));
    let covers = [
        "a.ttf|b.ttf|cover.png",
        "cover.png",
        "cover.png",
        "cover.png",
        "a.ttf",
    ];
    assert_eq!(attachments(&app, &ids), covers);
    undo(&mut app);
    assert_eq!(attachments(&app, &ids), ATTACHED);

    // detached again, it leaves each file the cover that it came with
    edit(&mut app, FileEdit::Attach(vec![art.clone()]));
    edit(&mut app, FileEdit::Detach(art));
    assert_eq!(attachments(&app, &ids), ATTACHED);
}

#[test]
fn the_attachments_of_every_file_are_extracted() {
    let (mut app, ids) = with_attachments();
    let own_path = Extraction::attachment(2, "other/b.ttf");
    alone(&mut app, ids[0], |edits| {
        edits.spec.extracts.push(own_path.clone())
    });

    let extract = FileEdit::ExtractAttachments(true);
    edit(&mut app, extract.clone());
    assert_eq!(extractions(&app, &ids), [2, 2, 0, 1, 0]);
    let first = &session(&app, ids[0]).edits().spec.extracts;
    assert!(first.contains(&own_path), "it was extracted already");
    // the fonts of one name do not go to one file, and none keeps another
    // file from its job
    assert_eq!(will_change(&app), [ids[0], ids[1], ids[3]]);
    let selected = app.selected_files();
    let placed = bulk::place_all(&selected, &app.files);
    assert!(placed.iter().all(|of| of.group != bulk::Group::CannotRun));
    edit(&mut app, extract);
    undo(&mut app);
    assert_eq!(extractions(&app, &ids), [1, 0, 0, 0, 0]);

    edit(&mut app, FileEdit::ExtractAttachments(false));
    assert_eq!(extractions(&app, &ids), [0; 5]);
}

#[test]
fn a_name_typed_for_all_is_in_the_files_before_one_is_opened() {
    let ways: [fn(FileId) -> Message; 3] = [Message::Select, Message::RailRow, |file| {
        Message::Bulk(bulk::Message::Open(file))
    }];
    for way in ways {
        let (mut app, ids) = files(2);
        type_name(&mut app, ids[0], "Film");
        let _ = app.update(way(ids[0]));
        assert_eq!(video_names(&app, &ids), ["Film", "Film"]);

        // a name typed in the file since then stays
        let typed = workbench::Message::Name(TrackRef::input(0), "Pilot".to_owned());
        let _ = app.update(Message::Workbench(typed));
        let _ = app.update(Message::BackToSelection);
        send(&mut app, bulk::Message::Apply);
        assert_eq!(video_names(&app, &ids), ["Pilot", "Film"]);
    }
}
