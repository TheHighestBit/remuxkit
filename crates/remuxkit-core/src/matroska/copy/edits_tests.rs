use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::tests::{
    ALL, clusters, copied, copied_with_an_encode, element, entry_fields, kept, kept_with_spliced,
    room, three_tracks, top_level, two_blocks, uid,
};
use super::*;
use crate::matroska::attachments::AddedAttachment;
use crate::matroska::ebml::uint_child;
use crate::matroska::tracks::EntryEdits;
use crate::matroska::{Language, TrackFlag};
use crate::testing::{
    Element, block_group, cluster, matroska, seek_head, simple_block, tag, track_entry,
};

/// The language an edit sets: its ISO 639-2 code and its BCP 47 tag
fn language(iso_639_2: &str, bcp47: &str) -> Language {
    Language {
        iso_639_2: iso_639_2.to_owned(),
        bcp47: bcp47.to_owned(),
    }
}

/// The source's attachments: a font with FileUID 5 and a picture with 6
fn attachments() -> Element {
    let file = |name: &str, media_type: &str, uid: u64| {
        Element::Master(
            id::ATTACHED_FILE,
            vec![
                Element::Data(id::FILE_NAME, name.as_bytes().to_vec()),
                Element::Data(id::FILE_MEDIA_TYPE, media_type.as_bytes().to_vec()),
                Element::uint(id::FILE_UID, uid),
                Element::Data(id::FILE_DATA, b"data".to_vec()),
            ],
        )
    };
    let files = vec![file("a.ttf", "font/ttf", 5), file("b.png", "image/png", 6)];
    Element::Master(id::ATTACHMENTS, files)
}

/// A Tag for each attachment of `attachments`
fn attachment_tags() -> Element {
    let on = |uid| vec![Element::uint(id::TAG_ATTACHMENT_UID, uid)];
    let tags = vec![tag(on(5), &[("TITLE", "a")]), tag(on(6), &[("TITLE", "b")])];
    Element::Master(id::TAGS, tags)
}

/// Info at 1 ms a tick, titled "Old", lasting 999 ticks
fn titled_info() -> Element {
    Element::Master(
        id::INFO,
        vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::TITLE, b"Old".to_vec()),
            Element::Data(id::DURATION, 999f64.to_be_bytes().to_vec()),
        ],
    )
}

/// The entry edits of output track `place`, from 1
fn entry_of(edits: &mut CopyEdits, place: usize) -> &mut EntryEdits {
    match &mut edits.tracks[place - 1] {
        OutputTrack::Kept(track) => &mut track.entry,
        OutputTrack::Spliced(track) => &mut track.entry,
    }
}

/// `edits` keeping the attachment with FileUID 6, and adding a PNG, an
/// OpenType font and a text file from `dir`
fn with_attachments(mut edits: CopyEdits, dir: &Path) -> CopyEdits {
    let files: [(&str, &[u8]); 3] = [
        (
            "cover.png",
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01",
        ),
        ("font.otf", b"OTTO"),
        ("notes.txt", b"notes"),
    ];
    let mut added = Vec::new();
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).unwrap();
        added.push(AddedAttachment {
            path: dir.join(name),
            name: name.to_owned(),
        });
    }

    edits.attachments = Some(AttachmentEdits {
        kept: vec![6],
        added,
    });
    edits
}

/// The FileName, FileMediaType and FileUID of each AttachedFile in
/// `attachments`, the data of an Attachments element
fn attached(attachments: &[u8]) -> Vec<(String, String, u64)> {
    let file = |fields: Vec<Child>| {
        let text = |field_id| {
            let field = fields.iter().find(|f| f.header.id == field_id).unwrap();
            String::from_utf8(field.data.to_vec()).unwrap()
        };
        let uid = uint_child(&fields, id::FILE_UID).unwrap().unwrap();
        (text(id::FILE_NAME), text(id::FILE_MEDIA_TYPE), uid)
    };

    attached_files(attachments).into_iter().map(file).collect()
}

/// The FileData of each AttachedFile in `attachments`
fn attached_data(attachments: &[u8]) -> Vec<Vec<u8>> {
    let data = |fields: Vec<Child>| {
        let field = fields.iter().find(|f| f.header.id == id::FILE_DATA);
        field.unwrap().data.to_vec()
    };

    attached_files(attachments).into_iter().map(data).collect()
}

/// The fields of each AttachedFile in `attachments`
fn attached_files(attachments: &[u8]) -> Vec<Vec<Child<'_>>> {
    let files = children(attachments).unwrap().into_iter();
    let files = files.filter(|c| c.header.id == id::ATTACHED_FILE);

    files.map(|file| children(file.data).unwrap()).collect()
}

