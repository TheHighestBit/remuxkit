//! Tests of the edits of whole files of a season: their outputs, titles,
//! chapters and attachments

use remuxkit_core::spec::RemuxSpec;
use remuxkit_core::testing::{audio, video};
use remuxkit_core::tools::Tools;

use super::App;
use super::seasons::{press, season, send, session, will_change};
use crate::bulk::{self, FileEdit, Group, RowEdit};
use crate::files::{FileId, JobState};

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
    let alone = app.files.get_mut(ids[1]).unwrap().editable().unwrap();
    alone.edit(|_, edits| edits.spec.overwrite = true);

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
        let session = app.files.get_mut(*id).unwrap().editable().unwrap();
        session.edit(|_, edits| {
            edits.spec.destination = remuxkit_core::spec::Destination::new_file("m/same.mkv");
        });
    }
    edit(&mut app, FileEdit::Overwrite(true));

    assert_eq!(will_change(&app), ids[2..]);
    let (group, reasons) = placed(&app, ids[0]);
    assert_eq!(group, Group::CannotRun);
    assert!(reasons[0].starts_with("1.mkv writes the same file"));
}
