use std::path::Path;

use super::super::id;
use super::super::{AddedAttachment, check_edited_positions, identify};
use super::test_files::{
    TITLE_NO_FRONT_ROOM_HOLDS, attachments, chapters, clusters, deleted, edited, info, layout_of,
    listed_file, segment_of, text, titled, top_level, tracks, void, written,
};
use super::{AttachmentChanges, InPlaceEdits, edit_in_place};
use crate::matroska::test_media_type;
use crate::testing::{Element, cluster, cue_point, ebml_header, matroska, seek_head, simple_block};

#[test]
fn a_longer_title_moves_info_into_the_end_of_the_seek_heads_void() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );
    let len = std::fs::metadata(&path).unwrap().len();

    let identity = edited(&path, &titled("A longer title"));
    assert_eq!(identity.title.as_deref(), Some("A longer title"));
    assert_eq!(identity.tracks.len(), 2);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len, "nothing grew");
    // the SeekHead keeps the start of its Void, the old Info is a Void
    assert_eq!(
        top_level(&path),
        [
            id::SEEK_HEAD,
            id::VOID,
            id::INFO,
            id::VOID,
            id::TRACKS,
            id::CLUSTER
        ]
    );
}

#[test]
fn an_element_no_void_holds_goes_to_the_end_of_the_segment() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );
    let len = std::fs::metadata(&path).unwrap().len();

    let title = TITLE_NO_FRONT_ROOM_HOLDS;
    let identity = edited(&path, &titled(title));
    assert_eq!(identity.title.as_deref(), Some(title));
    assert!(
        std::fs::metadata(&path).unwrap().len() > len,
        "Info goes past the end"
    );
    // the Void after the SeekHead merges with the old Info
    assert_eq!(
        top_level(&path),
        [id::SEEK_HEAD, id::VOID, id::TRACKS, id::CLUSTER, id::INFO]
    );
}

#[test]
fn elements_that_fill_a_void_cover_its_header_with_their_own() {
    let dir = tempfile::tempdir().unwrap();
    // Info of title "ABCD" takes 19 bytes. A Void of 20 holds it from its
    // start alone, its size field widened by the byte left
    let segment = segment_of(
        &[id::INFO, id::TRACKS],
        0,
        vec![info("A"), void(20), tracks(), clusters()],
    );
    let path = written(dir.path(), &matroska(segment));

    let identity = edited(&path, &titled("ABCD"));
    assert_eq!(identity.title.as_deref(), Some("ABCD"));
    let info = layout_of(&path).first(id::INFO).unwrap();
    assert_eq!(info.header.size_length, 2);
    assert_eq!(
        top_level(&path),
        [id::SEEK_HEAD, id::VOID, id::INFO, id::TRACKS, id::CLUSTER]
    );
}

#[test]
fn bytes_like_a_void_in_a_frame_are_never_written_into() {
    let dir = tempfile::tempdir().unwrap();
    // an unknown ID of 4 bytes, then a Void of 90 bytes up to the file's end
    let mut frame = vec![0x1A, 0xBC, 0xDE, 0xF0, 0x82, 0x01, 0x02, 0xEC, 0xD8];
    frame.extend([0x5A; 88]);
    // a reader of the file's end steps into a cluster of unknown size
    let last = Element::Unsized(
        id::CLUSTER,
        vec![Element::uint(id::TIMESTAMP, 10), simple_block(1, 0, &frame)],
    );
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters(), last]),
    );
    // an Attachments of 53 bytes, which the Void would hold
    let added = dir.path().join("a.bin");
    std::fs::write(&added, [7]).unwrap();
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: added,
                name: "a".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    assert_eq!(identity.attachments.len(), 1);
    let bytes = std::fs::read(&path).unwrap();
    let kept = bytes.windows(frame.len()).any(|w| w == frame);
    assert!(kept, "the frame's bytes stay as they were");
}