/// The attachment UIDs the Tags of `file` name
fn tagged_attachments(file: &[u8]) -> Vec<u64> {
    let mut uids = Vec::new();
    for tag in children(&element(file, id::TAGS)).unwrap() {
        for field in children(tag.data).unwrap() {
            if field.header.id == id::TARGETS {
                let targets = children(field.data).unwrap();
                uids.extend(uint_child(&targets, id::TAG_ATTACHMENT_UID).unwrap());
            }
        }
    }
    uids
}

#[test]
fn each_entry_takes_its_flags_its_name_and_its_language() {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            track_entry(
                1,
                uid(1),
                vec![
                    Element::Data(id::NAME, b"Old".to_vec()),
                    Element::uint(id::FLAG_DEFAULT, 1),
                ],
            ),
            track_entry(
                2,
                uid(2),
                vec![Element::Data(id::LANGUAGE, b"eng".to_vec())],
            ),
            track_entry(3, uid(3), Vec::new()),
        ],
    );
    let mut elements = vec![titled_info(), room(), tracks];
    elements.extend(clusters());
    let mut edits = kept(&ALL, &[]);
    *entry_of(&mut edits, 1) = EntryEdits {
        flags: BTreeMap::from([(TrackFlag::Default, false), (TrackFlag::Forced, true)]),
        name: Edit::Clear,
        language: None,
    };
    *entry_of(&mut edits, 2) = EntryEdits {
        flags: BTreeMap::new(),
        name: Edit::Set("German".to_owned()),
        language: Some(language("ger", "de-AT")),
    };
    // FlagDefault is written at its default value too
    *entry_of(&mut edits, 3) = EntryEdits {
        flags: BTreeMap::from([(TrackFlag::Commentary, true), (TrackFlag::Default, true)]),
        ..EntryEdits::default()
    };

    let copied = copied(&matroska(elements), edits, |_| 0, |_| unreachable!()).unwrap();
    let tracks = element(&copied.bytes, id::TRACKS);
    let edited = |number| entry_fields(&tracks, number)[2..].to_vec();
    assert_eq!(
        edited(1),
        [(id::FLAG_DEFAULT, vec![0]), (id::FLAG_FORCED, vec![1])]
    );
    assert_eq!(
        edited(2),
        [
            (id::NAME, b"German".to_vec()),
            (id::LANGUAGE, b"ger".to_vec()),
            (id::LANGUAGE_BCP47, b"de-AT".to_vec()),
        ]
    );
    assert_eq!(
        edited(3),
        [(id::FLAG_DEFAULT, vec![1]), (id::FLAG_COMMENTARY, vec![1])]
    );

    // the newer flags and LanguageBCP47 are version 4 elements
    let ebml = Header::parse(&copied.bytes).unwrap();
    let head = children(&copied.bytes[ebml.len()..ebml.len() + ebml.size.unwrap() as usize]);
    let version = uint_child(&head.unwrap(), id::DOC_TYPE_VERSION).unwrap();
    assert_eq!(version, Some(4));
}

#[test]
fn the_title_is_set_and_the_duration_spans_the_kept_tracks() {
    let mut elements = vec![titled_info(), room(), three_tracks()];
    elements.extend(clusters());
    let input = matroska(elements);
    let info = |edits: CopyEdits| {
        let copied = copied(&input, edits, |_| 0, |_| unreachable!()).unwrap();
        let info = element(&copied.bytes, id::INFO);
        let fields = children(&info).unwrap();
        let data = |field_id| {
            let field = fields.iter().find(|f| f.header.id == field_id);
            field.map(|field| field.data.to_vec())
        };
        (data(id::TITLE), data(id::DURATION))
    };

    // track 1 ends at 160 ms, track 2 at 85 ms and track 3 at 0. A block
    // without a duration ends at its own time
    let titled = CopyEdits {
        title: Edit::Set("New".to_owned()),
        ..kept(&ALL, &[])
    };
    assert_eq!(
        info(titled),
        (Some(b"New".to_vec()), Some(160f64.to_be_bytes().to_vec()))
    );

    let without_video = CopyEdits {
        title: Edit::Clear,
        ..kept(&[2, 3], &[])
    };
    assert_eq!(
        info(without_video),
        (None, Some(85f64.to_be_bytes().to_vec()))
    );
}

