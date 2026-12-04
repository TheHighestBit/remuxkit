//! Which Tag of a track takes the statistics the muxer counts of it

use std::io::Cursor;
use std::num::NonZeroU64;
use std::time::{Duration, UNIX_EPOCH};

use super::oracle::Document;
use muxkit::testing::{Element, tag, track_entry};
use muxkit::{Head, Muxer, MuxerOptions, Packet, Tags, TimestampScale, TrackEntry};

const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const TARGET_TYPE_VALUE: u32 = 0x68CA;
const TARGET_TYPE: u32 = 0x63CA;
const TAG_TRACK_UID: u32 = 0x63C5;

/// The UID of the track of each case
const UID: u64 = 11;

fn options() -> MuxerOptions {
    let mut options = MuxerOptions::new("an app 1.0");
    options.date = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    options.segment_uuid = Some([7; 16]);
    options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(1_000_000).unwrap());
    options
}

fn sound() -> TrackEntry {
    let fields = vec![
        Element::uint(TRACK_TYPE, 2),
        Element::Data(CODEC_ID, b"A_OPUS".to_vec()),
    ];

    TrackEntry::from_source(&track_entry(1, UID, fields).data()).unwrap()
}

/// The file the muxer writes of one block of a track whose Tags are `tags`
fn muxed_with(tags: &[Element]) -> Vec<u8> {
    let mut head = Head::new(options());
    let track = head.add_track(sound()).unwrap();
    let data: Vec<u8> = tags.iter().flat_map(Element::bytes).collect();
    head.add_tags(&Tags::from_source(&data).unwrap());
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let mut packet = Packet::new(Duration::ZERO, b"a frame");
    packet.keyframe = true;
    muxer.write(track, &packet).unwrap();

    muxer.finish().unwrap().output.into_inner()
}

/// Each Tag of the file: its TargetType, and the TagName of each of its
/// SimpleTags
fn tags_of(file: &[u8]) -> Vec<(Option<String>, Vec<String>)> {
    let document = Document::read(file);
    assert!(document.violations.is_empty(), "{:?}", document.violations);
    let tags = document.first("Tags").expect("the file's Tags");

    tags.all("Tag")
        .map(|tag| {
            let targets = tag.child("Targets").expect("the Tag's Targets");
            let names = tag.all("SimpleTag");
            let names = names.filter_map(|simple| simple.text_of("TagName", file));
            (targets.text_of("TargetType", file), names.collect())
        })
        .collect()
}

/// RFC 9559, 5.1.8.1.1.2, has a TargetType say what a Tag's level is
/// called, as an ALBUM. The statistics describe a track. The muxer writes
/// them into the Tag of level 50 that names the track alone and states no
/// TargetType, and into a new Tag where there is none. That is mkvmerge's
/// choice (`src/common/track_statistics.cpp`), which the standard leaves
/// open. A Tag of the album keeps its own SimpleTags alone
#[test]
fn a_tag_that_states_a_target_type_takes_no_statistics() {
    let album = tag(
        vec![
            Element::Data(TARGET_TYPE, b"ALBUM".to_vec()),
            Element::uint(TAG_TRACK_UID, UID),
        ],
        &[("ARTIST", "an artist")],
    );
    let of_track = tag(
        vec![
            Element::uint(TARGET_TYPE_VALUE, 50),
            Element::uint(TAG_TRACK_UID, UID),
        ],
        &[("COMMENT", "of the track")],
    );
    let statistics = [
        "BPS",
        "DURATION",
        "NUMBER_OF_FRAMES",
        "NUMBER_OF_BYTES",
        "_STATISTICS_WRITING_APP",
        "_STATISTICS_WRITING_DATE_UTC",
        "_STATISTICS_TAGS",
    ]
    .map(str::to_owned);

    let file = muxed_with(std::slice::from_ref(&album));
    let tags = tags_of(&file);
    assert_eq!(tags.len(), 2, "{tags:?}");
    assert_eq!(
        tags[0],
        (Some("ALBUM".to_owned()), vec!["ARTIST".to_owned()])
    );
    assert_eq!(tags[1], (None, statistics.to_vec()));

    let file = muxed_with(&[album, of_track]);
    let tags = tags_of(&file);
    assert_eq!(tags.len(), 2, "{tags:?}");
    assert_eq!(
        tags[0],
        (Some("ALBUM".to_owned()), vec!["ARTIST".to_owned()])
    );
    let with_comment = [["COMMENT".to_owned()].as_slice(), &statistics].concat();
    assert_eq!(tags[1], (None, with_comment));
}
