//! The feed of packets: a stream of one track, written a packet at a time,
//! as an encode reads it on its stdin. The oracle reads it by RFC 9559, and
//! the crate's own reader of a stream reads the packets back

use std::num::NonZeroU64;
use std::ops::Range;
use std::time::Duration;

use muxkit::{Additions, Frames, MatroskaStream, Packet, PacketFeed, TrackEntry};

use super::*;

const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const DEFAULT_DURATION: u32 = 0x23E383;
const MAX_BLOCK_ADDITION_ID: u32 = 0x55EE;
const TRACK_TIMESTAMP_SCALE: u32 = 0x23314F;
const TRACK_UID: u32 = 0x73C5;

const MILLIS: fn(u64) -> Duration = Duration::from_millis;

/// An audio track of 20 ms frames whose blocks may carry a BlockMore of
/// BlockAddID 1, and that states a TrackTimestampScale of 2
fn fed_entry() -> TrackEntry {
    let audio = vec![
        Element::Data(SAMPLING_FREQUENCY, 48_000.0f64.to_be_bytes().to_vec()),
        Element::uint(CHANNELS, 2),
    ];
    let rest = vec![
        Element::uint(DEFAULT_DURATION, 20_000_000),
        Element::uint(MAX_BLOCK_ADDITION_ID, 1),
        Element::Data(TRACK_TIMESTAMP_SCALE, 2.0f64.to_be_bytes().to_vec()),
        Element::Master(AUDIO, audio),
    ];

    TrackEntry::from_source(&entry(5, 105, 2, "A_OPUS", rest).data()).unwrap()
}

/// A packet at `time` of `frame`, with `keyframe` set as given
fn packet(time: Duration, frame: &[u8], keyframe: bool) -> Packet<'_> {
    let mut packet = Packet::new(time, frame);
    packet.keyframe = keyframe;
    packet
}

/// What the oracle reads of a block: its time, its keyframe flag, its
/// frames, its BlockDuration, its BlockMores, its DiscardPadding and its
/// ReferenceBlocks
type ReadBlock = (
    i64,
    bool,
    Vec<Vec<u8>>,
    Option<u64>,
    Vec<(u64, Vec<u8>)>,
    Option<i64>,
    Vec<i64>,
);

