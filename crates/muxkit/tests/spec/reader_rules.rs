//! What the readers do where a file strays from what a muxer writes: an
//! order the RFCs allow and few use, and damage of the kinds an edit, a
//! copy or a bad disk leaves

use std::io::Cursor;
use std::time::Duration;

use muxkit::testing::{Element, block, ebml_header, matroska, track_entry};
use muxkit::{MatroskaFile, MatroskaStream, Warning};

const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const MUXING_APP: u32 = 0x4D80;
const WRITING_APP: u32 = 0x5741;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const TAGS: u32 = 0x1254_C367;
const VOID: u32 = 0xEC;
const ATTACHMENTS: u32 = 0x1941_A469;
const ATTACHED_FILE: u32 = 0x61A7;
const FILE_NAME: u32 = 0x466E;
const FILE_MEDIA_TYPE: u32 = 0x4660;
const FILE_DATA: u32 = 0x465C;
const FILE_UID: u32 = 0x46AE;

fn text(id: u32, value: &str) -> Element {
    Element::Data(id, value.as_bytes().to_vec())
}

fn info() -> Element {
    Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            text(MUXING_APP, "a library 1.0"),
            text(WRITING_APP, "an app 1.0"),
        ],
    )
}

fn entry(number: u64, codec: &str) -> Element {
    let fields = vec![Element::uint(TRACK_TYPE, 2), text(CODEC_ID, codec)];
    track_entry(number, 100 + number, fields)
}

fn tracks() -> Element {
    Element::Master(TRACKS, vec![entry(1, "A_AC3"), entry(2, "A_AC3")])
}

fn frame(track: u64, timecode: i16, data: &[u8]) -> Element {
    Element::Data(SIMPLE_BLOCK, block(track, timecode, 0x80, data))
}

fn cluster(timestamp: u64, blocks: Vec<Element>) -> Element {
    let mut children = vec![Element::uint(TIMESTAMP, timestamp)];
    children.extend(blocks);
    Element::Master(CLUSTER, children)
}

