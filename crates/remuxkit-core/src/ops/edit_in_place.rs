use std::path::PathBuf;

use muxkit::{
    AddedAttachment, AttachmentChanges, ChapterEdit, DeletedAttachment, InPlaceEdits, TrackEdit,
    edit_in_place,
};

use super::Step;
use super::chapter_export::{self, ChapterExport};
use super::graph::Node;
use super::header_edits::{entry_edits, title_edit};
use crate::changes::changes;
use crate::cover::attachment_media_type;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::plan::PlanContext;
use crate::spec::{OutputChapters, RemuxSpec, attachment_name};

/// The edits of a file in place
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InPlaceEdit {
    pub(crate) path: PathBuf,
    pub(crate) edits: InPlaceEdits,
    /// The chapter file the job writes of the edited file. A step of its
    /// own would run after a step that no cancel stops, and a cancel
    /// between the two would report the edit as not made
    pub(crate) chapter_export: Option<ChapterExport>,
}

/// The node that makes the edits of `spec` to its input. It reads the files
/// it attaches, rewrites the input, and writes the job's chapter file
pub(super) fn editing(spec: &RemuxSpec, context: &PlanContext) -> Node {
    let chapter_export = chapter_export::of_edited_file(spec);
    let writes = chapter_export.iter().map(|export| export.path.clone());
    let writes = writes.collect();
    let edit = InPlaceEdit {
        path: spec.input.clone(),
        edits: in_place_edits(spec, context),
        chapter_export,
    };

    Node {
        step: Step::EditInPlace(Box::new(edit)),
        reads: spec
            .attached_files()
            .map(|(path, _)| path.to_owned())
            .collect(),
        writes,
        rewrites: Some(spec.input.clone()),
    }
}

/// The edits `spec` makes to its input. The tracks go by their TrackNumber,
/// and the attachments by their place
fn in_place_edits(spec: &RemuxSpec, context: &PlanContext) -> InPlaceEdits {
    let input = &context.sources[0];
    let changes = changes(spec, context);
    let mut tracks: Vec<_> = (entry_edits(&changes).into_iter())
        .filter(|(track, _)| track.source == 0)
        .map(|(track, entry)| {
            let common = input.track(track.id).map(|(_, common)| common);
            let edit = TrackEdit {
                number: common.and_then(|common| common.number),
                uid: common.and_then(|common| common.uid),
                label: format!("track {track}"),
                entry,
            };
            (track, edit)
        })
        .collect();
    tracks.sort_by_key(|(track, _)| *track);

    let kept = |id| spec.kept_attachments().any(|kept| kept == id);
    let deleted: Vec<DeletedAttachment> = (input.attachments.iter())
        .filter(|attachment| !kept(attachment.id))
        .map(|attachment| DeletedAttachment {
            place: attachment.id,
            uid: attachment.uid,
        })
        .collect();
    let added: Vec<AddedAttachment> = (spec.attached_files())
        .map(|(path, name)| AddedAttachment {
            path: path.to_owned(),
            name: attachment_name(path, name),
        })
        .collect();
    let attachments =
        (!deleted.is_empty() || !added.is_empty()).then_some(AttachmentChanges { deleted, added });

    InPlaceEdits {
        title: title_edit(&changes),
        tracks: tracks.into_iter().map(|(_, edit)| edit).collect(),
        attachments,
        chapters: match (spec.chapters).of_output(&input.chapters, &context.chapter_files) {
            OutputChapters::OfInput => ChapterEdit::Keep,
            OutputChapters::None => ChapterEdit::Drop,
            OutputChapters::Rows(rows) => ChapterEdit::List(rows.to_vec()),
            OutputChapters::OfFile(file) => ChapterEdit::Element(file.chapters.clone()),
        },
    }
}

/// Makes the edits of `edit` to its file. `attachment_media_type` names the
/// media type of each file it attaches. `progress` hears the share of the
/// bytes written
fn make(edit: &InPlaceEdit, progress: &mut dyn FnMut(f32)) -> Result<(), muxkit::Error> {
    edit_in_place(&edit.path, &edit.edits, attachment_media_type, progress)
}

/// `edit` as a job's work. A cancel does not stop it. A chapter file that
/// cannot be written is a warning: the edit is made by then
pub(super) fn run(edit: &InPlaceEdit, sink: &Sink) -> Result<JobOutcome, JobError> {
    match make(edit, &mut |share| sink.progress(share)) {
        Ok(()) => {
            let Some(export) = &edit.chapter_export else {
                return Ok(JobOutcome::Success);
            };
            let unwritten = match chapter_export::write(export) {
                Ok(None) => return Ok(JobOutcome::Success),
                Ok(Some(unwritten)) => unwritten,
                Err(error) => format!("the chapter file was not written: {error}"),
            };
            sink.warning(unwritten);

            Ok(JobOutcome::SuccessWithWarnings)
        }
        Err(muxkit::Error::Io(error)) => Err(JobError::EditInPlaceIo(error)),
        Err(error @ (muxkit::Error::Format(_) | muxkit::Error::Track { .. })) => {
            let reason = error.to_string();
            sink.error(reason.clone());
            Err(JobError::EditInPlace {
                errors: vec![reason],
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use muxkit::{id, identify};

    use super::*;
    use crate::testing::{
        Element, cluster, matroska, png_header, seek_head, simple_block, track_entry,
    };

    #[test]
    fn a_file_an_edit_attaches_is_named_by_its_bytes_or_its_extension() {
        let info = vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ];
        let info = Element::Master(id::INFO, info);
        let tracks = Element::Master(id::TRACKS, vec![track_entry(1, 101, Vec::new())]);
        // an edit needs a SeekHead that lists what it moves
        let info_at = seek_head(&[(id::INFO, 0), (id::TRACKS, 0)]).bytes().len() as u64;
        let tracks_at = info_at + info.bytes().len() as u64;
        let file = matroska(vec![
            seek_head(&[(id::INFO, info_at), (id::TRACKS, tracks_at)]),
            info,
            tracks,
            cluster(0, vec![simple_block(1, 0, b"video")]),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("film.mkv");
        std::fs::write(&path, file).unwrap();
        // a picture is told by its bytes, whatever its name
        let files = [
            ("cover.bin", png_header(1, 1)),
            ("font.otf", b"OTTO".to_vec()),
        ];
        let added = files.iter().map(|(name, bytes)| {
            std::fs::write(dir.path().join(name), bytes).unwrap();
            AddedAttachment {
                path: dir.path().join(name),
                name: (*name).to_owned(),
            }
        });
        let edit = InPlaceEdit {
            path: path.clone(),
            edits: InPlaceEdits {
                attachments: Some(AttachmentChanges {
                    deleted: Vec::new(),
                    added: added.collect(),
                }),
                ..InPlaceEdits::default()
            },
            chapter_export: None,
        };

        make(&edit, &mut |_| {}).unwrap();

        let attached = identify(&path).unwrap().attachments;
        let attached: Vec<(Option<&str>, Option<&str>)> = (attached.iter())
            .map(|file| (file.name.as_deref(), file.media_type.as_deref()))
            .collect();
        let expected = [
            (Some("cover.bin"), Some("image/png")),
            (Some("font.otf"), Some("font/otf")),
        ];
        assert_eq!(attached, expected);
    }
}
