//! The readers, held to what the oracle reads of the same bytes. A test
//! builds a file, has the oracle find it valid, and then compares each
//! packet a reader gives with the block the oracle read from RFC 9559

use std::io::{Cursor, Read, Seek};
use std::time::{Duration, UNIX_EPOCH};

use muxkit::testing::zlib;
use muxkit::{DocType, MatroskaFile, MatroskaStream, Packet, PacketBuf, Warning};

use super::*;

const BLOCK_ADDITIONS: u32 = 0x75A1;
const BLOCK_MORE: u32 = 0xA6;
const BLOCK_ADD_ID: u32 = 0xEE;
const BLOCK_ADDITIONAL: u32 = 0xA5;
const REFERENCE_BLOCK: u32 = 0xFB;
const CODEC_STATE: u32 = 0xA4;
const DISCARD_PADDING: u32 = 0x75A2;
const DEFAULT_DURATION: u32 = 0x23E383;
const CODEC_PRIVATE: u32 = 0x63A2;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CONTENT_ENCODING: u32 = 0x6240;
const CONTENT_ENCODING_SCOPE: u32 = 0x5032;
const CONTENT_COMPRESSION: u32 = 0x5034;
const CONTENT_COMP_ALGO: u32 = 0x4254;
const CONTENT_COMP_SETTINGS: u32 = 0x4255;
const DURATION: u32 = 0x4489;
const DATE_UTC: u32 = 0x4461;
const SEGMENT_UUID: u32 = 0x73A4;

/// What a packet says, held for a comparison
#[derive(Debug, Clone, PartialEq, Eq)]
struct Given {
    track: u64,
    time: Duration,
    keyframe: bool,
    frames: Vec<Vec<u8>>,
}

fn given(track: u64, packet: &Packet) -> Given {
    Given {
        track,
        time: packet.time,
        keyframe: packet.keyframe,
        frames: packet.frames.iter().map(<[u8]>::to_vec).collect(),
    }
}

/// What the oracle reads of each block of `file`, whose ticks last `scale`
/// nanoseconds, as a reader has to give it
fn read_by_the_oracle(file: &[u8], scale: u64) -> Vec<Given> {
    let as_given = |block: &Block| Given {
        track: block.track,
        time: Duration::from_nanos(u64::try_from(block.time).unwrap() * scale),
        keyframe: block.keyframe,
        frames: block.frames.clone(),
    };

    valid(file).blocks().iter().map(as_given).collect()
}

fn open(file: &[u8]) -> MatroskaFile<Cursor<&[u8]>> {
    MatroskaFile::open(Cursor::new(file)).unwrap()
}

/// Every packet `reader` gives from where it stands, each with its
/// TrackNumber
fn packets<R: Read + Seek>(reader: &mut MatroskaFile<R>) -> Vec<(u64, PacketBuf)> {
    let mut packets = Vec::new();
    while let Some((track, packet)) = reader.next_packet().unwrap() {
        packets.push((track, packet.to_buf()));
    }
    packets
}

fn all_given(file: &[u8]) -> Vec<Given> {
    let packets = packets(&mut open(file));

    (packets.iter())
        .map(|(track, packet)| given(*track, &packet.as_packet()))
        .collect()
}

/// An Info of ticks of `scale` nanoseconds
fn info_of(scale: u64) -> Element {
    Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, scale),
            text(MUXING_APP, "a library 1.0"),
            text(WRITING_APP, "an app 1.0"),
        ],
    )
}

/// A file of `entries` and `clusters`, with ticks of `scale` nanoseconds
fn file_of_clusters(scale: u64, entries: Vec<Element>, clusters: Vec<Element>) -> Vec<u8> {
    let mut segment = vec![info_of(scale), Element::Master(TRACKS, entries)];
    segment.extend(clusters);

    matroska(segment)
}

fn two_entries() -> Vec<Element> {
    vec![
        entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
        entry(2, 102, 2, "A_AC3", Vec::new()),
    ]
}

#[test]
fn a_file_gives_each_block_as_the_oracle_reads_it() {
    let file = file_with(Some("A title"), Vec::new(), matroska);
    let read = read_by_the_oracle(&file, 1_000_000);
    assert_eq!(read.len(), 7);
    assert_eq!(all_given(&file), read);
}

/// The Segment's ticks last what TimestampScale says (RFC 9559 5.1.2.9),
/// and a block's time is its cluster's Timestamp plus its own (10.1). A
/// BlockDuration counts in the same ticks (5.1.3.5.3)
#[test]
fn times_and_durations_are_ticks_of_the_timestamp_scale() {
    let duration = Element::uint(BLOCK_DURATION, 9);
    let clusters = vec![
        cluster(0, vec![frame(1, 0, true, b"a"), frame(1, 21, false, b"b")]),
        cluster(
            3000,
            vec![
                frame(1, -7, false, b"c"),
                block_group(2, 5, b"d", vec![duration]),
            ],
        ),
    ];
    let file = file_of_clusters(500_000, two_entries(), clusters);
    assert_eq!(all_given(&file), read_by_the_oracle(&file, 500_000));

    let packets = packets(&mut open(&file));
    let times: Vec<Duration> = (packets.iter()).map(|(_, p)| p.as_packet().time).collect();
    let micros = |micros| Duration::from_micros(micros);
    assert_eq!(
        times,
        [
            micros(0),
            micros(10_500),
            micros(1_496_500),
            micros(1_502_500)
        ]
    );
    let last = packets[3].1.as_packet();
    assert_eq!(last.duration, Some(micros(4_500)));
    assert!(last.keep_duration, "the block states its duration");
    assert_eq!(packets[0].1.as_packet().duration, None);
}