/// RFC 9559 10.1: a block's time is its cluster's Timestamp and its own
/// time from it, in ticks, and the own time takes a signed 16 bits. At 1 ns
/// a tick that reaches 32,767 ns. A packet of a cluster of its own, at 0
/// from its cluster, keeps its time to the nanosecond however far on it
/// lies.
///
/// - 10.3: a lace keeps its frames.
/// - 5.1.3.5.3: a BlockDuration counts ticks. The feed writes it where the
///   packet keeps it, and where the packet lasts other than its frames'
///   DefaultDuration (5.1.4.1.12).
/// - 5.1.3.5.2: each BlockMore keeps its BlockAddID and its data.
/// - 5.1.3.5.7: a DiscardPadding counts nanoseconds.
/// - 10.4: a block of a BlockGroup that is no keyframe names another by a
///   ReferenceBlock. The feed names the packet before it where the packet
///   names none. A ReferenceBlock of 0 reads as none to some readers, so
///   it points one tick back, as the muxer's does.
///
/// The entry keeps its fields, but for its TrackNumber, which is 1, and its
/// TrackTimestampScale, which would scale the packets' times again
/// (5.1.4.1.15)
#[test]
fn a_feed_of_packets_is_a_valid_stream_of_them_at_a_nanosecond_a_tick() {
    let lace: [Range<usize>; 3] = [0..3, 3..7, 7..12];
    let mut laced = packet(MILLIS(20), b"", true);
    laced.frames = Frames::laced(b"onetwo!three", &lace);
    laced.duration = Some(MILLIS(60));
    let mut short = packet(MILLIS(80), b"short", true);
    short.duration = Some(MILLIS(7));
    let mut added = packet(MILLIS(87), b"added", true);
    added.additions = Additions::one(1, b"extra");
    added.discard_padding = Some(1_500_000);
    let later = packet(Duration::from_secs(10), b"later", false);
    let mut kept = packet(Duration::from_millis(10_020), b"kept", false);
    kept.duration = Some(MILLIS(20));
    kept.keep_duration = true;
    let references = [-40_000_000];
    let mut naming = packet(Duration::from_millis(10_040), b"naming", false);
    naming.discard_padding = Some(-1);
    naming.references = &references;
    let zero = [0];
    let mut naming_0 = packet(Duration::from_millis(10_060), b"naming 0", false);
    naming_0.references = &zero;
    let mut at_once = packet(Duration::from_millis(10_060), b"at once", false);
    at_once.discard_padding = Some(1);
    let mut first = packet(Duration::ZERO, b"zero", true);
    first.duration = Some(MILLIS(20));
    let packets = [
        first, laced, short, added, later, kept, naming, naming_0, at_once,
    ];

    let mut feed =
        PacketFeed::new(Vec::new(), &fed_entry(), "an app 1.0", NonZeroU64::MIN).unwrap();
    for packet in &packets {
        feed.packet(packet).unwrap();
    }
    let bytes = feed.finish().unwrap();

    let document = valid(&bytes);
    assert!(document.segment.unknown_size);
    let info = document.first("Info").unwrap();
    assert_eq!(info.uint_of("TimestampScale", &bytes), Some(1));
    assert_names_its_apps(&document, "an app 1.0");
    let entries: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    let [entry] = &entries[..] else {
        panic!("{} entries", entries.len());
    };
    assert_eq!(entry.uint_of("TrackNumber", &bytes), Some(1));
    assert_eq!(entry.uint_of("TrackUID", &bytes), Some(105));
    assert_eq!(entry.uint_of("DefaultDuration", &bytes), Some(20_000_000));
    assert_eq!(entry.uint_of("MaxBlockAdditionID", &bytes), Some(1));
    assert!(entry.child("TrackTimestampScale").is_none());
    assert!(entry.child("Audio").is_some());

    let clusters = document.segment.all("Cluster").count();
    let blocks = document.blocks();
    assert_eq!(clusters, blocks.len(), "a packet a cluster");
    let read: Vec<ReadBlock> = (blocks.iter())
        .map(|block| {
            (
                block.time,
                block.keyframe,
                block.frames.clone(),
                block.duration,
                block.additions.clone(),
                block.discard_padding,
                block.references.clone(),
            )
        })
        .collect();
    let frames = |frames: &[&[u8]]| frames.iter().map(|frame| frame.to_vec()).collect();
    let expected: Vec<ReadBlock> = vec![
        (0, true, frames(&[b"zero"]), None, vec![], None, vec![]),
        (
            20_000_000,
            true,
            frames(&[b"one", b"two!", b"three"]),
            None,
            vec![],
            None,
            vec![],
        ),
        (
            80_000_000,
            true,
            frames(&[b"short"]),
            Some(7_000_000),
            vec![],
            None,
            vec![],
        ),
        (
            87_000_000,
            true,
            frames(&[b"added"]),
            None,
            vec![(1, b"extra".to_vec())],
            Some(1_500_000),
            vec![],
        ),
        (
            10_000_000_000,
            false,
            frames(&[b"later"]),
            None,
            vec![],
            None,
            vec![],
        ),
        (
            10_020_000_000,
            false,
            frames(&[b"kept"]),
            Some(20_000_000),
            vec![],
            None,
            vec![-20_000_000],
        ),
        (
            10_040_000_000,
            false,
            frames(&[b"naming"]),
            None,
            vec![],
            Some(-1),
            vec![-40_000_000],
        ),
        (
            10_060_000_000,
            false,
            frames(&[b"naming 0"]),
            None,
            vec![],
            None,
            vec![-1],
        ),
        (
            10_060_000_000,
            false,
            frames(&[b"at once"]),
            None,
            vec![],
            Some(1),
            vec![-1],
        ),
    ];
    assert_eq!(read, expected);
}

/// A feed counts in ticks of the scale it is given, which its Info states
/// (RFC 9559 5.1.2.1). A time, a BlockDuration (5.1.3.5.3) and a
/// ReferenceBlock (5.1.3.5.6) are counted in those ticks, each to the
/// nearest. A reference that rounds to 0 ticks points one tick on or back,
/// as it points. A DiscardPadding counts nanoseconds at any scale
/// (5.1.3.5.7)
#[test]
fn a_feed_at_a_millisecond_a_tick_counts_its_times_in_milliseconds() {
    let mut first = packet(Duration::ZERO, b"zero", true);
    first.duration = Some(MILLIS(20));
    let mut short = packet(MILLIS(21), b"short", false);
    short.duration = Some(Duration::from_micros(7_400));
    short.discard_padding = Some(1_500_000);
    let back = [-21_000_000];
    let mut naming = packet(MILLIS(42), b"naming", false);
    naming.references = &back;
    let near = [-300_000, 400_000];
    let mut near_ones = packet(Duration::from_micros(62_600), b"near", false);
    near_ones.references = &near;
    let packets = [first, short, naming, near_ones];

    let scale = NonZeroU64::new(1_000_000).unwrap();
    let mut feed = PacketFeed::new(Vec::new(), &fed_entry(), "an app 1.0", scale).unwrap();
    for packet in &packets {
        feed.packet(packet).unwrap();
    }
    let bytes = feed.finish().unwrap();

    let document = valid(&bytes);
    let info = document.first("Info").unwrap();
    assert_eq!(info.uint_of("TimestampScale", &bytes), Some(1_000_000));
    // each block's time, duration, discard padding and references
    let read: Vec<_> = (document.blocks().iter())
        .map(|block| {
            let references = block.references.clone();
            (
                block.time,
                block.duration,
                block.discard_padding,
                references,
            )
        })
        .collect();
    let expected = [
        (0, None, None, vec![]),
        (21, Some(7), Some(1_500_000), vec![-21]),
        (42, None, None, vec![-21]),
        (63, None, None, vec![-1, 1]),
    ];
    assert_eq!(read, expected);
}

