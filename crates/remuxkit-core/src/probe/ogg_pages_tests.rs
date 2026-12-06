//! What the probe reads of an Ogg file's pages (RFC 3533) and of its
//! first stream's comments, on files written by hand

use std::path::{Path, PathBuf};

use super::OggFacts;
use super::ogg_comments_tests::opus_tags;
use super::ogg_pages::{first_packets_of_file, ogg_facts_of_file};
use crate::testing::{BEGINS_A_STREAM, ENDS_A_STREAM, ogg_page, ogg_page_laced};

/// An OpusHead of two channels, a pre-skip of 312 and an input rate of
/// 48 kHz (RFC 7845, 5.1)
const OPUS_HEAD: &[u8] = b"OpusHead\x01\x02\x38\x01\x80\xBB\x00\x00\x00\x00\x00";

/// A packet of 20 ms of CELT fullband (RFC 6716, 3.1)
const PACKET: &[u8] = &[0xFC, 1, 2, 3];

/// The pages of an Opus stream of serial `serial` whose comments are
/// `comments`, from sequence number 0: its two header pages, and `data`
/// pages of two packets each. The last of them ends the stream
fn opus_stream(serial: u32, comments: &[&[u8]], data: u32) -> Vec<Vec<u8>> {
    let mut pages = vec![
        ogg_page(BEGINS_A_STREAM, 0, serial, 0, &[OPUS_HEAD]),
        ogg_page(0, 0, serial, 1, &[&opus_tags(comments)]),
    ];
    for nth in 0..data {
        let flags = if nth + 1 == data { ENDS_A_STREAM } else { 0 };
        let granule = i64::from(nth + 1) * 1920;
        pages.push(ogg_page(flags, granule, serial, nth + 2, &[PACKET, PACKET]));
    }

    pages
}

/// `pages` written one after another as `name` in `dir`
fn ogg_file(dir: &Path, name: &str, pages: &[Vec<u8>]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, pages.concat()).unwrap();

    path
}

/// The facts of a file whose first stream's pages end `packets` packets
fn facts(streams: u32, missing_page: bool, chapter_comments: bool, packets: u64) -> OggFacts {
    OggFacts {
        streams,
        missing_page,
        chapter_comments,
        opus_rate_unspecified: false,
        packets,
    }
}

/// A page with the flag of a beginning starts a logical stream (RFC 3533,
/// 6). The streams of a file multiplexed at its start, and those chained
/// after them, are counted alike. The packets of the first stream alone are
/// counted: two headers and three pages of two packets
#[test]
fn each_page_that_begins_a_stream_counts_one_stream() {
    let dir = tempfile::tempdir().unwrap();
    let one = opus_stream(7, &[], 3);
    let second = opus_stream(8, &[], 3);
    // the two streams' header pages come first, then their pages by turns
    let mut multiplexed = vec![one[0].clone(), second[0].clone()];
    for (of_one, of_second) in one[1..].iter().zip(&second[1..]) {
        multiplexed.extend([of_one.clone(), of_second.clone()]);
    }
    let chained = [one.clone(), second].concat();

    for (name, pages, streams) in [
        ("one.opus", one, 1),
        ("multiplexed.opus", multiplexed, 2),
        ("chained.opus", chained, 2),
    ] {
        let path = ogg_file(dir.path(), name, &pages);
        assert_eq!(
            ogg_facts_of_file(&path).unwrap(),
            facts(streams, false, false, 8),
            "{name}"
        );
    }
}

/// A stream's pages are numbered one after another (RFC 3533, 6). A
/// number that skips one follows a missing page. Two headers and three
/// pages of two packets are left
#[test]
fn a_page_whose_sequence_number_skips_one_follows_a_missing_page() {
    let dir = tempfile::tempdir().unwrap();
    let mut pages = opus_stream(7, &[], 4);
    pages.remove(3);

    let path = ogg_file(dir.path(), "hole.opus", &pages);

    assert_eq!(ogg_facts_of_file(&path).unwrap(), facts(1, true, false, 8));
}