/// A block without a BlockDuration lasts its track's DefaultDuration
/// (RFC 9559 5.1.4.1.13), which counts in nanoseconds whatever the scale
#[test]
fn a_block_without_a_duration_lasts_its_tracks_default_duration() {
    let default = Element::uint(DEFAULT_DURATION, 41_708_333);
    let entries = vec![entry(1, 101, 1, "V_MPEG4/ISO/AVC", vec![default])];
    let clusters = vec![cluster(0, vec![frame(1, 0, true, b"a")])];
    let file = file_of_clusters(500_000, entries, clusters);
    valid(&file);

    let packets = packets(&mut open(&file));
    let packet = packets[0].1.as_packet();
    assert_eq!(packet.duration, Some(Duration::from_nanos(41_708_333)));
    assert!(!packet.keep_duration, "the duration is the track's");
}

/// A block of `track` at `timecode` with the LACING bits `lacing`, whose
/// data after its head is `payload`
fn laced_block(track: u8, timecode: i16, lacing: u8, payload: &[u8]) -> Element {
    let mut data = vec![0x80 | track];
    data.extend(timecode.to_be_bytes());
    // a keyframe, with its lacing in the two bits RFC 9559 10.2 gives it
    data.push(0x80 | lacing << 1);
    data.extend_from_slice(payload);

    Element::Data(SIMPLE_BLOCK, data)
}

/// The three frames of the lacing examples of RFC 9559 10.3: 800, 500 and
/// 1000 octets
fn example_frames() -> [Vec<u8>; 3] {
    [vec![0xA1; 800], vec![0xB2; 500], vec![0xC3; 1000]]
}

/// RFC 9559 10.3.2 to 10.3.4. The heads of the Xiph and the EBML lace are
/// the octets of the RFC's own example
#[test]
fn a_lace_of_each_kind_gives_its_frames() {
    let frames = example_frames();
    let data = frames.concat();
    let xiph = [&[0x02, 0xFF, 0xFF, 0xFF, 0x23, 0xFF, 0xF5][..], &data].concat();
    let ebml = [&[0x02, 0x43, 0x20, 0x5E, 0xD3][..], &data].concat();
    // three frames of one size share what follows the head
    let same = [vec![1; 300], vec![2; 300], vec![3; 300]];
    let fixed = [&[0x02][..], &same.concat()].concat();
    let clusters = vec![cluster(
        0,
        vec![
            laced_block(1, 0, 1, &xiph),
            laced_block(1, 40, 3, &ebml),
            laced_block(1, 80, 2, &fixed),
            frame(1, 120, true, b"not laced"),
        ],
    )];
    let file = file_of_clusters(1_000_000, two_entries(), clusters);
    let read = read_by_the_oracle(&file, 1_000_000);
    assert_eq!(read[0].frames, frames);
    assert_eq!(read[1].frames, frames);
    assert_eq!(read[2].frames, same);
    assert_eq!(all_given(&file), read);

    // a lace stays one packet, and says that it is one
    let packets = packets(&mut open(&file));
    let laced: Vec<bool> = (packets.iter())
        .map(|(_, p)| p.as_packet().frames.is_laced())
        .collect();
    assert_eq!(laced, [true, true, true, false]);
    assert_eq!(packets[0].1.as_packet().frames.only(), None);
    let only = packets[3].1.as_packet().frames.only();
    assert_eq!(only, Some(&b"not laced"[..]));
}

/// RFC 9559 10.4: "When a frame in a BlockGroup is not a RAP, the
/// BlockGroup MUST contain at least a ReferenceBlock". So a group without
/// one holds a keyframe. A ReferenceBlock of 0 says that the reference is
/// unknown (5.1.3.5.5), which still is a reference
#[test]
fn a_group_is_a_keyframe_when_it_has_no_reference_block() {
    let reference = |ticks: i64| {
        let bytes = ticks.to_be_bytes();
        Element::Data(REFERENCE_BLOCK, bytes[6..].to_vec())
    };
    let clusters = vec![cluster(
        1000,
        vec![
            block_group(1, 0, b"key", Vec::new()),
            block_group(1, 40, b"p", vec![reference(-40)]),
            block_group(1, 80, b"b", vec![reference(-80), reference(40)]),
            block_group(1, 120, b"unknown", vec![reference(0)]),
        ],
    )];
    let file = file_of_clusters(500_000, two_entries(), clusters);
    let read = read_by_the_oracle(&file, 500_000);
    let keyframes: Vec<bool> = read.iter().map(|given| given.keyframe).collect();
    assert_eq!(keyframes, [true, false, false, false]);
    assert_eq!(all_given(&file), read);

    // a reference counts in ticks from its block, and is given in
    // nanoseconds
    let packets = packets(&mut open(&file));
    let references: Vec<Vec<i64>> = (packets.iter())
        .map(|(_, p)| p.as_packet().references.to_vec())
        .collect();
    let expected: [&[i64]; 4] = [&[], &[-20_000_000], &[-40_000_000, 20_000_000], &[0]];
    assert_eq!(references, expected);
}