#[test]
fn a_void_over_other_elements_is_not_taken() {
    // a malformed Void whose size covers the Attachments and Chapters after
    // it, which the SeekHead lists
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8], u64); 1] = [("a.ttf", b"aaaa", 61)];
    let wide_void = Element::Wide(id::VOID, vec![Element::Data(id::VOID, vec![0; 60])]);
    let elements = vec![
        info("A"),
        tracks(),
        wide_void,
        attachments(&files),
        chapters(),
        clusters(),
    ];
    let mut bytes = listed_file(elements);
    let path = written(dir.path(), &bytes);
    let layout = layout_of(&path);
    let void = (layout.elements.iter())
        .find(|e| e.header.id == id::VOID && e.header.size_length == 8)
        .unwrap();
    let chapters = layout.first(id::CHAPTERS).unwrap();
    let swollen =
        chapters.at + chapters.header.len() as u64 + chapters.header.size.unwrap() - void.data_at();
    bytes[void.at as usize + 1..void.data_at() as usize]
        .copy_from_slice(&(swollen | 1 << 56).to_be_bytes());
    std::fs::write(&path, &bytes).unwrap();

    let title = "a title as long as the swollen Void would hold";
    edit_in_place(&path, &titled(title), test_media_type, &mut |_| {}).unwrap();
    let identity = identify(&path).unwrap();
    assert_eq!(identity.title.as_deref(), Some(title));
    assert_eq!(identity.attachments.len(), 1);
    let after = std::fs::read(&path).unwrap();
    let span = chapters.at as usize..(void.at + 9 + swollen) as usize;
    assert_eq!(
        after[span.clone()],
        bytes[span],
        "the Attachments and Chapters stay"
    );
}

#[test]
fn voids_past_the_clusters_take_the_attachments_again() {
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8], u64); 1] = [("a.ttf", b"aaaa", 61)];
    let listed = [id::INFO, id::TRACKS, id::CUES, id::ATTACHMENTS];
    let cluster_at = seek_head(&[(0, 0); 4]).bytes().len() + 40;
    let cluster_at = cluster_at + info("A").bytes().len() + tracks().bytes().len();
    let cues = Element::Master(id::CUES, vec![cue_point(0, 1, cluster_at as u64, None)]);
    let elements = vec![info("A"), tracks(), clusters(), cues, attachments(&files)];
    let source = matroska(segment_of(&listed, 40, elements));
    let path = written(dir.path(), &source);
    let big = dir.path().join("big.bin");
    std::fs::write(&big, [9; 3000]).unwrap();
    let add = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: big,
                name: "big.bin".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    };

    // an added file takes a random UID, so the file grows by a byte more or
    // less each time
    for round in 0..3 {
        edited(&path, &add);
        let uid = identify(&path).unwrap().attachments[1].uid.unwrap();
        let delete = InPlaceEdits {
            attachments: Some(AttachmentChanges {
                deleted: vec![deleted(2, uid)],
                added: Vec::new(),
            }),
            ..InPlaceEdits::default()
        };
        let identity = edited(&path, &delete);
        assert_eq!(identity.attachments.len(), 1);
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            len,
            source.len() as u64,
            "round {round}: back to its length"
        );
    }
}

/// A file whose last cue names `stale` bytes into its last cluster, the
/// cluster's own position when 0. The cluster's frame starts with bytes
/// that read as two Voids
fn stale_cue_file(stale: u64) -> Vec<u8> {
    let mut frame = vec![0xEC, 0xC0];
    frame.extend([0x5A; 64]);
    frame.extend([0xEC, 0x80]);
    frame.extend([0x11; 40]);
    let first = cluster(0, vec![simple_block(1, 0, b"one")]);
    let last = cluster(10, vec![simple_block(1, 0, &frame)]);
    let listed = [id::INFO, id::TRACKS, id::CUES];
    let first_at = seek_head(&[(0, 0); 3]).bytes().len() + 40;
    let first_at = (first_at + info("A").bytes().len() + tracks().bytes().len()) as u64;
    let last_at = first_at + first.bytes().len() as u64;
    let cues = Element::Master(
        id::CUES,
        vec![
            cue_point(0, 1, first_at, None),
            cue_point(10, 1, last_at + stale, None),
        ],
    );
    matroska(segment_of(
        &listed,
        40,
        vec![info("A"), tracks(), first, last, cues],
    ))
}