fn unsized_file(segment: Vec<Element>) -> Vec<u8> {
    [
        ebml_header("matroska", 4, 8),
        Element::Unsized(SEGMENT, segment),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// A packet's track, time and first frame
type Given = (u64, Duration, Vec<u8>);

/// Each packet of `file`, and the reader's warnings
fn read(file: &[u8]) -> (Vec<Given>, Vec<Warning>) {
    let mut reader = MatroskaFile::open(Cursor::new(file)).unwrap();
    let mut packets = Vec::new();
    while let Some((track, packet)) = reader.next_packet().unwrap() {
        let first = packet.frames.iter().next().unwrap().to_vec();
        packets.push((track, packet.time, first));
    }
    (packets, reader.take_warnings())
}

/// RFC 9559 5.1.3.1: the Timestamp "SHOULD be the first child element of
/// the Cluster". SHOULD, so a cluster whose Timestamp follows a block is
/// still a cluster at that Timestamp, and every block of it counts from it
/// (10.1). A stream cannot look ahead for it, and fails
#[test]
fn a_block_ahead_of_its_clusters_timestamp_counts_from_it() {
    let late_timestamp = Element::Master(
        CLUSTER,
        vec![
            frame(1, 5, b"ahead"),
            Element::uint(TIMESTAMP, 1000),
            frame(1, 7, b"behind"),
        ],
    );
    let file = matroska(vec![info(), tracks(), late_timestamp]);
    let (packets, warnings) = read(&file);
    let times: Vec<Duration> = packets.iter().map(|packet| packet.1).collect();
    let millis = Duration::from_millis;
    assert_eq!(times, [millis(1005), millis(1007)], "{warnings:?}");

    let mut stream = MatroskaStream::open(&file[..]).unwrap();
    assert!(stream.next_packet().is_err());
}

/// Matroska does not order clusters by time, so a cluster that holds a
/// block before 0 may follow one of a later Timestamp, where the look for
/// such a block has ended. RFC 9559 11.2 allows the time: it "SHOULD NOT be
/// negative". The reader gives the block at 0 and says so. That it moves
/// nothing for it is this crate's choice
#[test]
fn a_block_before_0_behind_a_later_cluster_is_given_at_0_with_a_warning() {
    let clusters = vec![
        cluster(40_000, vec![frame(1, 0, b"far")]),
        cluster(0, vec![frame(1, -5, b"early"), frame(1, 100, b"then")]),
    ];
    let file = matroska([vec![info(), tracks()], clusters].concat());
    let (packets, warnings) = read(&file);
    let times: Vec<Duration> = packets.iter().map(|packet| packet.1).collect();
    let millis = Duration::from_millis;
    assert_eq!(times, [millis(40_000), millis(0), millis(100)]);
    let late = Warning::BeforeStart {
        track: 1,
        by: millis(5),
    };
    assert_eq!(warnings, [late]);

    // a stream reads it the same way
    let mut stream = MatroskaStream::open(&file[..]).unwrap();
    let mut times = Vec::new();
    while let Some((_, packet)) = stream.next_packet().unwrap() {
        times.push(packet.time);
    }
    assert_eq!(times, [millis(40_000), millis(0), millis(100)]);
    assert_eq!(stream.take_warnings().len(), 1);
}

/// The look for a block before 0 may be left to the read of the packets,
/// which then tells of the blocks `moved_by` would have moved the file
/// for. Those are the blocks of the clusters ahead of the first one whose
/// Timestamp rules such a block out: a block lies at most 32,768 ticks
/// before its cluster (RFC 9559 10.2). A block of a track that is not read
/// counts, as it does for `moved_by`
#[test]
fn the_read_of_the_packets_can_look_for_a_block_before_0() {
    // what the read met, beside whether the look ahead moves the file
    let met = |clusters: &[Element], tracks_read: &[u64]| {
        let file = matroska([vec![info(), tracks()], clusters.to_vec()].concat());
        let mut ahead = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
        let moved = ahead.moved_by().unwrap() > Duration::ZERO;

        let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
        reader.read_tracks(tracks_read);
        reader.look_as_blocks_are_read();
        assert_eq!(reader.moved_by().unwrap(), Duration::ZERO);
        assert!(!reader.met_a_block_before_0(), "ahead of the first packet");
        while reader.next_packet().unwrap().is_some() {}
        (reader.met_a_block_before_0(), moved)
    };

    // a block at 0 is none before it
    let none = [
        cluster(0, vec![frame(1, 0, b"a")]),
        cluster(100, vec![frame(2, -100, b"at 0")]),
    ];
    assert_eq!(met(&none, &[1, 2]), (false, false));
    let in_the_first = [cluster(0, vec![frame(1, -5, b"early"), frame(2, 0, b"b")])];
    assert_eq!(met(&in_the_first, &[1, 2]), (true, true));
    let in_a_later = [
        cluster(0, vec![frame(1, 0, b"a")]),
        cluster(100, vec![frame(1, 0, b"b"), frame(2, -101, b"early")]),
    ];
    assert_eq!(met(&in_a_later, &[1, 2]), (true, true));
    assert_eq!(met(&in_a_later, &[1]), (true, true), "of a track not read");
    // behind a cluster that can hold none, where both looks have ended
    let behind = [
        cluster(40_000, vec![frame(1, 0, b"far")]),
        cluster(0, vec![frame(1, -5, b"early")]),
    ];
    assert_eq!(met(&behind, &[1, 2]), (false, false));
}

/// RFC 8794 6.2: an Unknown-Sized Element ends, among others, where "The
/// end of the Parent Element with a known size has been reached". A
/// cluster of unknown size in a Segment of known size ends with the
/// Segment. What follows the Segment is no block of the file
#[test]
fn a_cluster_of_unknown_size_ends_where_its_sized_segment_ends() {
    let open_cluster = Element::Unsized(
        CLUSTER,
        vec![Element::uint(TIMESTAMP, 0), frame(1, 0, b"inside")],
    );
    let mut file = matroska(vec![info(), tracks(), open_cluster]);
    file.extend(frame(1, 9, b"after the Segment").bytes());
    let (packets, _) = read(&file);
    let frames: Vec<&[u8]> = packets.iter().map(|packet| &packet.2[..]).collect();
    assert_eq!(frames, [b"inside"]);
}

/// RFC 8794 11.3.2: Void's path is `\(-\)Void`, a global element that may
/// stand at any level, the root included. Both readers step over one
/// between the EBML header and the Segment
#[test]
fn a_stream_with_a_void_ahead_of_its_segment_is_read_as_the_file_is() {
    let segment = vec![info(), tracks(), cluster(0, vec![frame(1, 0, b"a")])];
    let parts = [
        ebml_header("matroska", 4, 8),
        Element::Data(VOID, vec![0; 3]),
        Element::Wide(SEGMENT, segment),
    ];
    let file: Vec<u8> = parts.iter().flat_map(Element::bytes).collect();
    assert_eq!(read(&file).0.len(), 1, "the file reader reads it");

    let mut stream = MatroskaStream::open(&file[..]).expect("a Void is no part of the Segment");
    assert!(stream.next_packet().unwrap().is_some());
}

/// A stream that failed has lost its place in the bytes, so it gives no
/// packet after. Here the nine bytes of a BlockDuration that cannot be
/// read would read as a block of track 1
#[test]
fn a_stream_that_failed_gives_no_packet_made_of_the_failed_elements_bytes() {
    // the data of the bad BlockDuration: a SimpleBlock header, then a
    // block head of track 1 and the frame "FK", then a Void of nothing
    let mut inner = vec![0xA3, 0x86, 0x81, 0x00, 0x00, 0x80, b'F', b'K'];
    inner.push(0xEC);
    let group = Element::Master(
        BLOCK_GROUP,
        vec![
            Element::Data(BLOCK, block(1, 0, 0, b"real")),
            Element::Data(BLOCK_DURATION, inner),
        ],
    );
    let segment = vec![
        info(),
        tracks(),
        cluster(0, vec![group, frame(1, 9, b"next")]),
    ];
    let file = unsized_file(segment);
    let mut stream = MatroskaStream::open(&file[..]).unwrap();
    assert!(stream.next_packet().is_err(), "a number of nine bytes");

    let mut after = Vec::new();
    while let Ok(Some((_, packet))) = stream.next_packet() {
        after.push(packet.frames.iter().next().unwrap().to_vec());
    }
    assert!(
        !after.contains(&b"FK".to_vec()),
        "the stream gave a block that the file does not hold: {after:?}"
    );
}

/// A file without a cluster gives no packet, no warning, and no position
/// past its end, wherever the read of its head left the input
#[test]
fn a_file_without_a_cluster_gives_no_warning_and_no_position_past_its_end() {
    // Info behind Tracks and Tags: `open` reads Info, then Tracks, then the
    // Tags, and leaves the input ahead of the Tracks
    let tag = muxkit::testing::tag(Vec::new(), &[("TITLE", "a title")]);
    let segment = vec![Element::Master(TAGS, vec![tag]), tracks(), info()];
    let file = unsized_file(segment);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.take_warnings(), [], "what open left out");

    assert!(reader.next_packet().unwrap().is_none());
    assert!(
        reader.position() <= reader.len(),
        "position {} of {}",
        reader.position(),
        reader.len()
    );
    assert_eq!(reader.take_warnings(), [], "a whole file of no cluster");
}

/// An entry that runs past its Tracks costs that track and those behind it,
/// not the entries ahead of it. The reader says what it left out
#[test]
fn an_entry_that_cannot_be_read_does_not_cost_the_entries_ahead_of_it() {
    // the second entry says it has one byte more than Tracks holds
    let first = entry(1, "A_AC3").bytes();
    let mut second = entry(2, "A_AC3").bytes();
    assert_eq!(second[0], 0xAE);
    second[1] += 1;
    let tracks = Element::Data(TRACKS, [first, second].concat());
    let file = matroska(vec![info(), tracks, cluster(0, vec![frame(1, 0, b"a")])]);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let numbers: Vec<Option<u64>> = reader.tracks().iter().map(|e| e.number()).collect();
    assert_eq!(numbers, [Some(1)]);
    let warnings = reader.take_warnings();
    assert!(
        matches!(warnings[..], [Warning::LeftOut { id: TRACKS, .. }]),
        "{warnings:?}"
    );
}

/// An entry whose own children do not read costs that entry alone, and
/// the warning names it, not its Tracks
#[test]
fn an_entry_whose_children_do_not_read_is_left_out_on_its_own() {
    // the second entry holds a Name that says it runs past its entry
    let mut second = entry(2, "A_AC3").data();
    second.extend([0x53, 0x6E, 0x88, b'x']);
    let tracks = Element::Master(
        TRACKS,
        vec![
            entry(1, "A_AC3"),
            Element::Data(0xAE, second),
            entry(3, "A_AC3"),
        ],
    );
    let file = matroska(vec![info(), tracks, cluster(0, vec![frame(1, 0, b"a")])]);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let numbers: Vec<Option<u64>> = reader.tracks().iter().map(|e| e.number()).collect();
    assert_eq!(numbers, [Some(1), Some(3)]);
    let warnings = reader.take_warnings();
    assert!(
        matches!(warnings[..], [Warning::LeftOut { id: 0xAE, .. }]),
        "{warnings:?}"
    );
}

/// An entry without a TrackNumber is one no block can name (RFC 9559
/// 5.1.4.1.1 makes it mandatory). It is left out, and the reader says so
#[test]
fn an_entry_without_a_track_number_is_left_out_with_a_warning() {
    let fields = vec![Element::uint(TRACK_TYPE, 2), text(CODEC_ID, "A_AC3")];
    let unnumbered = Element::Master(0xAE, fields);
    let tracks = Element::Master(TRACKS, vec![entry(1, "A_AC3"), unnumbered]);
    let file = matroska(vec![info(), tracks, cluster(0, vec![frame(1, 0, b"a")])]);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.tracks().len(), 1);
    let warnings = reader.take_warnings();
    assert!(
        matches!(warnings[..], [Warning::LeftOut { id: 0xAE, .. }]),
        "{warnings:?}"
    );
}