/// A SimpleBlock's flags (RFC 9559 10.2): a keyframe, a frame that is not
/// shown, and one that may be dropped
#[test]
fn a_simple_blocks_flags_are_given() {
    let flagged = |timecode: i16, flags: u8| {
        let mut data = vec![0x81];
        data.extend(timecode.to_be_bytes());
        data.push(flags);
        data.extend_from_slice(b"frame");
        Element::Data(SIMPLE_BLOCK, data)
    };
    let blocks = vec![
        flagged(0, 0x80),
        flagged(1, 0x08),
        flagged(2, 0x01),
        flagged(3, 0),
    ];
    let file = file_of_clusters(1_000_000, two_entries(), vec![cluster(0, blocks)]);
    let read = valid(&file).blocks();

    let packets = packets(&mut open(&file));
    for ((_, packet), block) in packets.iter().zip(&read) {
        let packet = packet.as_packet();
        let flags = (packet.keyframe, packet.invisible, packet.discardable);
        assert_eq!(flags, (block.keyframe, block.invisible, block.discardable));
    }
    let keyframes: Vec<bool> = read.iter().map(|block| block.keyframe).collect();
    assert_eq!(keyframes, [true, false, false, false]);
    assert!(read[1].invisible && read[2].discardable);
}

/// What a BlockGroup holds beside its Block (RFC 9559 5.1.3.5): every
/// BlockMore with its BlockAddID, which is 1 where it states none, the
/// DiscardPadding, the CodecState, and any other child as it is stored
#[test]
fn a_groups_other_children_are_given() {
    let more = |id: Option<u64>, additional: &[u8]| {
        let mut fields = Vec::from_iter(id.map(|id| Element::uint(BLOCK_ADD_ID, id)));
        fields.push(Element::Data(BLOCK_ADDITIONAL, additional.to_vec()));
        Element::Master(BLOCK_MORE, fields)
    };
    let additions = vec![more(None, b"of the default id"), more(Some(4), b"an rpu")];
    // ReferencePriority, which no field of a packet names
    let priority = Element::uint(0xFA, 3);
    let rest = vec![
        Element::Master(BLOCK_ADDITIONS, additions),
        Element::Data(DISCARD_PADDING, (-5_000_000i64).to_be_bytes().to_vec()),
        Element::Data(CODEC_STATE, b"a new state".to_vec()),
        priority.clone(),
        Element::Data(VOID, vec![0; 4]),
    ];
    let clusters = vec![cluster(
        0,
        vec![block_group(2, 0, b"audio", rest), frame(1, 0, true, b"v")],
    )];
    let file = file_of_clusters(1_000_000, two_entries(), clusters);
    let read = valid(&file).blocks();
    let block = &read[0];
    assert_eq!(block.additions.len(), 2);
    assert_eq!(block.others, [priority.bytes()]);

    let packets = packets(&mut open(&file));
    let packet = packets[0].1.as_packet();
    let additions: Vec<(u64, Vec<u8>)> = packet
        .additions
        .iter()
        .map(|(id, additional)| (id, additional.to_vec()))
        .collect();
    assert_eq!(additions, block.additions);
    assert_eq!(packet.additions.get(1), Some(&b"of the default id"[..]));
    assert_eq!(packet.additions.get(4), Some(&b"an rpu"[..]));
    assert_eq!(packet.discard_padding, block.discard_padding);
    assert_eq!(packet.discard_padding, Some(-5_000_000));
    assert_eq!(packet.codec_state.map(<[u8]>::to_vec), block.codec_state);
    assert_eq!(packet.unnamed_children, block.others.concat());

    // the SimpleBlock that follows has none of it
    let plain = packets[1].1.as_packet();
    assert_eq!(plain.additions.count(), 0);
    assert_eq!((plain.discard_padding, plain.codec_state), (None, None));
    assert!(plain.unnamed_children.is_empty() && plain.references.is_empty());
}

