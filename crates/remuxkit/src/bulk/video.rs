//! What the pane of video tracks does to those of many files

use remuxkit_core::bulk::DvGoal;
use remuxkit_core::encoder_parameters::SavedSet;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::spec::{ExtractRef, TrackRef};

use crate::files::{DetectPress, Edits, FileEntry, FileId, Files, Probe, Session};
use crate::workbench::goal::{self, Asked};
use crate::workbench::{
    self, EncodeStart, LineField, VideoEdit, edit_rpus, edit_video, extract_metadata_of,
    extracts_metadata, line_field_of_many, takes_dolby_vision_edit, takes_encode, type_line,
    type_set,
};

/// Those of `tracks` that take an encode. A bare stream takes none
pub fn encodable(files: &Files, tracks: Vec<(FileId, TrackRef)>) -> Vec<(FileId, TrackRef)> {
    let takes = |(file, track): &(FileId, TrackRef)| {
        let session = files.get(*file).and_then(session);

        session.is_some_and(|session| takes_encode(*track, session.context()))
    };

    tracks.into_iter().filter(takes).collect()
}

fn session(file: &FileEntry) -> Option<&Session> {
    match &file.probe {
        Probe::Ready(session) => Some(session),
        _ => None,
    }
}

/// The field of the line of parameters that `tracks` share, video tracks
/// that take an encode, once `field` follows their edits
pub fn line_of(
    field: Option<LineField>,
    files: &Files,
    tracks: &[(FileId, TrackRef)],
) -> Option<LineField> {
    let tracks = tracks.iter().filter_map(|(file, track)| {
        let session = files.get(*file).and_then(session)?;

        Some((session.edits(), *track))
    });

    line_field_of_many(field, &tracks.collect::<Vec<_>>())
}

/// Makes `text` the line of the encode of each of `tracks`, as typing it in
/// the pane does. `set` is the saved set that it is
pub fn share_line(
    files: &mut Files,
    tracks: &[(FileId, TrackRef)],
    text: &str,
    set: Option<&SavedSet>,
) {
    each_encodable(files, tracks, |edits, _, track| {
        type_line(edits, track, text.to_owned());
        if let Some(set) = set {
            edits.note_last_set(track, set);
        }
    });
}

/// Has each of `tracks` go toward `goal` (`goal::ask`). `None` leaves them
/// the Dolby Vision that they came with
pub fn ask(files: &mut Files, tracks: &[(FileId, TrackRef)], goal: Option<DvGoal>) {
    each(files, tracks, |edits, context, track| {
        goal::ask(edits, context, goal, |of| of == track);
    });
}

/// Has each of `tracks` that goes toward the target of `goal` go there in its
/// ways. A track that does not any more stays as it is
pub fn ask_ways(files: &mut Files, tracks: &[(FileId, TrackRef)], goal: DvGoal) {
    each(files, tracks, |edits, context, track| {
        let same = |asked: &Asked| asked.track == track && asked.goal.target == goal.target;
        if edits.asked.iter().any(same) {
            goal::ask(edits, context, Some(goal), |of| of == track);
        }
    });
}

/// Switches the Dolby Vision edits of `tracks` off, as the pane of one file
/// does. A track that is left out keeps those it has, and goes toward the
/// goal no more
pub fn switch_dolby_vision_off(
    files: &mut Files,
    tracks: &[(FileId, TrackRef)],
    start: &EncodeStart,
) {
    each(files, tracks, |edits, context, track| {
        if edits.left_out.contains(&track) {
            edits.asked.retain(|asked| asked.track != track);
        } else {
            edit_video(start, edits, context, track, VideoEdit::DolbyVision(false));
        }
    });
}

/// Has the crop be detected in each of `tracks`
pub fn detect_crops(files: &mut Files, tracks: Vec<(FileId, TrackRef)>) -> DetectPress {
    let press = files.next_detect_press(true);
    for (file, track) in encodable(files, tracks) {
        if let Some(file) = files.get_mut(file) {
            file.detect_crop(track, press);
        }
    }

    press
}

