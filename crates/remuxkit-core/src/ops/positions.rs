use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use muxkit::{check_edited_positions, id::Id};
use tokio::sync::Notify;

use super::Step;
use crate::job::Divergence;

/// The IDs of the elements the edits in place among `steps` write. `None`
/// when no step edits a file in place.
///
/// A file that a step writes anew is not checked here. The check of a
/// whole file visits each cluster and each cue point, which is tens of
/// thousands of scattered reads of a film, and what it could find is a
/// writer's wrong position, which the writer's own tests are there for.
/// An edit in place changes the user's only copy, and its check reads
/// what lies ahead of the clusters alone
fn written_in_place<'a>(steps: impl Iterator<Item = &'a Step>) -> Option<Vec<Id>> {
    let mut written: Option<Vec<Id>> = None;
    for step in steps {
        if let Step::EditInPlace(edit) = step {
            let ids = edit.edits.written_ids();
            written.get_or_insert_default().extend(ids);
        }
    }

    written
}

/// The divergence of the container at `path` when the positions an edit
/// in place wrote do not check. `steps` are the job's. A cancel stops the
/// check, and the divergence says so
pub(crate) async fn verify<'a>(
    steps: impl Iterator<Item = &'a Step>,
    path: &Path,
    cancel: &Notify,
) -> Vec<Divergence> {
    let Some(written) = written_in_place(steps) else {
        return Vec::new();
    };

    let stop = Arc::new(AtomicBool::new(false));
    let task = {
        let (path, stop) = (path.to_owned(), Arc::clone(&stop));
        tokio::task::spawn_blocking(move || check_edited_positions(&path, &written, &stop))
    };
    tokio::pin!(task);
    let checked = tokio::select! {
        checked = &mut task => checked,
        _ = cancel.notified() => {
            stop.store(true, Relaxed);
            task.await
        }
    };

    let actual = match checked {
        Ok(Ok(_)) => return Vec::new(),
        Ok(Err(muxkit::Error::Io(error))) if error.kind() == io::ErrorKind::Interrupted => {
            "unchecked, the job was cancelled".to_owned()
        }
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };

    vec![Divergence {
        track: None,
        field: "positions".to_owned(),
        expected: "each where the file puts it".to_owned(),
        actual,
    }]
}

#[cfg(test)]
mod tests {
    use muxkit::{InPlaceEdits, id};

    use super::*;
    use crate::ops::edit_in_place::InPlaceEdit;
    use crate::testing::{Element, matroska, seek_head};

    #[tokio::test]
    async fn a_file_whose_positions_do_not_check_diverges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        let info = Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        );
        let info_at = seek_head(&[(id::INFO, 0)]).bytes().len() as u64;
        // the SeekHead's entry is a byte off
        let file = matroska(vec![seek_head(&[(id::INFO, info_at + 1)]), info]);
        std::fs::write(&path, file).unwrap();
        let edit = Step::EditInPlace(Box::new(InPlaceEdit {
            path: path.clone(),
            edits: InPlaceEdits::default(),
            chapter_export: None,
        }));
        let remux = Step::Script {
            script: String::new(),
        };
        let cancel = Notify::new();

        let diverged = verify([&edit].into_iter(), &path, &cancel).await;
        let fields: Vec<&str> = diverged.iter().map(|d| d.field.as_str()).collect();
        assert_eq!(fields, ["positions"]);
        let unchecked = verify([&remux].into_iter(), &path, &cancel).await;
        assert_eq!(unchecked, Vec::new(), "only an edit in place is checked");
    }

    #[test]
    fn an_edit_in_place_has_the_elements_it_writes_checked() {
        let edit = Step::EditInPlace(Box::new(InPlaceEdit {
            path: "in.mkv".into(),
            edits: InPlaceEdits {
                title: crate::spec::Edit::Set("A".to_owned()),
                ..InPlaceEdits::default()
            },
            chapter_export: None,
        }));

        let written = written_in_place([&edit].into_iter());
        assert_eq!(written, Some(vec![id::SEEK_HEAD, id::INFO]));
    }
}