/// BlockAdditions that do not read as BlockMores cost their block its
/// additions and no more. That it is still given, without a warning, is
/// this crate's choice: the frame is whole
#[test]
fn additions_that_cannot_be_read_leave_the_block_without_them() {
    // a BlockMore that says it runs past its BlockAdditions
    let cut = Element::Data(BLOCK_ADDITIONS, vec![0xA6, 0x85, 0x01]);
    let clusters = vec![cluster(
        0,
        vec![
            block_group(1, 0, b"frame", vec![cut]),
            frame(1, 1, true, b"next"),
        ],
    )];
    let file = file_of_clusters(1_000_000, two_entries(), clusters);
    assert!(!Document::read(&file).violations.is_empty());

    let mut reader = open(&file);
    let packets = packets(&mut reader);
    let frames: Vec<&[u8]> = (packets.iter())
        .filter_map(|(_, packet)| packet.as_packet().frames.only())
        .collect();
    assert_eq!(frames, [&b"frame"[..], b"next"]);
    assert_eq!(packets[0].1.as_packet().additions.count(), 0);
    assert_eq!(reader.take_warnings(), []);
}

/// A lace whose sizes do not fit its block (RFC 9559 10.3) is damage: the
/// block is not given, and the read goes on at the next cluster
#[test]
fn a_lace_that_runs_past_its_block_is_damage() {
    let bad: [(&str, u8, &[u8]); 5] = [
        ("Xiph, no head", 1, &[]),
        ("Xiph, cut inside a size", 1, &[1, 255]),
        ("Xiph, a size past the end", 1, &[1, 9, 1, 2]),
        ("fixed, 3 bytes in 2 frames", 2, &[1, 1, 2, 3]),
        // 1 byte, then a difference of -2
        ("EBML, a size below 0", 3, &[2, 0x81, 0xBD, 1, 1]),
    ];
    for (name, lacing, payload) in bad {
        let clusters = vec![
            cluster(0, vec![laced_block(1, 0, lacing, payload)]),
            cluster(1000, vec![frame(1, 0, true, b"after")]),
        ];
        let file = file_of_clusters(1_000_000, two_entries(), clusters);
        let read = Document::read(&file).blocks();
        assert!(
            read[0].frames.is_empty(),
            "{name}: the oracle reads no frame"
        );

        let mut reader = open(&file);
        let packets = packets(&mut reader);
        let frames: Vec<&[u8]> = (packets.iter())
            .filter_map(|(_, packet)| packet.as_packet().frames.only())
            .collect();
        assert_eq!(frames, [b"after"], "{name}");
        let warnings = reader.take_warnings();
        assert!(
            matches!(warnings[..], [Warning::Damaged { .. }]),
            "{name}: {warnings:?}"
        );
    }
}

/// A Segment of known size ends where its size says (RFC 8794 6: the
/// Element Data Size is the length of the Element Data). What follows it
/// is no part of it, and the read ends there without a warning
#[test]
fn the_read_ends_where_the_segment_does() {
    let mut file = file_with(Some("A title"), Vec::new(), matroska);
    let read = read_by_the_oracle(&file, 1_000_000);
    // not an element
    file.extend([0, 0, 0, 0]);

    let mut reader = open(&file);
    let packets = packets(&mut reader);
    let given: Vec<Given> = (packets.iter())
        .map(|(track, packet)| given(*track, &packet.as_packet()))
        .collect();
    assert_eq!(given, read);
    assert_eq!(reader.take_warnings(), []);
}

/// A ContentEncodings of one ContentCompression of `algorithm` over the
/// parts `scope` names, with `settings` when given
fn compression(scope: u64, algorithm: u64, settings: Option<&[u8]>) -> Element {
    let mut fields = vec![Element::uint(CONTENT_COMP_ALGO, algorithm)];
    fields.extend(settings.map(|s| Element::Data(CONTENT_COMP_SETTINGS, s.to_vec())));
    let encoding = vec![
        Element::uint(CONTENT_ENCODING_SCOPE, scope),
        Element::Master(CONTENT_COMPRESSION, fields),
    ];

    Element::Master(
        CONTENT_ENCODINGS,
        vec![Element::Master(CONTENT_ENCODING, encoding)],
    )
}

/// RFC 9559 5.1.4.1.31: a track's frames, and its CodecPrivate where the
/// scope says so, are stored compressed. The reader gives them as the
/// codec wrote them, under an entry that names no encoding any more
#[test]
fn compressed_frames_come_out_plain_under_an_entry_that_fits_them() {
    let private = b"the private data of the codec";
    // zlib over the frames and the CodecPrivate: scope 1 + 2
    let deflated = vec![
        compression(3, 0, None),
        Element::Data(CODEC_PRIVATE, zlib(private)),
    ];
    // header stripping, algorithm 3: the settings are the bytes each frame
    // lost at its start
    let stripped = vec![
        compression(1, 3, Some(b"\x00\x00\x01")),
        Element::Data(CODEC_PRIVATE, private.to_vec()),
    ];
    let entries = vec![
        entry(1, 101, 17, "S_HDMV/PGS", deflated),
        entry(2, 102, 2, "A_AC3", stripped),
    ];
    let clusters = vec![cluster(
        0,
        vec![
            frame(1, 0, true, &zlib(b"a subtitle picture")),
            frame(2, 0, true, b"the rest of a frame"),
        ],
    )];
    let file = file_of_clusters(1_000_000, entries, clusters);
    valid(&file);

    let mut reader = open(&file);
    for entry in reader.tracks() {
        assert_eq!(entry.child(CONTENT_ENCODINGS), None);
        assert_eq!(entry.codec_private(), Some(&private[..]));
    }
    let frames: Vec<Vec<u8>> = (packets(&mut reader).iter())
        .map(|(_, packet)| packet.as_packet().frames.only().unwrap().to_vec())
        .collect();
    assert_eq!(frames[0], b"a subtitle picture");
    assert_eq!(frames[1], b"\x00\x00\x01the rest of a frame");

    // kept as stored: the frames and the entry are the file's
    let mut reader = open(&file);
    reader.keep_encodings(&[1, 2]);
    let stored = valid(&file);
    let entries: Vec<_> = (stored.first("Tracks").unwrap())
        .all("TrackEntry")
        .collect();
    for (entry, stored) in reader.tracks().iter().zip(entries) {
        assert_eq!(entry.data(), stored.bytes(&file));
    }
    let frames: Vec<Vec<u8>> = (packets(&mut reader).iter())
        .map(|(_, packet)| packet.as_packet().frames.only().unwrap().to_vec())
        .collect();
    assert_eq!(frames[0], zlib(b"a subtitle picture"));
    assert_eq!(frames[1], b"the rest of a frame");
}