/// Info times the blocks by its TimestampScale alone. A Duration that is
/// no float (RFC 8794 7.3: 0, 4 or 8 octets) is a field the reader cannot
/// give, not a file it cannot read
#[test]
fn an_info_field_that_cannot_be_read_does_not_cost_the_file() {
    let info = Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            Element::Data(DURATION, vec![1, 2, 3]),
            text(MUXING_APP, "a library 1.0"),
            text(WRITING_APP, "an app 1.0"),
        ],
    );
    let file = matroska(vec![info, tracks(), cluster(0, vec![frame(1, 0, b"a")])]);
    let reader = MatroskaFile::open(Cursor::new(&file[..]));
    let reader = reader.unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(reader.info().timestamp_scale, 1_000_000);
    assert_eq!(reader.info().duration, None);
}

/// `AttachedFile`'s fields are public, so a caller can hand
/// `copy_attachment` a range that is none. It must fail, not panic
#[test]
fn copy_attachment_fails_on_a_range_that_ends_before_it_starts() {
    let attached = Element::Master(
        ATTACHED_FILE,
        vec![
            text(FILE_NAME, "a.txt"),
            text(FILE_MEDIA_TYPE, "text/plain"),
            Element::uint(FILE_UID, 7),
            Element::Data(FILE_DATA, b"data".to_vec()),
        ],
    );
    let segment = vec![
        info(),
        tracks(),
        Element::Master(ATTACHMENTS, vec![attached]),
    ];
    let file = matroska(segment);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut attachment = reader.attachments()[0].clone();
    // a range no reader gives: it ends ahead of its start
    attachment.data = Some(std::ops::Range { start: 9, end: 3 });
    let copied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        reader
            .copy_attachment(&attachment, &mut Vec::new())
            .is_err()
    }));
    assert_eq!(copied.ok(), Some(true), "a panic, or a copy that went well");
}

