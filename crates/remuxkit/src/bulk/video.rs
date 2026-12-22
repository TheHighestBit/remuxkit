//! The pane of the video tracks of many files

use remuxkit_core::encoder_parameters::SavedSet;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{ExtractRef, TrackRef, TrackSelection};

use super::edits::compared;
use crate::files::{DetectPress, Edits, FileEntry, FileId, Files, Probe};
use crate::workbench::{
    self, EncodeStart, LineField, VideoEdit, edit_rpus, edit_video, extract_metadata_of,
    extracts_metadata, line_field_of_many, takes_dolby_vision_edit, takes_encode, type_line,
    type_set,
};

/// The kept video tracks of a file that take an encode. A track that is left
/// out is passed by
pub fn encodable_in(edits: &Edits, context: &PlanContext) -> impl Iterator<Item = TrackRef> {
    let video = |track: &&TrackSelection| track.kind == TrackKind::Video;
    let kept = edits.spec.tracks.iter().filter(video);

    kept.map(TrackSelection::track_ref)
        .filter(|track| !edits.left_out.contains(track) && takes_encode(*track, context))
}

/// The video tracks of `selected` that the pane encodes
pub fn encodable(files: &Files, selected: &[FileId]) -> Vec<(FileId, TrackRef)> {
    let compared = compared(files, selected).into_iter();
    let tracks = compared.flat_map(|(file, session)| {
        let tracks = encodable_in(session.edits(), session.context());
        tracks.map(move |track| (file, track))
    });

    tracks.collect()
}

/// The field of the line of parameters that the video tracks of `selected`
/// share, once `field` follows their edits
pub fn line_of(field: Option<LineField>, files: &Files, selected: &[FileId]) -> Option<LineField> {
    let compared = compared(files, selected);
    let tracks = compared.iter().flat_map(|(_, session)| {
        let edits = session.edits();
        encodable_in(edits, session.context()).map(move |track| (edits, track))
    });

    line_field_of_many(field, &tracks.collect::<Vec<_>>())
}

/// Whether the video tracks of `selected` are all encoded by one line of
/// parameters
pub fn shares_a_line(files: &Files, selected: &[FileId]) -> bool {
    line_of(None, files, selected).is_some_and(|line| !line.differs())
}

/// Makes `text` the line of the encode of each video track of `selected`, as
/// typing it in the pane does. `set` is the saved set that it is
pub fn share_line(files: &mut Files, selected: &[FileId], text: &str, set: Option<&SavedSet>) {
    each(files, selected, |edits, _, track| {
        type_line(edits, track, text.to_owned());
        if let Some(set) = set {
            edits.note_last_set(track, set);
        }
    });
}

/// Has the crop be detected in each video track of `selected`
pub fn detect_crops(files: &mut Files, selected: &[FileId]) -> DetectPress {
    let press = files.next_detect_press(true);
    for (file, track) in encodable(files, selected) {
        if let Some(file) = files.get_mut(file) {
            file.detect_crop(track, press);
        }
    }

    press
}

/// Does what a control of the pane says to the video tracks of `selected`.
/// `line` is the field of their line of parameters
pub fn edit(
    files: &mut Files,
    selected: &[FileId],
    line: &mut Option<LineField>,
    start: &EncodeStart,
    message: workbench::Message,
) {
    match message {
        workbench::Message::VideoEdit(_, edit)
            if edit.edits_rpus() || matches!(edit, VideoEdit::BakeFel(_)) =>
        {
            each(files, selected, |edits, context, track| {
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
        workbench::Message::VideoEdit(_, edit) => {
            // as in the pane of one file, an edit of the crop is newer than
            // the last detection
            let of_size = match &edit {
                VideoEdit::CropSideOf(size, ..) => Some(Some(*size)),
                VideoEdit::CropSide(..) | VideoEdit::Encode(_) => Some(None),
                _ => None,
            };
            if let Some(of_size) = of_size {
                for (file, track) in encodable(files, selected) {
                    let Some(file) = files.get_mut(file) else {
                        continue;
                    };
                    if of_size.is_none_or(|size| shown_size(file, track) == Some(size)) {
                        file.set_crop_detection(track, None);
                    }
                }
            }
            encode(files, selected, start, &edit);
        }
        workbench::Message::PickEncodeOn(_, pick, shown_start) => {
            let edit = VideoEdit::EncodeOn(pick, shown_start);
            encode(files, selected, start, &edit);
        }
        workbench::Message::EncoderLine(_, action) => {
            let Some(field) = line.as_mut() else {
                return;
            };
            if !field.perform(action) {
                return;
            }

            let mut shows = None;
            each(files, selected, |edits, _, track| {
                shows = shows.take().or(type_line(edits, track, field.text()));
            });
            if let Some(subject) = shows {
                field.now_shows(subject);
            }
        }
        workbench::Message::TakeSet(_, set) => {
            each(files, selected, |edits, _, track| {
                type_set(edits, track, &set)
            });
        }
        workbench::Message::ExtractRpu(_) => extract(files, selected, ExtractRef::Rpu),
        workbench::Message::ExtractHdr10Plus(_) => extract(files, selected, ExtractRef::Hdr10Plus),
        _ => {}
    }
}

/// Extracts the metadata that `subject` names from each video track whose
/// output has it. Where all of them are, none is any more
fn extract(files: &mut Files, selected: &[FileId], subject: fn(TrackRef) -> ExtractRef) {
    let on = compared(files, selected).iter().any(|(_, session)| {
        let (edits, context) = (session.edits(), session.context());
        encodable_in(edits, context)
            .any(|track| extracts_metadata(edits, context, subject(track)) == Some(false))
    });

    each(files, selected, |edits, context, track| {
        if extracts_metadata(edits, context, subject(track)).is_some() {
            extract_metadata_of(edits, subject(track), on);
        }
    });
}

/// The width and height of the picture of `track`, before a crop
fn shown_size(file: &FileEntry, track: TrackRef) -> Option<(u32, u32)> {
    let Probe::Ready(session) = &file.probe else {
        return None;
    };
    let source = session.context().sources.get(track.source)?;

    Some(source.video(track.id)?.shown_size())
}

fn encode(files: &mut Files, selected: &[FileId], start: &EncodeStart, edit: &VideoEdit) {
    each(files, selected, |edits, context, track| {
        edit_video(start, edits, context, track, edit.clone());
    });
}

/// Does `edit` to each video track of `selected` that takes an encode
fn each(
    files: &mut Files,
    selected: &[FileId],
    mut edit: impl FnMut(&mut Edits, &PlanContext, TrackRef),
) {
    let reached: Vec<FileId> = (compared(files, selected).into_iter())
        .map(|(file, _)| file)
        .collect();
    for file in reached {
        let Some(session) = files.get_mut(file).and_then(FileEntry::editable) else {
            continue;
        };
        session.edit(|context, edits| {
            let tracks: Vec<TrackRef> = encodable_in(edits, context).collect();
            for track in tracks {
                edit(edits, context, track);
            }
        });
    }
}