#[test]
fn a_block_ends_by_its_block_duration_or_its_track_s_default_duration() {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            track_entry(
                1,
                uid(1),
                vec![Element::uint(id::DEFAULT_DURATION, 40_000_000)],
            ),
            track_entry(2, uid(2), Vec::new()),
            track_entry(3, uid(3), Vec::new()),
        ],
    );
    let duration = |ticks| vec![Element::uint(id::BLOCK_DURATION, ticks)];
    let mut elements = vec![titled_info(), room(), tracks];
    elements.extend(clusters());
    // a sparse subtitle, a timed one, and one whose duration overflows
    elements.extend([
        cluster(400, vec![block_group(3, 0, b"timed", duration(100))]),
        cluster(900, vec![simple_block(3, 0, b"late")]),
        cluster(950, vec![block_group(2, 0, b"huge", duration(1 << 60))]),
    ]);
    let input = matroska(elements);
    let duration_of = |order: &[u64]| {
        let copied = copied(&input, kept(order, &[]), |_| 0, |_| unreachable!()).unwrap();
        let info = element(&copied.bytes, id::INFO);
        let fields = children(&info).unwrap();
        let field = fields.iter().find(|f| f.header.id == id::DURATION).unwrap();
        f64::from_be_bytes(field.data.try_into().unwrap())
    };

    // the late subtitle ends at its own time, and the huge block is left
    // out
    assert_eq!(duration_of(&ALL), 900.0);
    // the video ends at 160 + 40 ms. The timed subtitle at 500
    assert_eq!(duration_of(&[1]), 200.0);
    assert_eq!(duration_of(&[1, 3]), 900.0);
}

#[test]
fn a_spliced_track_takes_the_edits_of_its_entry() {
    let mut elements = vec![titled_info(), room(), super::tests::described_tracks()];
    elements.extend(clusters());
    let mut edits = kept_with_spliced(&ALL, 2, true);
    *entry_of(&mut edits, 3) = EntryEdits {
        flags: BTreeMap::from([(TrackFlag::Default, true)]),
        name: Edit::Set("Commentary".to_owned()),
        language: Some(language("fre", "fr")),
    };

    let copied = copied_with_an_encode(&matroska(elements), edits, &two_blocks()).unwrap();
    let tracks = element(&copied.bytes, id::TRACKS);
    assert_eq!(
        entry_fields(&tracks, 3)[2..],
        [
            (id::FLAG_COMMENTARY, vec![1]),
            (id::FLAG_DEFAULT, vec![1]),
            (id::NAME, b"Commentary".to_vec()),
            (id::LANGUAGE, b"fre".to_vec()),
            (id::LANGUAGE_BCP47, b"fr".to_vec()),
            (id::CODEC_ID, b"A_AC3".to_vec()),
            (id::TRACK_TYPE, vec![2]),
        ]
    );
}

#[test]
fn added_attachments_go_before_the_kept_ones_after_tracks() {
    // the source's attachments before Tracks, and between Tracks and the
    // first cluster
    let before_tracks = vec![titled_info(), room(), attachments(), three_tracks()];
    let after_tracks = vec![titled_info(), room(), three_tracks(), room(), attachments()];
    for mut elements in [before_tracks, after_tracks] {
        elements.extend(clusters());
        elements.push(attachment_tags());
        let dir = tempfile::tempdir().unwrap();
        let edits = with_attachments(kept(&ALL, &[]), dir.path());

        let copied = copied(&matroska(elements), edits, |_| 0, |_| unreachable!()).unwrap();
        let files = attached(&element(&copied.bytes, id::ATTACHMENTS));
        let added: Vec<(&str, &str)> = (files.iter().take(3))
            .map(|(name, media_type, _)| (name.as_str(), media_type.as_str()))
            .collect();
        assert_eq!(
            added,
            [
                ("cover.png", "image/png"),
                ("font.otf", "font/otf"),
                ("notes.txt", "text/plain"),
            ]
        );
        assert_eq!(files[3], ("b.png".to_owned(), "image/png".to_owned(), 6));
        let uids: Vec<u64> = files.iter().map(|(.., uid)| *uid).collect();
        assert!(
            uids[..3].iter().all(|uid| *uid != 0 && *uid != 6),
            "{uids:?}"
        );

        let order = top_level(&copied.bytes);
        let tracks = order.iter().position(|id| *id == id::TRACKS).unwrap();
        assert_eq!(order[tracks + 1..tracks + 3], [id::VOID, id::ATTACHMENTS]);
        assert_eq!(order.iter().filter(|id| **id == id::ATTACHMENTS).count(), 1);
        assert_eq!(tagged_attachments(&copied.bytes), [6]);
    }
}