#[test]
fn a_cue_that_names_no_cluster_never_leads_an_edit_into_a_frame() {
    let dir = tempfile::tempdir().unwrap();
    // where the frame's Voids start, past the last cluster's start
    let file = stale_cue_file(0);
    let frame_at = file.windows(2).position(|w| w == [0xEC, 0xC0]).unwrap();
    let last_at = file
        .windows(4)
        .rposition(|w| w == [0x1F, 0x43, 0xB6, 0x75])
        .unwrap();
    let source = stale_cue_file((frame_at - last_at) as u64);
    let frame = source[frame_at..frame_at + 108].to_vec();
    let path = written(dir.path(), &source);

    // an Info of 45 bytes, which the first of the frame's Voids would hold
    let title = "a title of thirty characters..";
    edit_in_place(&path, &titled(title), test_media_type, &mut |_| {}).unwrap();
    assert_eq!(identify(&path).unwrap().title.as_deref(), Some(title));
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        bytes[frame_at..frame_at + 108],
        frame[..],
        "the frame stays"
    );
    let stop = std::sync::atomic::AtomicBool::new(false);
    let checked = check_edited_positions(&path, &titled(title).written_ids(), &stop);
    assert!(checked.is_ok(), "{checked:?}");
}

/// A file whose second cluster has the ID of Chapters the SeekHead lists.
/// Its size runs to the first of two Voids in the frame of the third
/// cluster. The cue of the third cluster names `third_cue` in the Segment's
/// data, the cluster's own position when `None`. With `fourth`, a fourth
/// cluster and its cue follow
fn wrong_size_chapters_file(third_cue: Option<u64>, fourth: bool) -> Vec<u8> {
    let mut frame = vec![0xEC, 0xC0];
    frame.extend([0x5A; 64]);
    frame.extend([0xEC, 0x80]);
    frame.extend([0x11; 40]);
    let mut elements = vec![
        info("A"),
        tracks(),
        cluster(0, vec![simple_block(1, 0, b"one")]),
        cluster(5, vec![simple_block(1, 0, b"two")]),
        cluster(10, vec![simple_block(1, 0, &frame)]),
    ];
    if fourth {
        elements.push(cluster(15, vec![simple_block(1, 0, b"four")]));
    }

    let mut at = (seek_head(&[(0, 0); 4]).bytes().len() + 40) as u64;
    let mut positions = Vec::new();
    for element in &elements {
        positions.push(at);
        at += element.bytes().len() as u64;
    }

    let mut points = vec![
        cue_point(0, 1, positions[2], None),
        cue_point(10, 1, third_cue.unwrap_or(positions[4]), None),
    ];
    if fourth {
        points.push(cue_point(15, 1, positions[5], None));
    }

    let listed = [
        (id::INFO, positions[0]),
        (id::TRACKS, positions[1]),
        (id::CHAPTERS, positions[3]),
        (id::CUES, at),
    ];
    let mut segment = vec![seek_head(&listed), void(40)];
    segment.extend(elements);
    segment.push(Element::Master(id::CUES, points));
    let mut bytes = matroska(segment);
    let chapters_at = (segment_data() + positions[3]) as usize;
    let frame_at = frame_voids_at(&bytes);
    bytes[chapters_at..chapters_at + 4].copy_from_slice(&id::CHAPTERS.to_be_bytes());
    bytes[chapters_at + 4] = 0x80 | (frame_at - chapters_at - 5) as u8;
    bytes
}

