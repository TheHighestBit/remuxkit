//! The comments of an Opus or a Vorbis comment header, as the Vorbis I
//! specification (5.2.1) and RFC 7845 (5.2) lay them out

use super::ogg_comments::{Comment, comments_of_header};

/// The body of a comment header after its start: the vendor string and
/// each comment, each behind its length in 32 bits little-endian
fn comment_body(comments: &[&[u8]]) -> Vec<u8> {
    let vendor = b"a vendor";
    let mut body = (vendor.len() as u32).to_le_bytes().to_vec();
    body.extend(vendor);
    body.extend((comments.len() as u32).to_le_bytes());
    for comment in comments {
        body.extend((comment.len() as u32).to_le_bytes());
        body.extend(*comment);
    }
    body
}

/// An Opus stream's OpusTags packet of `comments` (RFC 7845, 5.2)
pub(super) fn opus_tags(comments: &[&[u8]]) -> Vec<u8> {
    [b"OpusTags".as_slice(), &comment_body(comments)].concat()
}

/// A Vorbis stream's comment header of `comments`, with its framing bit
/// (the Vorbis I specification, 5.2.1)
fn vorbis_comment_header(comments: &[&[u8]]) -> Vec<u8> {
    [b"\x03vorbis".as_slice(), &comment_body(comments), &[1]].concat()
}

fn comment(name: &str, value: &[u8]) -> Comment {
    Comment {
        name: name.as_bytes().to_vec(),
        value: value.to_vec(),
    }
}

/// A comment is a name, `=` and a value. The value runs to the comment's
/// end, an `=`, a line end and characters that are not Latin among it
#[test]
fn the_comments_of_an_opus_or_vorbis_header_are_read_in_their_order() {
    let comments: [&[u8]; 3] = [
        b"ARTIST=one",
        b"COMMENT=a=b\nline two",
        "TITLE=Испытание".as_bytes(),
    ];
    let expected = vec![
        comment("ARTIST", b"one"),
        comment("COMMENT", b"a=b\nline two"),
        comment("TITLE", "Испытание".as_bytes()),
    ];

    assert_eq!(
        comments_of_header(&opus_tags(&comments)),
        Some(expected.clone())
    );
    assert_eq!(
        comments_of_header(&vorbis_comment_header(&comments)),
        Some(expected)
    );
}

/// The Vorbis I specification has a field name end at `=`. A comment
/// without one names no field, and mkvmerge leaves it out
#[test]
fn a_comment_without_a_name_is_left_out() {
    let header = opus_tags(&[b"no field here", b"GENRE=a genre"]);

    assert_eq!(
        comments_of_header(&header),
        Some(vec![comment("GENRE", b"a genre")])
    );
}

/// A header whose lengths run past its end, and a packet that is no
/// comment header, do not read
#[test]
fn a_header_cut_short_or_of_another_kind_does_not_read() {
    let header = opus_tags(&[b"ARTIST=one", b"ALBUM=two"]);

    assert_eq!(comments_of_header(&header[..header.len() - 1]), None);
    assert_eq!(comments_of_header(&header[..10]), None);
    assert_eq!(comments_of_header(b"OpusHead\x01\x02"), None);
}

/// mkvmerge reads a comment's field as its name ahead of a `-`, in
/// capitals, without spaces (`src/common/tags/vorbis.cpp`)
#[test]
fn a_comments_field_is_its_name_in_capitals_ahead_of_a_dash() {
    assert_eq!(comment("Album Artist-eng", b"").field(), "ALBUMARTIST");
    assert_eq!(comment("date", b"").field(), "DATE");
    assert_eq!(
        comment("REPLAYGAIN_TRACK_GAIN", b"").field(),
        "REPLAYGAIN_TRACK_GAIN"
    );
}