/// mkvmerge reads each comment whose name starts with CHAPTER, in any case,
/// as a chapter (`src/input/r_ogm.cpp`)
#[test]
fn a_comment_whose_name_starts_with_chapter_names_a_chapter() {
    let dir = tempfile::tempdir().unwrap();
    for (name, comment, names_a_chapter) in [
        ("upper.opus", &b"CHAPTER001=00:00:00.000"[..], true),
        ("lower.opus", b"chapter001name=An intro", true),
        ("title.opus", b"TITLE=CHAPTER ONE", false),
    ] {
        let pages = opus_stream(7, &[b"ARTIST=one", comment], 2);
        let path = ogg_file(dir.path(), name, &pages);

        let read = ogg_facts_of_file(&path).unwrap();

        assert_eq!(read, facts(1, false, names_a_chapter, 6), "{name}");
    }
}

/// A packet that does not end on its page goes on in the next page, whose
/// first flag says so (RFC 3533, 6). A segment of 255 bytes ends no packet
#[test]
fn a_packet_over_two_pages_is_read_whole() {
    let dir = tempfile::tempdir().unwrap();
    let long: Vec<u8> = (0..300).map(|n| n as u8).collect();
    let pages = [
        ogg_page(BEGINS_A_STREAM, 0, 7, 0, &[OPUS_HEAD]),
        ogg_page_laced(0, -1, 7, 1, &[255], &long[..255]),
        ogg_page_laced(0x01, 0, 7, 2, &[45, 4], &[&long[255..], PACKET].concat()),
    ];
    let path = ogg_file(dir.path(), "long.opus", &pages);

    let packets = first_packets_of_file(&path, |packets| packets.len() < 3).unwrap();

    assert_eq!(packets, [OPUS_HEAD.to_vec(), long, PACKET.to_vec()]);
}

/// The packets of the first stream alone are read, where another stream's
/// pages lie between them
#[test]
fn the_first_packets_are_those_of_the_first_stream() {
    let dir = tempfile::tempdir().unwrap();
    let one = opus_stream(7, &[b"ARTIST=one"], 1);
    let second = opus_stream(8, &[b"ARTIST=two"], 1);
    let pages = [
        one[0].clone(),
        second[0].clone(),
        second[1].clone(),
        one[1].clone(),
    ];
    let path = ogg_file(dir.path(), "two.opus", &pages);

    let packets = first_packets_of_file(&path, |packets| packets.len() < 2).unwrap();

    assert_eq!(packets, [OPUS_HEAD.to_vec(), opus_tags(&[b"ARTIST=one"])]);
}

/// A file whose bytes after a page are no page, and one that ends inside
/// a page's header, do not read
#[test]
fn a_file_whose_pages_do_not_read_to_its_end_fails() {
    let dir = tempfile::tempdir().unwrap();
    let pages = opus_stream(7, &[], 2).concat();
    let junk = dir.path().join("junk.opus");
    std::fs::write(
        &junk,
        [&pages[..], b"not a page at all, but some junk"].concat(),
    )
    .unwrap();
    let cut = dir.path().join("cut.opus");
    std::fs::write(&cut, [&pages[..], &pages[..20]].concat()).unwrap();

    assert!(ogg_facts_of_file(&junk).is_err());
    assert!(ogg_facts_of_file(&cut).is_err());
}

/// A page whose first flag does not say that it goes on with a packet
/// starts with a new packet (RFC 3533, 6). The packet that the page before
/// left open is lost
#[test]
fn a_packet_left_open_by_a_page_that_no_page_goes_on_with_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let long: Vec<u8> = (0..255).map(|n| n as u8).collect();
    let pages = [
        ogg_page(BEGINS_A_STREAM, 0, 7, 0, &[OPUS_HEAD]),
        ogg_page_laced(0, -1, 7, 1, &[255], &long),
        ogg_page(0, 0, 7, 2, &[PACKET]),
    ];
    let path = ogg_file(dir.path(), "open.opus", &pages);

    let packets = first_packets_of_file(&path, |packets| packets.len() < 2).unwrap();

    assert_eq!(packets, [OPUS_HEAD.to_vec(), PACKET.to_vec()]);
}

/// RFC 7845, 5.1, reads an OpusHead's input sample rate of 0 as unspecified.
/// It is the 32 bits after the pre-skip, little-endian
#[test]
fn an_opus_head_whose_input_rate_is_0_states_no_rate() {
    let dir = tempfile::tempdir().unwrap();
    let mut head = OPUS_HEAD.to_vec();
    head[12..16].copy_from_slice(&[0; 4]);
    let mut pages = opus_stream(7, &[], 2);
    pages[0] = ogg_page(BEGINS_A_STREAM, 0, 7, 0, &[&head]);
    let path = ogg_file(dir.path(), "no-rate.opus", &pages);

    let read = ogg_facts_of_file(&path).unwrap();

    assert!(read.opus_rate_unspecified);
    let stated = ogg_file(dir.path(), "rate.opus", &opus_stream(7, &[], 2));
    assert!(!ogg_facts_of_file(&stated).unwrap().opus_rate_unspecified);
}

