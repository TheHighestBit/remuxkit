use muxkit::ebml::{write_element, write_uint};
use muxkit::{Tags, id};

use crate::probe::Comment;

/// The comment mkvmerge writes as a track's name
const TITLE: &str = "TITLE";

/// The TargetTypeValue of a track's tags (RFC 9559, 5.1.8.1.1.1). An
/// album's, 50, is the element's default, and mkvmerge leaves it out
const TRACK_TARGET_TYPE_VALUE: u64 = 30;

/// Which tag mkvmerge writes of a comment: its name, and whether it
/// describes the album, where it describes the track otherwise
/// (`src/common/tags/vorbis.cpp`)
struct TagOfComment {
    comment: &'static str,
    tag: &'static str,
    album: bool,
}

/// A tag of the track that a comment of the same name gives
const fn of_track(comment: &'static str) -> TagOfComment {
    TagOfComment {
        comment,
        tag: comment,
        album: false,
    }
}

/// The comments mkvmerge writes as tags. It leaves out every other comment
/// but TITLE, LANGUAGE and METADATA_BLOCK_PICTURE, which it writes as the
/// track's name, its language and an attachment
const TAGS_OF_COMMENTS: [TagOfComment; 27] = [
    of_track("ALBUM"),
    of_track("COPYRIGHT"),
    TagOfComment {
        comment: "DATE",
        tag: "DATE_RECORDED",
        album: false,
    },
    of_track("DESCRIPTION"),
    of_track("GENRE"),
    of_track("ISRC"),
    of_track("LICENSE"),
    TagOfComment {
        comment: "LOCATION",
        tag: "RECORDING_LOCATION",
        album: false,
    },
    TagOfComment {
        comment: "ORGANIZATION",
        tag: "LABEL",
        album: false,
    },
    TagOfComment {
        comment: "PERFORMER",
        tag: "LEAD_PERFORMER",
        album: false,
    },
    TagOfComment {
        comment: "TRACKNUMBER",
        tag: "PART_NUMBER",
        album: false,
    },
    of_track("ACTOR"),
    TagOfComment {
        comment: "ALBUMARTIST",
        tag: "ARTIST",
        album: true,
    },
    of_track("ARTIST"),
    of_track("COMMENT"),
    of_track("COMPOSER"),
    of_track("DIRECTOR"),
    TagOfComment {
        comment: "DISCNUMBER",
        tag: "PART_NUMBER",
        album: true,
    },
    of_track("ENCODED_BY"),
    of_track("ENCODED_USING"),
    of_track("ENCODER"),
    of_track("ENCODER_OPTIONS"),
    of_track("PRODUCER"),
    TagOfComment {
        comment: "REPLAYGAIN_ALBUM_GAIN",
        tag: "REPLAYGAIN_GAIN",
        album: true,
    },
    TagOfComment {
        comment: "REPLAYGAIN_ALBUM_PEAK",
        tag: "REPLAYGAIN_PEAK",
        album: true,
    },
    TagOfComment {
        comment: "REPLAYGAIN_TRACK_GAIN",
        tag: "REPLAYGAIN_GAIN",
        album: false,
    },
    TagOfComment {
        comment: "REPLAYGAIN_TRACK_PEAK",
        tag: "REPLAYGAIN_PEAK",
        album: false,
    },
];

/// The name mkvmerge gives the track of `comments`: the value of the last
/// TITLE comment. ffmpeg joins the values of each TITLE comment with `;`
/// (`libavformat/oggparsevorbis.c`)
pub(super) fn name_of_comments(comments: &[Comment]) -> Option<String> {
    let mut titles = comments.iter().filter(|comment| comment.field() == TITLE);
    let title = titles.next_back()?;

    Some(String::from_utf8_lossy(&title.value).into_owned())
}

/// A SimpleTag of `name` and `value`, as mkvmerge writes it: a TagName and a
/// TagString alone
fn write_simple_tag(out: &mut Vec<u8>, name: &str, value: &[u8]) {
    let mut fields = Vec::new();
    write_element(&mut fields, id::TAG_NAME, name.as_bytes());
    write_element(&mut fields, id::TAG_STRING, value);
    write_element(out, id::SIMPLE_TAG, &fields);
}

/// The Tags mkvmerge writes of `comments`, the comments of the track whose
/// TrackUID is `uid`. Each comment mkvmerge knows is a SimpleTag of the
/// track's Tag or of the album's, in the order of the comments. The
/// track's Tag comes first. `None` where no comment gives a tag
pub(super) fn tags_of_comments(comments: &[Comment], uid: u64) -> Option<Tags> {
    let mut of_track = Vec::new();
    let mut of_album = Vec::new();
    for comment in comments {
        let field = comment.field();
        let Some(known) = TAGS_OF_COMMENTS.iter().find(|known| known.comment == field) else {
            continue;
        };
        let simple_tags = match known.album {
            true => &mut of_album,
            false => &mut of_track,
        };
        write_simple_tag(simple_tags, known.tag, &comment.value);
    }

    let mut tags = Vec::new();
    for (simple_tags, album) in [(of_track, false), (of_album, true)] {
        if simple_tags.is_empty() {
            continue;
        }

        let mut targets = Vec::new();
        match album {
            true => write_element(&mut targets, id::TARGET_TYPE, b"ALBUM"),
            false => {
                write_uint(&mut targets, id::TARGET_TYPE_VALUE, TRACK_TARGET_TYPE_VALUE);
                write_element(&mut targets, id::TARGET_TYPE, b"TRACK");
            }
        }
        write_uint(&mut targets, id::TAG_TRACK_UID, uid);
        let mut tag = Vec::new();
        write_element(&mut tag, id::TARGETS, &targets);
        tag.extend(simple_tags);
        write_element(&mut tags, id::TAG, &tag);
    }

    (!tags.is_empty())
        .then(|| Tags::from_source(&tags).ok())
        .flatten()
}