/// A compression the reader cannot undo leaves the track as the file has
/// it. Its packets are given once the caller keeps its encodings, and not
/// before, so no plain entry is ever paired with stored frames
#[test]
fn a_track_the_reader_cannot_decode_is_given_only_as_stored() {
    // bzlib, algorithm 1
    let entries = vec![
        entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
        entry(2, 102, 2, "A_AC3", vec![compression(1, 1, None)]),
    ];
    let clusters = vec![cluster(
        0,
        vec![frame(1, 0, true, b"video"), frame(2, 0, true, b"bzlib")],
    )];
    let file = file_of_clusters(1_000_000, entries, clusters);
    valid(&file);

    let mut reader = open(&file);
    assert!(reader.tracks()[1].child(CONTENT_ENCODINGS).is_some());
    assert_eq!(
        reader.next_packet().unwrap().map(|(track, _)| track),
        Some(1)
    );
    let refused = reader.next_packet().unwrap_err().to_string();
    assert!(refused.contains("track 2"), "{refused}");

    let mut reader = open(&file);
    reader.keep_encodings(&[2]);
    assert_eq!(packets(&mut reader).len(), 2);

    // and it is no trouble to a caller that does not read the track
    let mut reader = open(&file);
    reader.read_tracks(&[1]);
    assert_eq!(packets(&mut reader).len(), 1);
}

/// RFC 9559 11.2: a frame's time "SHOULD NOT be negative", and a block's
/// own time may make it so: 40 ticks before a cluster at 0. That the
/// reader then moves every time later by what the earliest block lacks,
/// and says by how much, is this crate's choice, and mkvmerge's
#[test]
fn a_block_before_0_moves_every_time_later() {
    let clusters = vec![
        cluster(
            0,
            vec![frame(2, -40, true, b"early"), frame(1, 0, true, b"v0")],
        ),
        cluster(1000, vec![frame(1, 0, true, b"v1000")]),
    ];
    let file = file_of_clusters(500_000, two_entries(), clusters);
    let mut reader = open(&file);
    assert_eq!(reader.moved_by().unwrap(), Duration::from_millis(20));
    let times: Vec<Duration> = (packets(&mut reader).iter())
        .map(|(_, p)| p.as_packet().time)
        .collect();
    let millis = Duration::from_millis;
    assert_eq!(times, [millis(0), millis(20), millis(520)]);

    // a file without such a block keeps its times
    let file = file_with(Some("A title"), Vec::new(), matroska);
    assert_eq!(open(&file).moved_by().unwrap(), Duration::ZERO);
}

/// A block lies at most 32,768 ticks before its cluster (RFC 9559 10.2: a
/// signed 16-bit time), so a move by that much needs no look at the
/// clusters. A caller that takes the move off again has the file's times
#[test]
fn the_furthest_move_needs_no_look_and_gives_the_files_times_back() {
    let clusters = vec![
        cluster(
            0,
            vec![frame(2, -40, true, b"early"), frame(1, 0, true, b"v0")],
        ),
        cluster(1000, vec![frame(1, 0, true, b"v1000")]),
    ];
    // Tags behind the clusters are what `open` reads last, so the read of
    // the packets has to find the first cluster on its own
    let mut segment = vec![info_of(500_000), Element::Master(TRACKS, two_entries())];
    segment.extend(clusters);
    segment.push(tags());
    let file = matroska(segment);
    let mut reader = open(&file);
    assert!(reader.tags().is_some());
    let most = reader.move_by_the_most();
    assert_eq!(most, Duration::from_nanos(32_768 * 500_000));
    assert_eq!(reader.moved_by().unwrap(), most);
    let nanos = |time: Duration| i64::try_from(time.as_nanos()).unwrap();
    let times: Vec<i64> = (packets(&mut reader).iter())
        .map(|(_, p)| nanos(p.as_packet().time) - nanos(most))
        .collect();
    assert_eq!(times, [-20_000_000, 0, 500_000_000]);
}

