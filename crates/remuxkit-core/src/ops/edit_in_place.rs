use std::path::PathBuf;

use super::Step;
use super::graph::Node;
use super::rewrite::{entry_edits, title_edit};
use crate::changes::changes;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::matroska::{
    self, AddedAttachment, AttachmentChanges, DeletedAttachment, InPlaceEdits, TrackEdit,
    edit_in_place,
};
use crate::plan::PlanContext;
use crate::spec::{RemuxSpec, attachment_name};

/// The engine name shown for the edit step
pub(super) const ENGINE: &str = "remuxkit";

/// The edits of a file in place
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InPlaceEdit {
    pub(crate) path: PathBuf,
    pub(crate) edits: InPlaceEdits,
}

/// The node that makes the edits of `spec` to its input. It reads the files
/// it attaches, and rewrites the input
pub(super) fn editing(spec: &RemuxSpec, context: &PlanContext) -> Node {
    let edit = InPlaceEdit {
        path: spec.input.clone(),
        edits: in_place_edits(spec, context),
    };

    Node {
        step: Step::EditInPlace(Box::new(edit)),
        reads: spec
            .attached_files()
            .map(|(path, _)| path.to_owned())
            .collect(),
        writes: Vec::new(),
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
        drop_chapters: !spec.keep_chapters,
    }
}

/// `edit` as a job's work. A cancel does not stop it
pub(super) fn run(edit: &InPlaceEdit, sink: &Sink) -> Result<JobOutcome, JobError> {
    match edit_in_place(&edit.path, &edit.edits, &mut |share| sink.progress(share)) {
        Ok(()) => Ok(JobOutcome::Success),
        Err(matroska::Error::Io(error)) => Err(JobError::EditInPlaceIo(error)),
        Err(matroska::Error::Format(reason)) => {
            sink.error(reason.clone());
            Err(JobError::EditInPlace {
                errors: vec![reason],
            })
        }
    }
}