/// Where the data of a Segment `matroska` writes starts. Its header takes
/// 12 bytes
fn segment_data() -> u64 {
    (ebml_header("matroska", 4, 8).bytes().len() + 12) as u64
}

/// Where the first of the two Voids in the frame of the third cluster of
/// `wrong_size_chapters_file` starts
fn frame_voids_at(bytes: &[u8]) -> usize {
    bytes.windows(2).position(|w| w == [0xEC, 0xC0]).unwrap()
}

/// An edit that adds an Attachments of 53 bytes. The first of the frame's
/// Voids would hold it
fn one_byte_attached(dir: &Path) -> InPlaceEdits {
    let added = dir.join("a.bin");
    std::fs::write(&added, [7]).unwrap();
    InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: added,
                name: "a".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    }
}

#[test]
fn a_listed_element_whose_size_runs_into_a_cluster_opens_no_room() {
    let dir = tempfile::tempdir().unwrap();
    let source = wrong_size_chapters_file(None, false);
    let path = written(dir.path(), &source);

    edit_in_place(
        &path,
        &one_byte_attached(dir.path()),
        test_media_type,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(identify(&path).unwrap().attachments.len(), 1);
    let after = std::fs::read(&path).unwrap();
    let frame_at = frame_voids_at(&source);
    assert_eq!(
        after[frame_at..frame_at + 108],
        source[frame_at..frame_at + 108],
        "the frame stays"
    );
}

#[test]
fn a_cue_on_the_end_of_a_wrong_size_element_opens_no_room() {
    let dir = tempfile::tempdir().unwrap();
    let frame_at = frame_voids_at(&wrong_size_chapters_file(None, false));
    let on_chapters_end = Some(frame_at as u64 - segment_data());
    // the moved cue is the last, then the one before the last
    for fourth in [false, true] {
        let source = wrong_size_chapters_file(on_chapters_end, fourth);
        let path = written(dir.path(), &source);

        edit_in_place(
            &path,
            &one_byte_attached(dir.path()),
            test_media_type,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(identify(&path).unwrap().attachments.len(), 1);
        let after = std::fs::read(&path).unwrap();
        assert_eq!(
            after[frame_at..frame_at + 108],
            source[frame_at..frame_at + 108],
            "the frame stays, with a fourth cluster: {fourth}"
        );
    }
}

#[test]
fn an_element_only_the_search_found_is_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let clip = matroska(vec![info("Clip"), tracks(), clusters()]);
    // an Attachments no SeekHead lists, past the end of the search of the
    // file's end, its last bytes the clip's
    let file = |name: &str, data: &[u8], uid| {
        Element::Master(
            id::ATTACHED_FILE,
            vec![
                text(id::FILE_NAME, name),
                text(id::FILE_MEDIA_TYPE, "application/octet-stream"),
                Element::uint(id::FILE_UID, uid),
                Element::Data(id::FILE_DATA, data.to_vec()),
            ],
        )
    };
    let unlisted = Element::Master(
        id::ATTACHMENTS,
        vec![
            file("a.bin", &[0; 6 << 20], 61),
            file("clip.mkv", &clip, 62),
        ],
    );
    let segment = segment_of(
        &[id::INFO, id::TRACKS],
        40,
        vec![info("A"), tracks(), clusters()],
    );
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    let elements = [segment, vec![unlisted]].concat();
    bytes.extend(Element::Unsized(id::SEGMENT, elements).bytes());
    let path = written(dir.path(), &bytes);
    let clip_at = bytes.len() - clip.len();

    let title = TITLE_NO_FRONT_ROOM_HOLDS;
    edit_in_place(&path, &titled(title), test_media_type, &mut |_| {}).unwrap();
    assert_eq!(identify(&path).unwrap().title.as_deref(), Some(title));
    let after = std::fs::read(&path).unwrap();
    assert_eq!(after[clip_at..bytes.len()], clip[..], "the clip stays");
}
