//! The tags and the name mkvmerge writes of an Opus or a Vorbis stream's
//! comments, as `src/common/tags/vorbis.cpp` maps them and as mkvmerge v100
//! wrote them [measured]

use muxkit::ebml::{children, read_uint};
use muxkit::id;

use super::ogg_tags::{name_of_comments, tags_of_comments};
use crate::probe::Comment;

/// The track's UID the tags name
const UID: u64 = 77;

fn comment(name: &str, value: &str) -> Comment {
    Comment {
        name: name.as_bytes().to_vec(),
        value: value.as_bytes().to_vec(),
    }
}

/// A Tag as the test reads it: its TargetTypeValue, its TargetType, its
/// TagTrackUIDs, and the name and the value of each SimpleTag
#[derive(Debug, PartialEq)]
struct ReadTag {
    level: Option<u64>,
    target_type: Option<String>,
    tracks: Vec<u64>,
    simple: Vec<(String, String)>,
}

fn text(data: &[u8]) -> String {
    String::from_utf8(data.to_vec()).unwrap()
}

fn read_tags(data: &[u8]) -> Vec<ReadTag> {
    let mut tags = Vec::new();
    for tag in children(data).unwrap() {
        assert_eq!(tag.header.id, id::TAG);
        let mut read = ReadTag {
            level: None,
            target_type: None,
            tracks: Vec::new(),
            simple: Vec::new(),
        };
        for field in children(tag.data).unwrap() {
            match field.header.id {
                id::TARGETS => {
                    for target in children(field.data).unwrap() {
                        match target.header.id {
                            id::TARGET_TYPE_VALUE => {
                                read.level = Some(read_uint(target.data).unwrap());
                            }
                            id::TARGET_TYPE => read.target_type = Some(text(target.data)),
                            id::TAG_TRACK_UID => read.tracks.push(read_uint(target.data).unwrap()),
                            other => panic!("a target {other:#x}"),
                        }
                    }
                }
                id::SIMPLE_TAG => {
                    let parts = children(field.data).unwrap();
                    let ids: Vec<id::Id> = parts.iter().map(|part| part.header.id).collect();
                    // mkvmerge writes a TagName and a TagString alone
                    assert_eq!(ids, [id::TAG_NAME, id::TAG_STRING]);
                    read.simple.push((text(parts[0].data), text(parts[1].data)));
                }
                other => panic!("a field {other:#x}"),
            }
        }
        tags.push(read);
    }

    tags
}

fn said(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

/// mkvmerge writes each comment it knows as a SimpleTag, in the order of
/// the comments, under its own name: DATE as DATE_RECORDED, TRACKNUMBER as
/// PART_NUMBER. ALBUMARTIST, DISCNUMBER and the album's ReplayGain describe
/// the album. A comment it does not know is left out, and TITLE, LANGUAGE
/// and METADATA_BLOCK_PICTURE give no tag. The track's Tag states level 30
/// and TRACK. The album's states ALBUM, at the default level of 50. Values
/// of more than one line and of other scripts stay as they are
#[test]
fn the_comments_mkvmerge_knows_are_tags_of_the_track_and_of_the_album() {
    let comments = [
        comment("ENCODER", "an encoder"),
        comment("artist", "Испытание テスト"),
        comment("TITLE", "a title"),
        comment("DATE", "2001"),
        comment("ALBUMARTIST", "the album's artist"),
        comment("DESCRIPTION", "line one\nline two"),
        comment("MYKEY", "whatever"),
        comment("LANGUAGE", "ger"),
        comment("TRACKNUMBER", "3"),
        comment("REPLAYGAIN_ALBUM_GAIN", "-1.5 dB"),
        comment("METADATA_BLOCK_PICTURE", "AAAA"),
        comment("Discnumber", "2"),
    ];

    let tags = tags_of_comments(&comments, UID).unwrap();

    let expected = [
        ReadTag {
            level: Some(30),
            target_type: Some("TRACK".to_owned()),
            tracks: vec![UID],
            simple: vec![
                said("ENCODER", "an encoder"),
                said("ARTIST", "Испытание テスト"),
                said("DATE_RECORDED", "2001"),
                said("DESCRIPTION", "line one\nline two"),
                said("PART_NUMBER", "3"),
            ],
        },
        ReadTag {
            level: None,
            target_type: Some("ALBUM".to_owned()),
            tracks: vec![UID],
            simple: vec![
                said("ARTIST", "the album's artist"),
                said("REPLAYGAIN_GAIN", "-1.5 dB"),
                said("PART_NUMBER", "2"),
            ],
        },
    ];
    assert_eq!(read_tags(tags.data()), expected);
}

/// Comments of the album alone give the album's Tag alone. Comments that
/// mkvmerge writes as no tag give no Tags
#[test]
fn comments_of_one_kind_give_one_tag_and_unknown_ones_none() {
    let album = tags_of_comments(&[comment("ALBUMARTIST", "someone")], UID).unwrap();
    let read = read_tags(album.data());
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].target_type.as_deref(), Some("ALBUM"));

    let unknown = [comment("TITLE", "a title"), comment("MYKEY", "whatever")];
    assert!(tags_of_comments(&unknown, UID).is_none());
}

/// mkvmerge names the track by the last TITLE comment. A stream without one
/// gives no name
#[test]
fn the_name_is_the_last_title_comment() {
    let comments = [
        comment("TITLE", "first"),
        comment("ARTIST", "someone"),
        comment("title", "second"),
    ];

    assert_eq!(name_of_comments(&comments).as_deref(), Some("second"));
    assert_eq!(name_of_comments(&comments[1..2]), None);
}
