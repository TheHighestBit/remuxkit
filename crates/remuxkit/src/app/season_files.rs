//! Tests of the edits of whole files of a season: their outputs, titles,
//! chapters and attachments

use std::path::PathBuf;

use remuxkit_core::spec::{Destination, RemuxSpec};
use remuxkit_core::testing::{audio, numbered_matroska_info, video};
use remuxkit_core::tools::Tools;

use super::seasons::{add_to_selection, press, season, send, session, will_change};
use super::{App, Message};
use crate::bulk::{self, FileEdit, Group, RowEdit};
use crate::files::{Edits, FileId, JobState, Probe};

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
fn outputs(app: &App, ids: &[FileId]) -> Vec<String> {
    each(app, ids, |spec| spec.target().display().to_string())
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
    ];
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
    ];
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
    ];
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
