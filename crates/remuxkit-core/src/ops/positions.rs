use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use tokio::sync::Notify;

use super::Step;
use crate::job::Divergence;
use crate::matroska::{self, check_edited_positions, check_positions, id::Id};

/// How much of a container its position check reads
#[derive(Debug, Clone, PartialEq, Eq)]
enum PositionCheck {
    /// Every position, for a file the copy wrote
    Whole,
    /// What an edit in place may change. The elements of these IDs have
    /// their CRC-32s checked
    Edited(Vec<Id>),
}

/// The check `steps` call for. A step that writes the container anew calls
/// for the whole check. Else a step that edits it in place calls for the
/// check of the edit. `None` when no step writes a Matroska file of
/// remuxkit's
fn check_of<'a>(steps: impl Iterator<Item = &'a Step>) -> Option<PositionCheck> {
    let mut written: Option<Vec<Id>> = None;
    for step in steps {
        match step {
            Step::Rewrite(_) => return Some(PositionCheck::Whole),
            Step::EditInPlace(edit) => {
                let ids = edit.edits.written_ids();
                written.get_or_insert_default().extend(ids);
            }
            _ => {}
        }
    }

    written.map(PositionCheck::Edited)
}

/// The divergence of the container at `path` when its positions do not
/// check. `steps` are the job's. A cancel during the check stops it, and
/// the divergence says so. One that came before the check does not
pub(crate) async fn verify<'a>(
    steps: impl Iterator<Item = &'a Step>,
    path: &Path,
    cancel: &Notify,
) -> Vec<Divergence> {
    let Some(check) = check_of(steps) else {
        return Vec::new();
    };

    // a cancel during a step that cannot stop leaves a permit. It is not a
    // cancel of the check
    tokio::select! {
        biased;
        _ = cancel.notified() => {}
        _ = std::future::ready(()) => {}
    }

    let stop = Arc::new(AtomicBool::new(false));
    let task = {
        let (path, stop) = (path.to_owned(), Arc::clone(&stop));
        tokio::task::spawn_blocking(move || match &check {
            PositionCheck::Whole => check_positions(&path, &stop),
            PositionCheck::Edited(written) => check_edited_positions(&path, written, &stop),
        })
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
        Ok(Err(matroska::Error::Io(error))) if error.kind() == io::ErrorKind::Interrupted => {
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
    use super::*;
    use crate::matroska::{InPlaceEdits, id};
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
        }));
        let remux = Step::Remux { args: Vec::new() };
        let cancel = Notify::new();

        let diverged = verify([&edit].into_iter(), &path, &cancel).await;
        let fields: Vec<&str> = diverged.iter().map(|d| d.field.as_str()).collect();
        assert_eq!(fields, ["positions"]);
        let unchecked = verify([&remux].into_iter(), &path, &cancel).await;
        assert_eq!(
            unchecked,
            Vec::new(),
            "a mkvmerge step writes no file of remuxkit's"
        );
    }

    #[tokio::test]
    async fn a_cancel_before_the_check_does_not_stop_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        let info = Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        );
        let info_at = seek_head(&[(id::INFO, 0)]).bytes().len() as u64;
        let file = matroska(vec![seek_head(&[(id::INFO, info_at)]), info]);
        std::fs::write(&path, file).unwrap();
        let edit = Step::EditInPlace(Box::new(InPlaceEdit {
            path: path.clone(),
            edits: InPlaceEdits::default(),
        }));
        let cancel = Notify::new();
        // as a cancel during the edit leaves it
        cancel.notify_one();

        let diverged = verify([&edit].into_iter(), &path, &cancel).await;
        assert_eq!(diverged, Vec::new(), "the check ran and the file checks");
    }

    #[test]
    fn an_edit_in_place_has_the_elements_it_writes_checked() {
        let edit = Step::EditInPlace(Box::new(InPlaceEdit {
            path: "in.mkv".into(),
            edits: InPlaceEdits {
                title: crate::spec::Edit::Set("A".to_owned()),
                ..InPlaceEdits::default()
            },
        }));

        let edited = check_of([&edit].into_iter());
        assert_eq!(
            edited,
            Some(PositionCheck::Edited(vec![id::SEEK_HEAD, id::INFO]))
        );
    }
}