/// A Segment and its clusters may be of unknown size (RFC 9559 5.1 and
/// 5.1.3), and a cluster then ends where an element starts that cannot be
/// its child (RFC 8794 6.2)
#[test]
fn clusters_of_unknown_size_are_read_by_both_readers() {
    let unsized_cluster = |timestamp: u64, blocks: Vec<Element>| {
        let mut fields = vec![Element::uint(0xE7, timestamp)];
        fields.extend(blocks);
        Element::Unsized(CLUSTER, fields)
    };
    let mut segment = vec![info_of(1_000_000), Element::Master(TRACKS, two_entries())];
    segment.push(unsized_cluster(
        0,
        vec![frame(1, 0, true, b"v0"), frame(2, 3, true, b"a3")],
    ));
    segment.push(unsized_cluster(1000, vec![frame(1, 0, true, b"v1000")]));
    // the Cues end the last cluster
    let mut sized = segment.clone();
    sized.push(Element::Master(CUES, vec![cue_point(0, 1, 0, None)]));
    for file in [unsized_segment(segment), matroska(sized)] {
        let read = read_by_the_oracle_of_any(&file, 1_000_000);
        assert_eq!(read.len(), 3);
        assert_eq!(all_given(&file), read);
        assert_eq!(stream_given(&file), read);
    }
}

/// `read_by_the_oracle` of a file that may break a rule this test is not
/// about, such as a cue that names no cluster
fn read_by_the_oracle_of_any(file: &[u8], scale: u64) -> Vec<Given> {
    let as_given = |block: &Block| Given {
        track: block.track,
        time: Duration::from_nanos(u64::try_from(block.time).unwrap() * scale),
        keyframe: block.keyframe,
        frames: block.frames.clone(),
    };

    Document::read(file).blocks().iter().map(as_given).collect()
}

/// Every packet a stream of `bytes` gives
fn stream_given(bytes: &[u8]) -> Vec<Given> {
    let mut stream = MatroskaStream::open(bytes).unwrap();
    let mut all = Vec::new();
    while let Some((track, packet)) = stream.next_packet().unwrap() {
        all.push(given(track, &packet));
    }
    all
}

/// A stream is read once from its start, and gives what the same bytes
/// give as a file: its Info, its entries and each block. What follows its
/// clusters is passed over
#[test]
fn a_stream_gives_what_the_file_of_its_bytes_gives() {
    let file = file_with(Some("A title"), vec![chapters(), tags()], matroska);
    let read = read_by_the_oracle(&file, 1_000_000);
    assert_eq!(stream_given(&file), read);

    let stream = MatroskaStream::open(&file[..]).unwrap();
    let reader = open(&file);
    assert_eq!(stream.info(), reader.info());
    assert_eq!(stream.tracks(), reader.tracks());
    assert_eq!(stream.chapters(), reader.chapters());
    assert_eq!(stream.tags(), reader.tags());
}

/// `next_frames` gives the frames of the packet that `next_packet` gives
/// next, and leaves the packet to be given. After the last packet it gives
/// none
#[test]
fn a_stream_shows_the_next_packets_frames_and_leaves_the_packet() {
    let file = file_with(Some("A title"), Vec::new(), matroska);
    let read = read_by_the_oracle(&file, 1_000_000);
    let mut stream = MatroskaStream::open(&file[..]).unwrap();
    let shown = |stream: &mut MatroskaStream<&[u8]>| {
        let frames = stream.next_frames().unwrap();
        frames.map(|frames| frames.iter().map(<[u8]>::to_vec).collect::<Vec<_>>())
    };

    for block in &read {
        assert_eq!(shown(&mut stream).as_ref(), Some(&block.frames));
        assert_eq!(
            shown(&mut stream).as_ref(),
            Some(&block.frames),
            "a second look"
        );
        let (track, packet) = stream.next_packet().unwrap().unwrap();
        assert_eq!(given(track, &packet), *block);
    }

    assert_eq!(shown(&mut stream), None);
}

/// A pipe gives no second look, so a stream that ends inside an element
/// fails, where a file ends its tracks with a warning
#[test]
fn a_stream_that_ends_inside_a_block_fails() {
    let file = file_with(Some("A title"), Vec::new(), unsized_segment);
    let last_frame = file.windows(10).rposition(|w| w == b"video 1040");
    let cut = &file[..last_frame.unwrap() + 4];

    let mut stream = MatroskaStream::open(cut).unwrap();
    let mut read = 0;
    let failure = loop {
        match stream.next_packet() {
            Ok(Some(_)) => read += 1,
            Ok(None) => panic!("the stream ended without a failure"),
            Err(error) => break error.to_string(),
        }
    };
    assert_eq!(read, 6, "every whole block ahead of the cut");
    assert!(failure.contains("ends inside"), "{failure}");
}