/// A segment of fewer than 255 bytes ends a packet (RFC 3533, 6). The probe
/// counts the packets that end in the first stream's pages: a packet over
/// two pages once, and a packet that never ends not at all. The pages of
/// another stream count for nothing. Here the head ends 1, the long packet
/// and the packet after it 2, and the last page none
#[test]
fn the_packets_that_end_in_the_first_streams_pages_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let long: Vec<u8> = (0..300).map(|n| n as u8).collect();
    let pages = [
        ogg_page(BEGINS_A_STREAM, 0, 7, 0, &[OPUS_HEAD]),
        ogg_page(BEGINS_A_STREAM, 0, 8, 0, &[OPUS_HEAD]),
        ogg_page_laced(0, -1, 7, 1, &[255], &long[..255]),
        ogg_page_laced(0x01, 0, 7, 2, &[45, 4], &[&long[255..], PACKET].concat()),
        ogg_page(0, 0, 8, 1, &[PACKET, PACKET]),
        ogg_page_laced(0, -1, 7, 3, &[255], &long[..255]),
    ];
    let path = ogg_file(dir.path(), "counted.opus", &pages);

    let read = ogg_facts_of_file(&path).unwrap();

    assert_eq!(read.packets, 3);
}

/// The bytes of a page that holds 255 segments of 255 bytes, the most a
/// page holds (RFC 3533, 6)
const FULL_PAGE: usize = 255 * 255;

/// The pages of stream `serial` from sequence number 1 that hold `packet`,
/// in full pages and a last page of the rest. Each page after the first
/// goes on with the packet. The packet ends with a segment shorter than 255
/// bytes where `ends`, and never ends otherwise
fn packet_over_pages(serial: u32, packet: &[u8], ends: bool) -> Vec<Vec<u8>> {
    let mut pages = Vec::new();
    let mut parts = packet.chunks(FULL_PAGE).peekable();
    let mut sequence = 1;
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let mut lacing = vec![255; part.len() / 255];
        if last && ends {
            lacing.push((part.len() % 255) as u8);
        }
        assert!(lacing.len() <= 255 && (ends || part.len() % 255 == 0));
        let flags = if sequence == 1 { 0 } else { 0x01 };
        let granule = if last && ends { 0 } else { -1 };
        pages.push(ogg_page_laced(
            flags, granule, serial, sequence, &lacing, part,
        ));
        sequence += 1;
    }

    pages
}

/// A comment header may hold a cover picture in base64. A FLAC PICTURE block
/// holds 16 MiB at the most, which base64 writes in 21.3 MiB. A comment
/// header of 22 MiB reads whole
#[test]
fn a_comment_header_with_the_largest_cover_picture_reads_whole() {
    let dir = tempfile::tempdir().unwrap();
    let comments = vec![b'A'; 22 << 20];
    let mut pages = vec![ogg_page(BEGINS_A_STREAM, 0, 7, 0, &[OPUS_HEAD])];
    pages.extend(packet_over_pages(7, &comments, true));
    let path = ogg_file(dir.path(), "picture.opus", &pages);

    let packets = first_packets_of_file(&path, |packets| packets.len() < 2).unwrap();

    assert_eq!(packets.len(), 2);
    assert_eq!(packets[1].len(), comments.len());
}

/// A header packet that never ends is read no further than 32 MiB, and the
/// file's pages do not read. The probe then has no facts of the file, and
/// the muxer refuses the file
#[test]
fn a_header_packet_that_never_ends_is_read_no_further_than_32_mib() {
    let dir = tempfile::tempdir().unwrap();
    let endless = vec![b'A'; 255 * 132_000];
    assert!(endless.len() > 32 << 20);
    let mut pages = vec![ogg_page(BEGINS_A_STREAM, 0, 7, 0, &[OPUS_HEAD])];
    pages.extend(packet_over_pages(7, &endless, false));
    let path = ogg_file(dir.path(), "endless.opus", &pages);

    let read = first_packets_of_file(&path, |packets| packets.len() < 2);

    assert!(read.is_err());
    assert!(ogg_facts_of_file(&path).is_err());
}