/// Does what a control of the pane says to `tracks`, which are video tracks.
/// `line` is the field of their line of parameters
pub fn edit(
    files: &mut Files,
    tracks: &[(FileId, TrackRef)],
    line: &mut Option<LineField>,
    start: &EncodeStart,
    message: workbench::Message,
) {
    match message {
        workbench::Message::VideoEdit(_, edit)
            if edit.edits_rpus() || matches!(edit, VideoEdit::BakeFel(_)) =>
        {
            each(files, tracks, |edits, context, track| {
                if !takes_dolby_vision_edit(track, edits, context, &edit) {
                    return;
                }
                match edit {
                    VideoEdit::BakeFel(_) => {
                        edit_video(start, edits, context, track, edit.clone());
                    }
                    _ => edit_rpus(start, edits, context, track, edit.clone()),
                }
            });
        }
        workbench::Message::VideoEdit(_, edit) if edit.edits_hdr10plus() => {
            each(files, tracks, |edits, context, track| {
                edit_video(start, edits, context, track, edit.clone());
            });
        }
        workbench::Message::VideoEdit(_, edit) => {
            // as in the pane of one file, an edit of the crop is newer than
            // the last detection
            let of_size = match &edit {
                VideoEdit::CropSideOf(size, ..) => Some(Some(*size)),
                VideoEdit::CropSide(..) | VideoEdit::Encode(_) => Some(None),
                _ => None,
            };
            if let Some(of_size) = of_size {
                for (file, track) in tracks {
                    let Some(file) = files.get_mut(*file) else {
                        continue;
                    };
                    if of_size.is_none_or(|size| shown_size(file, *track) == Some(size)) {
                        file.set_crop_detection(*track, None);
                    }
                }
            }
            encode(files, tracks, start, &edit);
        }
        workbench::Message::PickEncodeOn(_, pick, shown_start) => {
            let edit = VideoEdit::EncodeOn(pick, shown_start);
            encode(files, tracks, start, &edit);
        }
        workbench::Message::EncoderLine(_, action) => {
            let Some(field) = line.as_mut() else {
                return;
            };
            if !field.perform(action) {
                return;
            }

            let mut shows = None;
            each_encodable(files, tracks, |edits, _, track| {
                shows = shows.take().or(type_line(edits, track, field.text()));
            });
            if let Some(subject) = shows {
                field.now_shows(subject);
            }
        }
        workbench::Message::TakeSet(_, set) => {
            each_encodable(files, tracks, |edits, _, track| {
                type_set(edits, track, &set);
            });
        }
        workbench::Message::ExtractRpu(_) => extract(files, tracks, ExtractRef::Rpu),
        workbench::Message::ExtractHdr10Plus(_) => extract(files, tracks, ExtractRef::Hdr10Plus),
        _ => {}
    }
}

/// Extracts the metadata that `subject` names from each of `tracks` whose
/// output has it. Where all of them are, none is any more
fn extract(files: &mut Files, tracks: &[(FileId, TrackRef)], subject: fn(TrackRef) -> ExtractRef) {
    let on = tracks.iter().any(|(file, track)| {
        let extracted = files.get(*file).and_then(session).and_then(|session| {
            extracts_metadata(session.edits(), session.context(), subject(*track))
        });

        extracted == Some(false)
    });

    each(files, tracks, |edits, context, track| {
        if extracts_metadata(edits, context, subject(track)).is_some() {
            extract_metadata_of(edits, subject(track), on);
        }
    });
}

/// The width and height of the picture of `track`, before a crop
fn shown_size(file: &FileEntry, track: TrackRef) -> Option<(u32, u32)> {
    let source = session(file)?.context().sources.get(track.source)?;

    Some(source.video(track.id)?.shown_size())
}

fn encode(files: &mut Files, tracks: &[(FileId, TrackRef)], start: &EncodeStart, edit: &VideoEdit) {
    each_encodable(files, tracks, |edits, context, track| {
        edit_video(start, edits, context, track, edit.clone());
    });
}

/// Does `edit` to each of `tracks` that takes an encode
fn each_encodable(
    files: &mut Files,
    tracks: &[(FileId, TrackRef)],
    edit: impl FnMut(&mut Edits, &PlanContext, TrackRef),
) {
    let tracks = encodable(files, tracks.to_vec());
    each(files, &tracks, edit);
}

/// Does `edit` to each of `tracks`, where those of a file stand together
fn each(
    files: &mut Files,
    tracks: &[(FileId, TrackRef)],
    mut edit: impl FnMut(&mut Edits, &PlanContext, TrackRef),
) {
    for of_file in tracks.chunk_by(|(file, _), (next, _)| file == next) {
        let session = files.get_mut(of_file[0].0).and_then(FileEntry::editable);
        let Some(session) = session else {
            continue;
        };
        session.edit(|context, edits| {
            for (_, track) in of_file {
                edit(edits, context, *track);
            }
        });
    }
}