/// A file that ends inside a block gives every whole block ahead of the
/// cut, and warns of where it ends
#[test]
fn a_file_cut_short_gives_its_whole_blocks_and_a_warning() {
    let file = file_with(Some("A title"), Vec::new(), unsized_segment);
    let whole = read_by_the_oracle(&file, 1_000_000);
    let last_frame = file.windows(10).rposition(|w| w == b"video 1040");
    let cut = &file[..last_frame.unwrap() + 4];

    let mut reader = open(cut);
    let packets = packets(&mut reader);
    let given: Vec<Given> = (packets.iter())
        .map(|(track, packet)| given(*track, &packet.as_packet()))
        .collect();
    assert_eq!(given, whole[..6]);
    let warnings = reader.take_warnings();
    let [Warning::CutShort { at }] = warnings[..] else {
        panic!("{warnings:?}");
    };
    // the element the file ends in is the last SimpleBlock
    assert_eq!(cut[at as usize], 0xA3);
    assert!(warnings[0].to_string().contains(&at.to_string()));
    assert_eq!(reader.take_warnings(), []);
}

/// Damage inside a cluster costs that cluster's later blocks and no more:
/// the read goes on at the next cluster, and warns of both places
#[test]
fn damage_is_passed_over_to_the_next_cluster_with_a_warning() {
    let clusters = vec![
        cluster(
            0,
            vec![frame(1, 0, true, b"v0"), frame(1, 40, false, b"v40")],
        ),
        cluster(1000, vec![frame(1, 0, true, b"v1000")]),
        cluster(2000, vec![frame(1, 0, true, b"v2000")]),
    ];
    let good = file_of_clusters(1_000_000, two_entries(), clusters);
    let document = valid(&good);
    let starts: Vec<usize> = (document.segment.all("Cluster"))
        .map(|cluster| cluster.at)
        .collect();
    let whole = read_by_the_oracle(&good, 1_000_000);

    // the second block of the first cluster says it has more bytes than
    // its cluster
    let mut file = good.clone();
    let second = good.windows(3).position(|w| w == b"v40").unwrap() - 5;
    assert_eq!(file[second], 0x87, "the SimpleBlock's size, 7 bytes");
    file[second] = 0xFE;

    let mut reader = open(&file);
    let packets = packets(&mut reader);
    let given: Vec<Given> = (packets.iter())
        .map(|(track, packet)| given(*track, &packet.as_packet()))
        .collect();
    assert_eq!(given, [&whole[..1], &whole[2..]].concat());
    let warnings = reader.take_warnings();
    let [Warning::Damaged { at, resumed_at, .. }] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert_eq!(*at as usize, second - 1, "where the damaged block starts");
    assert_eq!(resumed_at.map(|at| at as usize), Some(starts[1]));
}

/// The reader gives the packets of the tracks it is asked for alone, and
/// counts how far into the file it has read
#[test]
fn only_the_tracks_asked_for_are_given() {
    let file = file_with(Some("A title"), Vec::new(), matroska);
    let whole = read_by_the_oracle(&file, 1_000_000);
    let audio: Vec<Given> = whole.iter().filter(|g| g.track == 2).cloned().collect();

    let mut reader = open(&file);
    reader.read_tracks(&[2]);
    let mut given_packets = Vec::new();
    let mut at = reader.position();
    while let Some((track, packet)) = reader.next_packet().unwrap() {
        given_packets.push(given(track, &packet));
        assert!(reader.position() > at, "each packet lies further on");
        at = reader.position();
    }
    assert_eq!(given_packets, audio);
    assert!(reader.position() <= reader.len());
    assert_eq!(reader.len(), file.len() as u64);
}

/// `next_time` tells the time of the packet that comes next, and leaves
/// it to be given
#[test]
fn the_next_time_is_that_of_the_next_packet() {
    let file = file_with(Some("A title"), Vec::new(), matroska);
    let mut reader = open(&file);
    let mut count = 0;
    while let Some(time) = reader.next_time().unwrap() {
        assert_eq!(reader.next_time().unwrap(), Some(time));
        let (_, packet) = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.time, time);
        count += 1;
    }
    assert_eq!(count, 7);
    assert!(reader.next_packet().unwrap().is_none());
}

