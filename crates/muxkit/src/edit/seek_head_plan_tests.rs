use super::super::AddedAttachment;
use super::super::id::{self, Id};
use super::test_files::{
    clusters, edited, info, layout_of, named, segment_of, short_listed_file, titled, top_level,
    tracks, void, written,
};
use super::{AttachmentChanges, InPlaceEdits};
use crate::testing::{Element, matroska};

#[test]
fn a_one_byte_leftover_widens_the_size_field_of_the_seek_head() {
    let dir = tempfile::tempdir().unwrap();
    // a new entry, its position in two bytes, takes 15 bytes of the Void of
    // 16 after the SeekHead
    let listed = [id::INFO, id::TRACKS];
    let segment = segment_of(&listed, 16, vec![info("A"), tracks(), clusters()]);
    let path = written(dir.path(), &matroska(segment));
    let before = layout_of(&path).seek_heads[0].seek_head.header;
    let added = dir.path().join("added.bin");
    std::fs::write(&added, [7; 30]).unwrap();
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: added,
                name: "added.bin".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    assert_eq!(identity.attachments.len(), 1);
    let after = layout_of(&path).seek_heads[0].seek_head.header;
    assert_eq!(after.size_length, before.size_length + 1);
    assert_eq!(top_level(&path)[1], id::INFO, "no Void after the SeekHead");
}

#[test]
fn the_seek_head_leaves_the_rest_of_its_void_to_moved_elements() {
    let dir = tempfile::tempdir().unwrap();
    let elements = vec![info("A"), tracks(), void(10), clusters()];
    let path = written(
        dir.path(),
        &matroska(segment_of(&[id::INFO, id::TRACKS], 120, elements)),
    );
    let len = std::fs::metadata(&path).unwrap().len();

    let identity = edited(&path, &named(2, "a name longer than the Void after Tracks"));
    assert_eq!(
        identity.tracks[1].name.as_deref(),
        Some("a name longer than the Void after Tracks")
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len, "nothing grew");
    assert_eq!(
        top_level(&path),
        [
            id::SEEK_HEAD,
            id::VOID,
            id::TRACKS,
            id::INFO,
            // the old Tracks merged with the Void after it
            id::VOID,
            id::CLUSTER
        ]
    );
}

#[test]
fn a_full_seek_head_moves_to_the_end_behind_one_that_points_to_it() {
    let dir = tempfile::tempdir().unwrap();
    // no Void after the SeekHead, whose positions take a byte each, so the
    // entry of new Attachments has no room
    let listed = [id::INFO, id::TRACKS];
    let source = short_listed_file(&listed, 0, vec![info("A"), tracks(), clusters()]);
    let path = written(dir.path(), &source);
    let added = dir.path().join("added.bin");
    std::fs::write(&added, [7; 30]).unwrap();
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: added,
                name: "added.bin".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    assert_eq!(identity.attachments.len(), 1);
    let layout = layout_of(&path);
    let pointer: Vec<Id> = (layout.seek_heads[0].entries.iter())
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(pointer, [id::SEEK_HEAD]);
    let mut listed: Vec<Id> = (layout.seek_heads[1].entries.iter())
        .map(|(id, _)| *id)
        .collect();
    listed.sort();
    let mut every = [id::INFO, id::TRACKS, id::ATTACHMENTS];
    every.sort();
    assert_eq!(listed, every);
}

#[test]
fn a_seek_head_the_edit_writes_drops_its_stale_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut segment = segment_of(
        &[id::INFO, id::TRACKS],
        40,
        vec![info("A"), tracks(), clusters()],
    );
    // the entry of Tracks becomes one that names Tags where none is
    let Element::Master(_, seeks) = &mut segment[0] else {
        unreachable!("the SeekHead is a master");
    };
    seeks.pop();
    seeks.push(Element::Master(
        id::SEEK,
        vec![
            Element::Data(id::SEEK_ID, id::TAGS.to_be_bytes().to_vec()),
            Element::Data(id::SEEK_POSITION, 7u64.to_be_bytes().to_vec()),
        ],
    ));
    let path = written(dir.path(), &matroska(segment));

    let identity = edited(&path, &titled("A longer title"));
    assert_eq!(identity.title.as_deref(), Some("A longer title"));
    let listed: Vec<Id> = (layout_of(&path).seek_heads[0].entries.iter())
        .map(|(id, _)| *id)
        .collect();
    assert!(!listed.contains(&id::TAGS), "{listed:x?}");
}