/// A BlockGroup whose size is damaged, of a track nobody reads. The walk
/// steps over the group by its size and lands inside the next element,
/// which then seems to run past the file's end. A cluster follows, so the
/// file is not cut short there: it is damage, and the read goes on at that
/// cluster
#[test]
fn a_damaged_group_of_a_track_nobody_reads_does_not_cost_the_next_cluster() {
    let open_cluster = |timestamp: u64, blocks: Vec<Element>| {
        let mut children = vec![Element::uint(TIMESTAMP, timestamp)];
        children.extend(blocks);
        Element::Unsized(CLUSTER, children)
    };
    let group = Element::Master(
        BLOCK_GROUP,
        vec![
            Element::Data(BLOCK, block(2, 0, 0, b"of track 2")),
            Element::uint(BLOCK_DURATION, 20),
        ],
    );
    let filler = frame(2, 20, &[0x1E; 40]);
    let segment = vec![
        info(),
        tracks(),
        open_cluster(0, vec![frame(1, 0, b"a"), group.clone(), filler.clone()]),
        open_cluster(1000, vec![frame(1, 0, b"b")]),
    ];
    let mut file = unsized_file(segment);
    let group_at = (file.windows(group.bytes().len()))
        .position(|bytes| bytes == group.bytes())
        .unwrap();
    // the group says it runs to two bytes ahead of the next cluster
    assert_eq!(file[group_at], 0xA0);
    file[group_at + 1] += (filler.bytes().len() - 2) as u8;

    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    reader.read_tracks(&[1]);
    let mut frames = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        frames.push(packet.frames.only().unwrap().to_vec());
    }
    let warnings = reader.take_warnings();
    assert_eq!(frames, [b"a".to_vec(), b"b".to_vec()], "{warnings:?}");
}