/// What a file holds beside its blocks: Info (RFC 9559 5.1.2), the entries
/// in their order, Chapters, the Tags, and each attached file with where
/// its data lies
#[test]
fn a_file_gives_its_info_its_entries_and_what_else_it_holds() {
    let uuid = [7u8; 16];
    // 2001-01-01 is where DateUTC counts from, in nanoseconds (RFC 8794 7.6)
    let date = 86_400_000_000_000i64;
    let info = Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 500_000),
            text(TITLE, "A title"),
            text(MUXING_APP, "a library 1.0"),
            text(WRITING_APP, "an app 1.0"),
            Element::Data(DURATION, 3000f32.to_be_bytes().to_vec()),
            Element::Data(DATE_UTC, date.to_be_bytes().to_vec()),
            Element::Data(SEGMENT_UUID, uuid.to_vec()),
        ],
    );
    let middle = vec![attachments(), chapters(), tags()];
    let file = file_of(info, tracks(), middle, 0, matroska, plain);
    let document = valid(&file);

    let mut reader = open(&file);
    assert_eq!(reader.doc_type(), DocType::Matroska);
    let read = reader.info();
    assert_eq!(read.title.as_deref(), Some("A title"));
    assert_eq!(read.timestamp_scale, 500_000);
    assert_eq!(read.muxing_app.as_deref(), Some("a library 1.0"));
    assert_eq!(read.writing_app.as_deref(), Some("an app 1.0"));
    // Duration counts in ticks, as a float (RFC 9559 5.1.2.10)
    assert_eq!(read.duration, Some(Duration::from_millis(1500)));
    let day_2 = UNIX_EPOCH + Duration::from_secs(978_307_200 + 86_400);
    assert_eq!(read.date, Some(day_2));
    assert_eq!(read.segment_uuid, Some(uuid));

    let entries: Vec<_> = (document.first("Tracks").unwrap())
        .all("TrackEntry")
        .collect();
    assert_eq!(reader.tracks().len(), 2);
    for (entry, stored) in reader.tracks().iter().zip(entries) {
        assert_eq!(entry.data(), stored.bytes(&file));
        assert_eq!(entry.number(), stored.uint_of("TrackNumber", &file));
        assert_eq!(entry.uid(), stored.uint_of("TrackUID", &file));
    }
    let stored = document.first("Chapters").unwrap().bytes(&file);
    assert_eq!(
        reader.chapters().map(|chapters| chapters.data()),
        Some(stored)
    );
    let stored = document.first("Tags").unwrap().bytes(&file);
    assert_eq!(reader.tags().map(|tags| tags.data()), Some(stored));

    let files: Vec<_> = (document.first("Attachments").unwrap())
        .all("AttachedFile")
        .collect();
    let attached = reader.attachments().to_vec();
    assert_eq!(attached.len(), 2);
    for (n, (attached, stored)) in attached.iter().zip(files).enumerate() {
        assert_eq!(attached.place, n as u64 + 1);
        assert_eq!(attached.name, stored.text_of("FileName", &file));
        assert_eq!(attached.media_type, stored.text_of("FileMediaType", &file));
        assert_eq!(attached.uid, stored.uint_of("FileUID", &file));
        let data = stored.child("FileData").unwrap().bytes(&file);
        let mut copied = Vec::new();
        reader.copy_attachment(attached, &mut copied).unwrap();
        assert_eq!(copied, data);
    }

    // the packets come as if no attachment had been read in between
    let (_, first) = reader.next_packet().unwrap().unwrap();
    let first = first.to_buf();
    reader
        .copy_attachment(&attached[1], &mut Vec::new())
        .unwrap();
    let mut all = vec![given(1, &first.as_packet())];
    while let Some((track, packet)) = reader.next_packet().unwrap() {
        all.push(given(track, &packet));
    }
    assert_eq!(all, read_by_the_oracle(&file, 500_000));
}

/// Chapters and Tags that do not read cost the file's blocks nothing: the
/// reader leaves them out, says so, and gives every packet
#[test]
fn chapters_and_tags_that_cannot_be_read_are_left_out_with_a_warning() {
    // an EditionEntry, and a Tag, that say they run past their parent
    let bad_chapters = Element::Data(CHAPTERS, vec![0x45, 0xB9, 0x88, 1, 2]);
    let bad_tags = Element::Data(TAGS, vec![0x73, 0x73, 0x88, 1, 2]);
    let middle = vec![bad_chapters, bad_tags];
    let file = file_with(Some("A title"), middle, matroska);
    let document = Document::read(&file);
    assert!(!document.violations.is_empty());
    let whole = read_by_the_oracle_of_any(&file, 1_000_000);

    let mut reader = open(&file);
    assert_eq!((reader.chapters(), reader.tags()), (None, None));
    assert_eq!(reader.tracks().len(), 2);
    let warnings = reader.take_warnings();
    let left_out: Vec<(u32, usize)> = (warnings.iter())
        .filter_map(|warning| match warning {
            Warning::LeftOut { id, at, .. } => Some((*id, *at as usize)),
            _ => None,
        })
        .collect();
    let at = |name| document.first(name).unwrap().at;
    assert_eq!(left_out, [(CHAPTERS, at("Chapters")), (TAGS, at("Tags"))]);

    let packets = packets(&mut reader);
    let given: Vec<Given> = (packets.iter())
        .map(|(track, packet)| given(*track, &packet.as_packet()))
        .collect();
    assert_eq!(given, whole);
}

/// The DocType tells a WebM file from a Matroska one (RFC 8794 11.2.6)
#[test]
fn a_webm_file_says_so() {
    let webm = [
        ebml_header("webm", 4, 8),
        Element::Wide(SEGMENT, vec![info_of(1_000_000)]),
    ];
    let file: Vec<u8> = webm.iter().flat_map(Element::bytes).collect();
    assert_eq!(open(&file).doc_type(), DocType::WebM);
}