#[test]
fn attachments_after_the_clusters_are_found_before_the_copy_writes() {
    // with a SeekHead first, with one between Tracks and the first cluster,
    // and with none, where the end of the file is searched
    let layout = |listed: Option<u64>, second: bool| {
        let mut elements = Vec::new();
        if let (Some(position), false) = (listed, second) {
            elements.push(seek_head(&[(id::ATTACHMENTS, position)]));
        }
        elements.extend([titled_info(), room(), three_tracks()]);
        if let (Some(position), true) = (listed, second) {
            elements.push(seek_head(&[(id::ATTACHMENTS, position)]));
        }
        elements.extend(clusters());
        elements.extend([attachments(), attachment_tags()]);
        elements
    };
    let position = |second| {
        let first = layout(Some(0), second);
        let before = first.iter().take_while(|e| e.id() != id::ATTACHMENTS);
        before.map(|e| e.bytes().len() as u64).sum::<u64>()
    };
    let dir = tempfile::tempdir().unwrap();
    let inputs = [
        layout(Some(position(false)), false),
        layout(Some(position(true)), true),
        layout(None, false),
    ];
    for input in inputs {
        let edits = with_attachments(kept(&ALL, &[]), dir.path());
        let output = copied(&matroska(input), edits, |_| 0, |_| unreachable!()).unwrap();
        let attachments = element(&output.bytes, id::ATTACHMENTS);
        let files = attached(&attachments);
        assert_eq!(files.len(), 4);
        assert_eq!(files[3], ("b.png".to_owned(), "image/png".to_owned(), 6));
        assert_eq!(attached_data(&attachments)[3], b"data");
        assert_eq!(tagged_attachments(&output.bytes), [6]);
    }
}

#[test]
fn attachments_no_seek_head_lists_are_found_at_the_end_of_the_file() {
    let mut elements = vec![seek_head(&[]), titled_info(), room(), three_tracks()];
    elements.extend(clusters());
    elements.push(attachments());
    let dir = tempfile::tempdir().unwrap();
    let edits = with_attachments(kept(&ALL, &[]), dir.path());

    let output = copied(&matroska(elements), edits, |_| 0, |_| unreachable!()).unwrap();
    let files = attached(&element(&output.bytes, id::ATTACHMENTS));
    let names: Vec<&str> = files.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(names, ["cover.png", "font.otf", "notes.txt", "b.png"]);
    assert_eq!(output.warnings, Vec::<String>::new());
}

#[test]
fn the_attachments_wait_behind_a_cluster_ahead_of_tracks() {
    // the SeekHead lists Tracks after the first cluster
    let mut clusters = clusters();
    let first = clusters.remove(0);
    let front = [titled_info(), room(), first];
    let tracks_at = seek_head(&[(id::TRACKS, 0)]).bytes().len()
        + front.iter().map(|e| e.bytes().len()).sum::<usize>();
    let mut elements = vec![seek_head(&[(id::TRACKS, tracks_at as u64)])];
    elements.extend(front);
    elements.extend([three_tracks(), attachments()]);
    elements.extend(clusters);
    let dir = tempfile::tempdir().unwrap();
    // the frames of track 1 come back late, so the first cluster waits
    let edits = with_attachments(kept(&ALL, &[1]), dir.path());

    let output = copied(
        &matroska(elements),
        edits,
        |_| 5,
        |block| block.frame.to_vec(),
    )
    .unwrap();
    let files = attached(&element(&output.bytes, id::ATTACHMENTS));
    assert_eq!(files.len(), 4);
    let order = top_level(&output.bytes);
    let tracks = order.iter().position(|id| *id == id::TRACKS).unwrap();
    assert_eq!(order[tracks + 1..tracks + 3], [id::VOID, id::ATTACHMENTS]);
}

#[test]
fn the_attachments_keep_a_crc_32_over_the_files_they_stream() {
    let Element::Master(_, files) = attachments() else {
        unreachable!("the attachments are a master");
    };
    let mut elements = vec![titled_info(), room(), three_tracks()];
    elements.push(Element::Checked(id::ATTACHMENTS, files));
    elements.extend(clusters());
    let dir = tempfile::tempdir().unwrap();
    let edits = with_attachments(kept(&ALL, &[]), dir.path());

    let output = copied(&matroska(elements), edits, |_| 0, |_| unreachable!()).unwrap();
    let attachments = element(&output.bytes, id::ATTACHMENTS);
    let fields = children(&attachments).unwrap();
    assert_eq!(fields[0].header.id, id::CRC_32);
    let rest = &attachments[fields[0].bytes.len()..];
    assert_eq!(fields[0].data, crc32fast::hash(rest).to_le_bytes());
    assert_eq!(attached_data(&attachments)[1], b"OTTO");
}

#[test]
fn every_attachment_dropped_leaves_no_attachments() {
    let mut elements = vec![titled_info(), room(), three_tracks(), attachments()];
    elements.extend(clusters());
    elements.push(attachment_tags());
    let edits = CopyEdits {
        attachments: Some(AttachmentEdits::default()),
        ..kept(&ALL, &[])
    };

    let copied = copied(&matroska(elements), edits, |_| 0, |_| unreachable!()).unwrap();
    let order = top_level(&copied.bytes);
    assert!(!order.contains(&id::ATTACHMENTS));
    assert!(
        !order.contains(&id::TAGS),
        "both Tags named a dropped attachment"
    );
}