/// The crate's reader of a stream gives each packet back with what was
/// given of it. A packet that states no duration lasts what the track's
/// DefaultDuration says of its frames
#[test]
fn a_feed_of_packets_reads_back_packet_for_packet() {
    let lace: [Range<usize>; 2] = [0..2, 2..5];
    let mut laced = packet(MILLIS(20), b"", true);
    laced.frames = Frames::laced(b"ab cde", &lace);
    let mut short = packet(MILLIS(60), b"short", false);
    short.duration = Some(MILLIS(7));
    short.additions = Additions::one(1, b"extra");
    short.discard_padding = Some(2_000_000);
    let packets = [packet(Duration::ZERO, b"zero", true), laced, short];

    let mut feed =
        PacketFeed::new(Vec::new(), &fed_entry(), "an app 1.0", NonZeroU64::MIN).unwrap();
    for packet in &packets {
        feed.packet(packet).unwrap();
    }
    let bytes = feed.finish().unwrap();

    let mut stream = MatroskaStream::open(&bytes[..]).unwrap();
    let [entry] = stream.tracks() else {
        panic!("{} entries", stream.tracks().len());
    };
    assert_eq!(entry.number(), Some(1));
    assert_eq!(entry.uid(), Some(105));
    let lasts = [MILLIS(20), MILLIS(40), MILLIS(7)];
    for (given, lasts) in packets.iter().zip(lasts) {
        let Some((track, read)) = stream.next_packet().unwrap() else {
            panic!("the stream ends before the packet at {:?}", given.time);
        };
        assert_eq!(track, 1);
        assert_eq!(read.time, given.time);
        assert_eq!(read.duration, Some(lasts), "at {:?}", given.time);
        assert_eq!(read.keyframe, given.keyframe, "at {:?}", given.time);
        let frames = |packet: &Packet| -> Vec<Vec<u8>> {
            packet.frames.iter().map(<[u8]>::to_vec).collect()
        };
        assert_eq!(frames(&read), frames(given));
        let additions = |packet: &Packet| -> Vec<(u64, Vec<u8>)> {
            let listed = packet.additions.iter();
            listed.map(|(id, data)| (id, data.to_vec())).collect()
        };
        assert_eq!(additions(&read), additions(given));
        assert_eq!(read.discard_padding, given.discard_padding);
    }
    assert!(stream.next_packet().unwrap().is_none());
}

/// A reader adds a block's signed time to its cluster's Timestamp (RFC 9559
/// 10.1), and so counts a time in a signed 64 bits. A packet at 2^63
/// nanoseconds or later is refused. What was written stays a valid stream,
/// and a packet after the refused one is written
#[test]
fn a_packet_past_what_a_feed_counts_to_is_refused() {
    let mut feed =
        PacketFeed::new(Vec::new(), &fed_entry(), "an app 1.0", NonZeroU64::MIN).unwrap();
    feed.packet(&packet(Duration::ZERO, b"zero", true)).unwrap();
    let past = Duration::from_nanos(1 << 63);
    assert!(feed.packet(&packet(past, b"past", true)).is_err());
    let last = Duration::from_nanos((1 << 63) - 1);
    feed.packet(&packet(last, b"last", true)).unwrap();

    let bytes = feed.finish().unwrap();
    let document = valid(&bytes);
    let times: Vec<i64> = document.blocks().iter().map(|block| block.time).collect();
    assert_eq!(times, [0, i64::MAX]);
}

/// RFC 9559 5.1.4.1.1: a block names its track by TrackNumber. An entry
/// that has none gets the one the feed's blocks name
#[test]
fn an_entry_without_a_track_number_gets_the_one_its_blocks_name() {
    let fields = vec![
        Element::uint(TRACK_UID, 9),
        Element::uint(TRACK_TYPE, 2),
        Element::Data(CODEC_ID, b"A_OPUS".to_vec()),
    ];
    let without = TrackEntry::from_source(&Element::Master(0xAE, fields).data()).unwrap();
    let mut feed = PacketFeed::new(Vec::new(), &without, "an app 1.0", NonZeroU64::MIN).unwrap();
    feed.packet(&packet(Duration::ZERO, b"zero", true)).unwrap();

    let bytes = feed.finish().unwrap();
    let document = valid(&bytes);
    let tracks = document.first("Tracks").unwrap();
    let entry = tracks.child("TrackEntry").unwrap();
    assert_eq!(entry.uint_of("TrackNumber", &bytes), Some(1));
    assert_eq!(document.blocks()[0].track, 1);
}