/// The same damage, with the size run on into the next cluster. A group's
/// children have to fit it (RFC 8794 6: the size is the length of its
/// data), and these do not, so the damage is the group's, found out at the
/// group. The cluster behind it is whole, and its blocks are read
#[test]
fn a_size_that_runs_into_the_next_cluster_does_not_cost_that_cluster() {
    let open_cluster = |timestamp: u64, blocks: Vec<Element>| {
        let mut children = vec![Element::uint(TIMESTAMP, timestamp)];
        children.extend(blocks);
        Element::Unsized(CLUSTER, children)
    };
    let group = Element::Master(
        BLOCK_GROUP,
        vec![
            Element::Data(BLOCK, block(2, 0, 0, b"of track 2")),
            Element::uint(BLOCK_DURATION, 20),
        ],
    );
    let segment = vec![
        info(),
        tracks(),
        open_cluster(0, vec![frame(1, 0, b"a"), group.clone()]),
        open_cluster(1000, vec![frame(1, 0, b"b"), frame(1, 5, b"c")]),
        open_cluster(2000, vec![frame(1, 0, b"d")]),
    ];
    let mut file = unsized_file(segment);
    let group_at = (file.windows(group.bytes().len()))
        .position(|bytes| bytes == group.bytes())
        .unwrap();
    // the group says it runs ten bytes into the cluster behind it
    assert_eq!(file[group_at], 0xA0);
    file[group_at + 1] += 10;

    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    reader.read_tracks(&[1]);
    let mut frames = Vec::new();
    let mut reached = 0;
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        frames.push(packet.frames.only().unwrap().to_vec());
        assert!(reader.position() >= reached, "the position went back");
        reached = reader.position();
    }
    let warnings = reader.take_warnings();
    let all: Vec<Vec<u8>> = [b"a", b"b", b"c", b"d"]
        .iter()
        .map(|f| f.to_vec())
        .collect();
    assert_eq!(frames, all, "{warnings:?}");
    let [Warning::Damaged { at, resumed_at, .. }] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert_eq!(*at as usize, group_at);
    assert!(resumed_at.is_some_and(|next| next > *at));
}
