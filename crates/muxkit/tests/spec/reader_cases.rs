//! More cases of the readers, each a rule that a reader could break and
//! still read the plain files of the other tests

use std::cell::Cell;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::rc::Rc;
use std::time::Duration;

use muxkit::testing::{Element, block, ebml_header, matroska, seek_head, tag, track_entry, zlib};
use muxkit::{MatroskaFile, MatroskaStream, PacketBuf, Warning};

const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const TRACKS: u32 = 0x1654_AE6B;
const DEFAULT_DURATION: u32 = 0x23_E383;
const CODEC_PRIVATE: u32 = 0x63A2;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const BLOCK_ADDITIONS: u32 = 0x75A1;
const BLOCK_MORE: u32 = 0xA6;
const BLOCK_ADDITIONAL: u32 = 0xA5;
const CODEC_STATE: u32 = 0xA4;
const TAGS: u32 = 0x1254_C367;
const CRC_32: u32 = 0xBF;

fn info(scale: Option<u64>) -> Element {
    let mut fields = Vec::from_iter(scale.map(|scale| Element::uint(TIMESTAMP_SCALE, scale)));
    fields.push(Element::Data(0x4D80, b"a library 1.0".to_vec()));
    fields.push(Element::Data(0x5741, b"an app 1.0".to_vec()));
    Element::Master(INFO, fields)
}

fn entry(number: u64, rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(0x83, 2),
        Element::Data(0x86, b"A_AC3".to_vec()),
    ];
    fields.extend(rest);
    track_entry(number, 100 + number, fields)
}

fn tracks() -> Element {
    Element::Master(TRACKS, vec![entry(1, Vec::new()), entry(2, Vec::new())])
}

fn frame(track: u64, timecode: i16, data: &[u8]) -> Element {
    Element::Data(SIMPLE_BLOCK, block(track, timecode, 0x80, data))
}

fn group(track: u64, timecode: i16, flags: u8, data: &[u8], rest: Vec<Element>) -> Element {
    let mut children = vec![Element::Data(BLOCK, block(track, timecode, flags, data))];
    children.extend(rest);
    Element::Master(BLOCK_GROUP, children)
}

fn cluster(timestamp: u64, blocks: Vec<Element>) -> Element {
    let mut children = vec![Element::uint(TIMESTAMP, timestamp)];
    children.extend(blocks);
    Element::Master(CLUSTER, children)
}

fn file(entries: Element, clusters: Vec<Element>) -> Vec<u8> {
    matroska([vec![info(Some(1_000_000)), entries], clusters].concat())
}

fn packets(file: &[u8]) -> (Vec<(u64, PacketBuf)>, Vec<Warning>) {
    let mut reader = MatroskaFile::open(Cursor::new(file)).unwrap();
    let mut packets = Vec::new();
    while let Some((track, packet)) = reader.next_packet().unwrap() {
        packets.push((track, packet.to_buf()));
    }
    (packets, reader.take_warnings())
}

fn compressed(scope: u64) -> Element {
    Element::Master(
        0x6D80,
        vec![Element::Master(
            0x6240,
            vec![
                Element::uint(0x5032, scope),
                Element::Master(0x5034, vec![Element::uint(0x4254, 0)]),
            ],
        )],
    )
}

/// RFC 9559 10.3.2 to 10.3.4: a lace holds the
/// "Lacing size of each frame except the last one". A lace of one frame
/// has no size, in any lacing, and is still a lace.
#[test]
fn a_lace_of_one_frame_codes_no_size() {
    for lacing in [0x02u8, 0x04, 0x06] {
        let laced = Element::Data(SIMPLE_BLOCK, block(1, 0, 0x80 | lacing, &[0, 0x81, 5]));
        let (packets, warnings) = packets(&file(tracks(), vec![cluster(0, vec![laced])]));
        assert_eq!(warnings, [], "lacing {lacing:#x}");
        let packet = packets[0].1.as_packet();
        let frames: Vec<&[u8]> = packet.frames.iter().collect();
        assert_eq!(frames, [&[0x81, 5][..]], "lacing {lacing:#x}");
        assert!(packet.frames.is_laced() && packet.frames.only().is_none());
    }
}

/// RFC 9559 5.1.4.1.13: DefaultDuration is the "Number
/// of nanoseconds per frame". A lace of three frames lasts three of them,
/// and a BlockDuration counts over it (5.1.3.5.3).
#[test]
fn a_lace_lasts_the_default_duration_of_each_frame_unless_it_states_its_own() {
    let default = Element::uint(DEFAULT_DURATION, 32_000_000);
    let entries = Element::Master(TRACKS, vec![entry(1, vec![default])]);
    let lace = [2, b'a', b'a', b'b', b'b', b'c', b'c'];
    let blocks = vec![
        Element::Data(SIMPLE_BLOCK, block(1, 0, 0x80 | 0x04, &lace)),
        group(1, 96, 0x04, &lace, vec![Element::uint(BLOCK_DURATION, 50)]),
    ];
    let (packets, _) = packets(&file(entries, vec![cluster(0, blocks)]));
    let first = packets[0].1.as_packet();
    assert_eq!(first.duration, Some(Duration::from_millis(96)));
    assert!(!first.keep_duration);
    let second = packets[1].1.as_packet();
    assert_eq!(second.duration, Some(Duration::from_millis(50)));
    assert!(second.keep_duration);
}

/// RFC 9559 5.1.2.9: TimestampScale's default is
/// 1000000 and its range is "not 0".
#[test]
fn the_default_scale_is_a_millisecond_and_a_scale_of_0_is_none() {
    let clusters = vec![cluster(1000, vec![frame(1, 5, b"a")])];
    let no_scale = matroska([vec![info(None), tracks()], clusters.clone()].concat());
    let mut reader = MatroskaFile::open(Cursor::new(&no_scale[..])).unwrap();
    assert_eq!(reader.info().timestamp_scale, 1_000_000);
    let (_, packet) = reader.next_packet().unwrap().unwrap();
    assert_eq!(packet.time, Duration::from_millis(1005));

    // a scale of 0 is none. The file is broken, and neither reader opens it
    let zero = matroska([vec![info(Some(0)), tracks()], clusters].concat());
    assert!(MatroskaFile::open(Cursor::new(&zero[..])).is_err());
    assert!(MatroskaStream::open(&zero[..]).is_err());
}

/// The plan's bound: a block lies before 0 only in a cluster whose
/// Timestamp is under 32,768 ticks, and not only in the first cluster or
/// the first block.
#[test]
fn a_block_before_0_in_a_later_cluster_moves_the_times() {
    let clusters = vec![
        cluster(100, vec![frame(1, 0, b"a")]),
        cluster(200, vec![frame(1, 0, b"b"), frame(2, -300, b"early")]),
        cluster(40_000, vec![frame(1, 0, b"far")]),
    ];
    let file = file(tracks(), clusters);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.moved_by().unwrap(), Duration::from_millis(100));
    let mut times = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        times.push(packet.time.as_millis());
    }
    assert_eq!(times, [200, 300, 0, 40_100]);
}

/// RFC 9559 5.1.8: Tags has no maxOccurs, so a Segment
/// may hold several.
#[test]
fn the_tags_of_every_tags_element_are_given() {
    let one = tag(Vec::new(), &[("TITLE", "one")]);
    let two = tag(Vec::new(), &[("ARTIST", "two")]);
    let segment = vec![
        info(Some(1_000_000)),
        tracks(),
        Element::Master(TAGS, vec![one.clone()]),
        Element::Master(TAGS, vec![two.clone()]),
        cluster(0, vec![frame(1, 0, b"a")]),
    ];
    let file = matroska(segment);
    let reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let expected = [one.bytes(), two.bytes()].concat();
    assert_eq!(reader.tags().map(|tags| tags.data()), Some(&expected[..]));
}

/// RFC 9559 10.1: a Block's header has no
/// discardable bit, which only a SimpleBlock's has (10.2).
#[test]
fn a_block_in_a_group_is_not_discardable() {
    let blocks = vec![group(1, 0, 0x01, b"a", Vec::new())];
    let (packets, _) = packets(&file(tracks(), vec![cluster(0, blocks)]));
    assert!(!packets[0].1.as_packet().discardable);
}

/// `MatroskaStream`'s doc: a stream that is damaged fails.
#[test]
fn a_damaged_stream_fails() {
    let bad_lace = Element::Data(SIMPLE_BLOCK, block(1, 0, 0x80 | 0x04, &[1, 1, 2, 3]));
    let parts = [
        ebml_header("matroska", 4, 8),
        Element::Unsized(
            SEGMENT,
            vec![info(Some(1_000_000)), tracks(), cluster(0, vec![bad_lace])],
        ),
    ];
    let stream: Vec<u8> = parts.iter().flat_map(Element::bytes).collect();
    let mut reader = MatroskaStream::open(&stream[..]).unwrap();
    assert!(reader.next_packet().is_err());
}

/// RFC 8794 6.2: a new Root Element or EBML
/// Header ends the document. The blocks of a second Segment are no part of
/// the first.
#[test]
fn a_second_segment_ends_the_read() {
    let first = vec![
        info(Some(1_000_000)),
        tracks(),
        cluster(0, vec![frame(1, 0, b"one")]),
    ];
    let second = vec![
        info(Some(1_000_000)),
        tracks(),
        cluster(0, vec![frame(1, 0, b"two")]),
    ];
    let parts = [
        ebml_header("matroska", 4, 8),
        Element::Unsized(SEGMENT, first),
        Element::Unsized(SEGMENT, second),
    ];
    let both: Vec<u8> = parts.iter().flat_map(Element::bytes).collect();
    let (packets, warnings) = packets(&both);
    assert_eq!(packets.len(), 1);
    assert_eq!(warnings, []);
}

/// A block that names a track without an entry is no block of the file's
/// tracks.
#[test]
fn a_block_of_a_track_without_an_entry_is_passed_over() {
    let blocks = vec![frame(9, 0, b"no entry"), frame(1, 0, b"a")];
    let (packets, warnings) = packets(&file(tracks(), vec![cluster(0, blocks)]));
    let given: Vec<u64> = packets.iter().map(|(track, _)| *track).collect();
    assert_eq!(given, [1]);
    assert_eq!(warnings, []);
}

/// A file that ends inside the header of a block, and inside a block of a
/// track nobody reads, ends there with the warning of a cut, at the block.
#[test]
fn a_cut_inside_a_header_or_a_block_nobody_reads_is_a_cut_at_that_block() {
    let last = frame(2, 9, &[0x55; 300]);
    let whole = file(
        tracks(),
        vec![cluster(0, vec![frame(1, 0, b"a"), last.clone()])],
    );
    let last_at = whole.len() - last.bytes().len();
    // one byte into the block's header, and 100 bytes into its frame
    for cut in [last_at + 1, last_at + 100] {
        let mut reader = MatroskaFile::open(Cursor::new(&whole[..cut])).unwrap();
        reader.read_tracks(&[1]);
        let mut count = 0;
        while reader.next_packet().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 1);
        let at = last_at as u64;
        assert_eq!(
            reader.take_warnings(),
            [Warning::CutShort { at }],
            "cut at {cut}"
        );
    }
}

/// The look for the next cluster takes one that starts with a CRC-32 (RFC
/// 9559 6.2, where a CRC-32 comes first), and no Cluster ID that a frame
/// happens to hold.
#[test]
fn the_read_goes_on_at_a_true_cluster_past_damage() {
    // a frame that holds a Cluster's ID, a size, and a SimpleBlock's header
    let decoy = [0x1F, 0x43, 0xB6, 0x75, 0x85, 0xA3, 0x83, 0x81, 0, 0];
    let bad_lace = Element::Data(SIMPLE_BLOCK, block(1, 0, 0x80 | 0x04, &[1, 1, 2, 3]));
    let checked = Element::Master(
        CLUSTER,
        vec![
            Element::Data(CRC_32, vec![0; 4]),
            Element::uint(TIMESTAMP, 1000),
            frame(1, 0, b"after"),
        ],
    );
    let clusters = vec![
        cluster(0, vec![bad_lace, frame(1, 5, &decoy)]),
        checked.clone(),
    ];
    let file = file(tracks(), clusters);
    let checked_at = (file.len() - checked.bytes().len()) as u64;
    let (packets, warnings) = packets(&file);
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].1.as_packet().frames.only(), Some(&b"after"[..]));
    let [Warning::Damaged { resumed_at, .. }] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert_eq!(*resumed_at, Some(checked_at));
}

/// A Cluster holds no Cluster (RFC 9559, 5.1.3). One that starts inside a
/// cluster says that the size of the cluster it starts in is damaged. The
/// read goes on with it and warns that nothing is left out, whether the
/// damaged size ends inside it or behind it. No block is lost
#[test]
fn a_cluster_that_starts_inside_a_cluster_of_a_damaged_size_is_read() {
    let clusters = vec![
        cluster(0, vec![frame(1, 0, b"first")]),
        cluster(1000, vec![frame(1, 0, b"second")]),
        cluster(2000, vec![frame(1, 0, b"third")]),
    ];
    let [first, second, third] = [0, 1, 2].map(|n| clusters[n].bytes().len());
    let whole = file(tracks(), clusters);
    let second_at = whole.len() - third - second;
    let first_at = second_at - first;
    assert_eq!(whole[first_at..first_at + 4], [0x1F, 0x43, 0xB6, 0x75]);

    // the first cluster says it ends inside the second, then behind it
    for more in [4, second] {
        let mut damaged = whole.clone();
        damaged[first_at + 4] += more as u8;

        let (packets, warnings) = packets(&damaged);
        let frames: Vec<&[u8]> = (packets.iter())
            .map(|(_, packet)| packet.as_packet().frames.only().unwrap())
            .collect();
        assert_eq!(frames, [&b"first"[..], b"second", b"third"], "{more}");
        let [Warning::DamagedSize { at, .. }] = &warnings[..] else {
            panic!("{more}: {warnings:?}");
        };
        assert_eq!(*at, second_at as u64, "{more}");
    }
}

/// `segment`, the data of a Segment, behind an EBML header and the
/// Segment's ID and a size of eight bytes, which states `size`
fn in_a_segment_of_size(segment: &[u8], size: u64) -> Vec<u8> {
    let mut file = ebml_header("matroska", 4, 8).bytes();
    file.extend([0x18, 0x53, 0x80, 0x67, 0x01]);
    file.extend(&size.to_be_bytes()[1..]);
    file.extend_from_slice(segment);
    file
}

/// Where the Segment's data starts in a file of `in_a_segment_of_size`
fn segment_data_at() -> u64 {
    ebml_header("matroska", 4, 8).bytes().len() as u64 + 12
}

/// The frames of `packets`, each a packet of one frame
fn frames_of(packets: &[(u64, PacketBuf)]) -> Vec<Vec<u8>> {
    (packets.iter())
        .map(|(_, packet)| packet.as_packet().frames.only().unwrap().to_vec())
        .collect()
}

/// Two clusters of three frames, of the tracks of `tracks`
fn two_clusters() -> Vec<Element> {
    vec![
        cluster(0, vec![frame(1, 0, b"a"), frame(2, 0, b"b")]),
        cluster(1000, vec![frame(1, 0, b"c")]),
    ]
}

/// Bytes that are no element ahead of Info, in a file without a SeekHead,
/// are passed over to the next element of a Segment: Info here. The read
/// warns, with where it went on, and gives every block. ffprobe 8 gives
/// every packet of such a file [measured]
#[test]
fn bytes_that_are_no_element_ahead_of_info_are_passed_over_with_a_warning() {
    let junk = vec![0x0A; 134];
    let head = [info(Some(1_000_000)), tracks()];
    let mut segment = junk.clone();
    segment.extend(head.iter().chain(&two_clusters()).flat_map(Element::bytes));
    let file = in_a_segment_of_size(&segment, segment.len() as u64);

    let (packets, warnings) = packets(&file);
    assert_eq!(frames_of(&packets), [b"a", b"b", b"c"]);
    let junk_at = segment_data_at();
    let info_at = junk_at + junk.len() as u64;
    let [Warning::Damaged { at, resumed_at, .. }] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert_eq!((*at, *resumed_at), (junk_at, Some(info_at)));
}

/// Zeros between a SeekHead and Info, where a Void was, are passed over to
/// Info. The tracks the SeekHead lists and the walk then meets are read
/// once. ffprobe 8 gives every packet of such a file [measured]
#[test]
fn zeros_between_a_seek_head_and_info_are_passed_over_and_the_tracks_read_once() {
    let zeros = vec![0; 40];
    let listed = |info_at: u64, tracks_at: u64| seek_head(&[(INFO, info_at), (TRACKS, tracks_at)]);
    let seek_head_len = listed(0, 0).bytes().len() as u64;
    let info_at = seek_head_len + zeros.len() as u64;
    let tracks_at = info_at + info(Some(1_000_000)).bytes().len() as u64;
    let mut segment = listed(info_at, tracks_at).bytes();
    segment.extend(&zeros);
    let head = [info(Some(1_000_000)), tracks()];
    segment.extend(head.iter().chain(&two_clusters()).flat_map(Element::bytes));
    let file = in_a_segment_of_size(&segment, segment.len() as u64);

    let reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.tracks().len(), 2);
    let (packets, warnings) = packets(&file);
    assert_eq!(frames_of(&packets), [b"a", b"b", b"c"]);
    let zeros_at = segment_data_at() + seek_head_len;
    let [Warning::Damaged { at, resumed_at, .. }] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    let info_at = segment_data_at() + info_at;
    assert_eq!((*at, *resumed_at), (zeros_at, Some(info_at)));
}

/// A block lies in a Cluster (RFC 9559, 5.1.3). A block right behind a
/// cluster says that the cluster's size is too small. The read goes on in
/// that cluster: the block counts from its Timestamp. It warns, and no
/// block is lost. A stream is read so too
#[test]
fn a_block_behind_the_end_of_its_cluster_is_read_in_that_cluster() {
    let last = frame(1, 40, b"late");
    let clusters = vec![
        cluster(
            1000,
            vec![frame(1, 0, b"a"), frame(2, 0, b"b"), last.clone()],
        ),
        cluster(2000, vec![frame(1, 0, b"c")]),
    ];
    let second_len = clusters[1].bytes().len();
    let whole = file(tracks(), clusters);
    let last_at = whole.len() - second_len - last.bytes().len();
    let first_at = (whole[..last_at].windows(4))
        .rposition(|bytes| bytes == [0x1F, 0x43, 0xB6, 0x75])
        .unwrap();
    // the first cluster's size ends where its last block starts
    let mut damaged = whole.clone();
    damaged[first_at + 4] -= last.bytes().len() as u8;

    let (packets, warnings) = packets(&damaged);
    assert_eq!(frames_of(&packets), [b"a" as &[u8], b"b", b"late", b"c"]);
    let late = packets[2].1.as_packet().time;
    assert_eq!(late, Duration::from_millis(1040));
    let at = last_at as u64;
    assert!(
        matches!(&warnings[..], [Warning::DamagedSize { at: held, .. }] if *held == at),
        "{warnings:?}"
    );

    let mut stream = MatroskaStream::open(&damaged[..]).unwrap();
    let mut piped = Vec::new();
    while let Some((_, packet)) = stream.next_packet().unwrap() {
        piped.push(packet.frames.only().unwrap().to_vec());
    }
    assert_eq!(piped, [b"a" as &[u8], b"b", b"late", b"c"]);
    let warnings = stream.take_warnings();
    assert!(
        matches!(&warnings[..], [Warning::DamagedSize { at: held, .. }] if *held == at),
        "{warnings:?}"
    );
}

/// A Segment's size of 0, with the Segment's elements behind it, is
/// damaged. The read goes on to the file's end, warns, and gives every
/// block. ffprobe 8 gives every packet of such a file [measured]
#[test]
fn a_segment_size_of_0_is_damaged_and_the_read_goes_to_the_files_end() {
    let segment: Vec<u8> = [info(Some(1_000_000)), tracks()]
        .iter()
        .chain(&two_clusters())
        .flat_map(Element::bytes)
        .collect();
    let file = in_a_segment_of_size(&segment, 0);

    let (packets, warnings) = packets(&file);
    assert_eq!(frames_of(&packets), [b"a", b"b", b"c"]);
    let data_at = segment_data_at();
    assert!(
        matches!(&warnings[..], [Warning::DamagedSize { at, .. }] if *at == data_at),
        "{warnings:?}"
    );
}

/// A Segment's size that ends between two clusters, with the next one
/// behind it, is damaged. The read goes on, warns, and gives every block.
/// ffprobe 8 gives every packet of such a file [measured]
#[test]
fn a_segment_size_that_ends_between_two_clusters_is_damaged() {
    let head: Vec<u8> = [info(Some(1_000_000)), tracks()]
        .iter()
        .chain(&two_clusters()[..1])
        .flat_map(Element::bytes)
        .collect();
    let mut segment = head.clone();
    segment.extend(two_clusters()[1].bytes());
    let file = in_a_segment_of_size(&segment, head.len() as u64);

    let (packets, warnings) = packets(&file);
    assert_eq!(frames_of(&packets), [b"a", b"b", b"c"]);
    let second_at = segment_data_at() + head.len() as u64;
    assert!(
        matches!(&warnings[..], [Warning::DamagedSize { at, .. }] if *at == second_at),
        "{warnings:?}"
    );
}

/// A Segment's size that ends inside a cluster, with another cluster
/// behind it, is damaged. The cluster it ends in is read whole. The read
/// goes on, warns, and gives every block
#[test]
fn a_segment_size_that_ends_inside_a_cluster_with_another_behind_it_is_damaged() {
    let head: Vec<u8> = [info(Some(1_000_000)), tracks()]
        .iter()
        .chain(&two_clusters()[..1])
        .flat_map(Element::bytes)
        .collect();
    let mut segment = head.clone();
    segment.extend(two_clusters()[1].bytes());
    // the size ends 3 bytes before the end of the first cluster
    let file = in_a_segment_of_size(&segment, head.len() as u64 - 3);

    let (packets, warnings) = packets(&file);
    assert_eq!(frames_of(&packets), [b"a", b"b", b"c"]);
    let second_at = segment_data_at() + head.len() as u64;
    assert!(
        matches!(&warnings[..], [Warning::DamagedSize { at, .. }] if *at == second_at),
        "{warnings:?}"
    );
}

/// A walk to the first Cluster that ends inside the head, at an element
/// the file ends inside, warns that the file is cut short there. The read
/// gives no block. A walk that comes to the Segment's end without a
/// Cluster warns of nothing
#[test]
fn a_walk_that_ends_inside_the_head_warns_that_the_file_is_cut_short() {
    let whole = file(tracks(), two_clusters());
    let tracks_len = tracks().bytes().len();
    let first_cluster_at = whole.len()
        - two_clusters()
            .iter()
            .map(|c| c.bytes().len())
            .sum::<usize>();
    let tracks_at = (first_cluster_at - tracks_len) as u64;
    // the file ends 5 bytes into its Tracks
    let cut = &whole[..tracks_at as usize + 5];

    let (read, warnings) = packets(cut);
    assert!(read.is_empty());
    assert!(
        warnings.contains(&Warning::CutShort { at: tracks_at }),
        "{warnings:?}"
    );

    let head_alone = file(tracks(), Vec::new());
    let (read, warnings) = packets(&head_alone);
    assert!(read.is_empty());
    assert_eq!(warnings, []);
}

/// This crate's choices, which no test holds today: a BlockAdditional is
/// decoded as a frame is, a CodecState as the CodecPrivate is, and the
/// BlockMores of a second BlockAdditions are given.
#[test]
fn a_groups_additions_and_state_are_decoded_and_all_given() {
    let more = |data: &[u8]| {
        let additional = Element::Data(BLOCK_ADDITIONAL, data.to_vec());
        Element::Master(
            BLOCK_ADDITIONS,
            vec![Element::Master(BLOCK_MORE, vec![additional])],
        )
    };
    let state = |data: &[u8]| Element::Data(CODEC_STATE, data.to_vec());
    // track 1: zlib over the frames. Track 2: zlib over the CodecPrivate
    let private = Element::Data(CODEC_PRIVATE, zlib(b"private"));
    let entries = Element::Master(
        TRACKS,
        vec![
            entry(1, vec![compressed(1)]),
            entry(2, vec![compressed(2), private]),
        ],
    );
    let blocks = vec![
        group(
            1,
            0,
            0,
            &zlib(b"frame"),
            vec![more(&zlib(b"one")), more(&zlib(b"two")), state(b"s1")],
        ),
        group(2, 0, 0, b"frame", vec![more(b"plain"), state(&zlib(b"s2"))]),
    ];
    let (packets, warnings) = packets(&file(entries, vec![cluster(0, blocks)]));
    assert_eq!(warnings, []);
    let first = packets[0].1.as_packet();
    let additions: Vec<&[u8]> = first.additions.iter().map(|(_, data)| data).collect();
    assert_eq!(additions, [&b"one"[..], b"two"]);
    assert_eq!(first.codec_state, Some(&b"s1"[..]));
    let second = packets[1].1.as_packet();
    assert_eq!(second.additions.get(1), Some(&b"plain"[..]));
    assert_eq!(second.codec_state, Some(&b"s2"[..]));
}

const ATTACHMENTS: u32 = 0x1941_A469;
const ATTACHED_FILE: u32 = 0x61A7;
const FILE_NAME: u32 = 0x466E;
const FILE_MEDIA_TYPE: u32 = 0x4660;
const FILE_DATA: u32 = 0x465C;
const FILE_UID: u32 = 0x46AE;

/// RFC 9559 5.1.4: Tracks has a maxOccurs of 1 and is recurring, so a
/// second one is the first written again (RFC 8794 11.1.5.1, an
/// Identically Recurring Element). It says nothing new, and each track has
/// one entry
#[test]
fn tracks_written_again_gives_each_entry_once() {
    let clusters = vec![cluster(0, vec![frame(1, 0, b"a"), frame(2, 0, b"b")])];
    let segment = [vec![info(Some(1_000_000)), tracks(), tracks()], clusters].concat();
    let file = matroska(segment);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let numbers: Vec<Option<u64>> = reader.tracks().iter().map(|e| e.number()).collect();
    assert_eq!(numbers, [Some(1), Some(2)]);
    assert_eq!(reader.take_warnings(), []);

    let stream = MatroskaStream::open(&file[..]).unwrap();
    let numbers: Vec<Option<u64>> = stream.tracks().iter().map(|e| e.number()).collect();
    assert_eq!(numbers, [Some(1), Some(2)]);
}

/// Two entries that say different things of one TrackNumber leave a block
/// of it with two meanings. That the first holds, with a warning in a file
/// and a failure in a stream, is this crate's choice
#[test]
fn a_second_entry_of_a_track_number_is_left_out() {
    let named = entry(1, vec![Element::Data(0x536E, b"another".to_vec())]);
    let entries = Element::Master(TRACKS, vec![entry(1, Vec::new()), named]);
    let file = file(entries, vec![cluster(0, vec![frame(1, 0, b"a")])]);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.tracks().len(), 1);
    assert_eq!(reader.tracks()[0].child(0x536E), None, "the first entry");
    let warnings = reader.take_warnings();
    assert!(
        matches!(warnings[..], [Warning::LeftOut { id: 0xAE, .. }]),
        "{warnings:?}"
    );

    assert!(MatroskaStream::open(&file[..]).is_err());
}

/// RFC 8794 6.2: only an element whose definition allows it may be of
/// unknown size, which in Matroska are the Segment and the Cluster (RFC
/// 9559 5.1, 5.1.3). Another such element between clusters has no end to
/// find, so it is damage: a file is read on from the next cluster, and a
/// stream fails
#[test]
fn an_element_of_unknown_size_between_clusters_is_damage() {
    let endless = Element::Unsized(TAGS, vec![tag(Vec::new(), &[("TITLE", "a title")])]);
    let clusters = vec![
        cluster(0, vec![frame(1, 0, b"a")]),
        endless,
        cluster(1000, vec![frame(1, 0, b"b")]),
    ];
    let file = file(tracks(), clusters);
    let (packets, warnings) = packets(&file);
    let frames: Vec<&[u8]> = (packets.iter())
        .map(|(_, packet)| packet.as_packet().frames.only().unwrap())
        .collect();
    assert_eq!(frames, [b"a", b"b"]);
    assert!(
        matches!(warnings[..], [Warning::Damaged { .. }]),
        "{warnings:?}"
    );

    let mut stream = MatroskaStream::open(&file[..]).unwrap();
    assert!(stream.next_packet().unwrap().is_some());
    assert!(stream.next_packet().is_err());
}

/// RFC 9559 5.1.3.5: a BlockGroup holds one Block (minOccurs and maxOccurs
/// of 1). What a group that breaks this gives is this crate's choice: one
/// without a Block gives no packet, and of two Blocks the first is the
/// group's, with the second kept among the children the packet does not
/// name, so that nothing a file holds is lost
#[test]
fn a_group_gives_its_first_block_and_one_without_a_block_gives_none() {
    let blockless = Element::Master(BLOCK_GROUP, vec![Element::uint(BLOCK_DURATION, 20)]);
    let second = Element::Data(BLOCK, block(1, 9, 0, b"second"));
    let two = group(1, 0, 0, b"first", vec![second.clone()]);
    let clusters = vec![cluster(0, vec![blockless, two, frame(1, 20, b"next")])];
    let (packets, warnings) = packets(&file(tracks(), clusters));
    assert_eq!(warnings, []);
    let frames: Vec<&[u8]> = (packets.iter())
        .map(|(_, packet)| packet.as_packet().frames.only().unwrap())
        .collect();
    assert_eq!(frames, [&b"first"[..], b"next"]);
    assert_eq!(packets[0].1.as_packet().unnamed_children, second.bytes());
    assert_eq!(packets[1].1.as_packet().unnamed_children, b"");
}

/// RFC 9559 5.1.3.5.6: a group has one CodecState. Of two, the packet's is
/// one of them, whole, and never the two run together. Which one is this
/// crate's choice: the last
#[test]
fn of_two_codec_states_a_packet_has_one() {
    let states = vec![
        Element::Data(CODEC_STATE, b"one".to_vec()),
        Element::Data(CODEC_STATE, b"two".to_vec()),
    ];
    let clusters = vec![cluster(0, vec![group(1, 0, 0, b"a", states)])];
    let (packets, _) = packets(&file(tracks(), clusters));
    assert_eq!(packets[0].1.as_packet().codec_state, Some(&b"two"[..]));
}

/// RFC 9559 5.1.3.5.2: BlockAdditions holds BlockMores, and nothing keeps
/// two of them from the same BlockAddID. Each is given, in the file's
/// order. That `get` gives the first of an ID is this crate's choice
#[test]
fn block_mores_of_one_id_are_each_given() {
    let more = |data: &[u8]| {
        let fields = vec![
            Element::Data(BLOCK_ADDITIONAL, data.to_vec()),
            Element::uint(0xEE, 4),
        ];
        Element::Master(BLOCK_MORE, fields)
    };
    let additions = Element::Master(BLOCK_ADDITIONS, vec![more(b"first"), more(b"second")]);
    let clusters = vec![cluster(0, vec![group(1, 0, 0, b"a", vec![additions])])];
    let (packets, _) = packets(&file(tracks(), clusters));
    let packet = packets[0].1.as_packet();
    let given: Vec<(u64, &[u8])> = packet.additions.iter().collect();
    assert_eq!(given, [(4, &b"first"[..]), (4, &b"second"[..])]);
    assert_eq!(packet.additions.get(4), Some(&b"first"[..]));
    assert_eq!(packet.additions.get(1), None);
}

fn attached(data: Option<&[u8]>) -> Element {
    let mut fields = vec![
        Element::Data(FILE_NAME, b"a.txt".to_vec()),
        Element::Data(FILE_MEDIA_TYPE, b"text/plain".to_vec()),
        Element::uint(FILE_UID, 7),
    ];
    fields.extend(data.map(|data| Element::Data(FILE_DATA, data.to_vec())));
    Element::Master(ATTACHED_FILE, fields)
}

/// RFC 9559 5.1.6.1.4: an AttachedFile has its FileData (minOccurs 1). One
/// without it is listed with its fields and says it has no data, which is
/// not data of no bytes. That a copy of it writes nothing, and does not
/// fail, is this crate's choice
#[test]
fn an_attachment_without_data_is_listed_without_data() {
    let files = Element::Master(ATTACHMENTS, vec![attached(None), attached(Some(b"data"))]);
    let file = matroska(vec![info(Some(1_000_000)), tracks(), files]);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let listed = reader.attachments().to_vec();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].name.as_deref(), Some("a.txt"));
    assert_eq!(listed[0].data, None);
    assert!(listed[1].data.is_some());
    let mut copied = Vec::new();
    reader.copy_attachment(&listed[0], &mut copied).unwrap();
    assert_eq!(copied, b"");

    reader.copy_attachment(&listed[1], &mut copied).unwrap();
    assert_eq!(copied, b"data");
}

/// A file that ends inside an attachment's data has not got the
/// attachment. A copy of it fails, and gives no shorter file as the whole
#[test]
fn a_file_cut_inside_an_attachments_data_gives_no_copy_of_it() {
    let files = Element::Master(ATTACHMENTS, vec![attached(Some(&[7; 100]))]);
    let mut file = matroska(vec![info(Some(1_000_000)), tracks(), files]);
    file.truncate(file.len() - 40);
    let Ok(mut reader) = MatroskaFile::open(Cursor::new(&file[..])) else {
        return;
    };
    for attachment in reader.attachments().to_vec() {
        let copied = reader.copy_attachment(&attachment, &mut Vec::new());
        assert!(copied.is_err(), "a copy of 60 of 100 bytes went well");
    }
}

/// RFC 8794 7.2: an unsigned integer is of 0 to 8 octets. A TimestampScale
/// of 9 gives no scale, and a time counted by a guess is no time. The file
/// is broken as one with a scale of 0 is, and neither reader opens it
#[test]
fn a_scale_that_does_not_read_is_none() {
    let unread = Element::Master(
        INFO,
        vec![Element::Data(
            TIMESTAMP_SCALE,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 7],
        )],
    );
    let clusters = vec![cluster(1000, vec![frame(1, 5, b"a")])];
    let file = matroska([vec![unread, tracks()], clusters].concat());
    assert!(MatroskaFile::open(Cursor::new(&file[..])).is_err());

    assert!(MatroskaStream::open(&file[..]).is_err());
}

/// RFC 9559 11.2: a block lies at "( Cluster\\Timestamp + ( block
/// timestamp * TrackTimestampScale ) ) * TimestampScale". A BlockDuration
/// and a ReferenceBlock count in the track's ticks too (5.1.3.5.3,
/// 5.1.3.5.5), and a DefaultDuration in nanoseconds (5.1.4.1.13). The
/// reader gives each time with the scale applied, and an entry without the
/// element, so that a writer of its packets needs no scale. The element is
/// one of version 3 at the most (5.1.4.1.15), and mkvmerge does not read it
#[test]
fn a_tracks_own_timestamp_scale_counts_in_its_blocks_times() {
    let own_scale = Element::Data(0x23314F, 10.0f64.to_be_bytes().to_vec());
    let default = Element::uint(DEFAULT_DURATION, 100_000_000);
    let entries = Element::Master(
        TRACKS,
        vec![entry(1, vec![own_scale, default]), entry(2, Vec::new())],
    );
    let lasting = group(
        1,
        20,
        0,
        b"c",
        vec![
            Element::uint(BLOCK_DURATION, 8),
            Element::Data(0xFB, (-2i8).to_be_bytes().to_vec()),
        ],
    );
    let clusters = vec![
        cluster(0, vec![frame(1, 10, b"b"), lasting, frame(2, 10, b"other")]),
        cluster(1000, vec![frame(1, 10, b"d")]),
    ];
    let file = file(entries, clusters);
    let millis = Duration::from_millis;

    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.tracks()[0].child(0x23314F), None);
    assert_eq!(reader.moved_by().unwrap(), Duration::ZERO);
    let (packets, warnings) = packets(&file);
    assert_eq!(warnings, []);
    let read: Vec<_> = (packets.iter())
        .map(|(track, packet)| {
            let packet = packet.as_packet();
            (
                *track,
                packet.time,
                packet.duration,
                packet.references.to_vec(),
            )
        })
        .collect();
    let expected = [
        (1, millis(100), Some(millis(100)), vec![]),
        (1, millis(200), Some(millis(80)), vec![-20_000_000]),
        (2, millis(10), None, vec![]),
        (1, millis(1100), Some(millis(100)), vec![]),
    ];
    assert_eq!(read, expected);

    let mut stream = MatroskaStream::open(&file[..]).unwrap();
    assert_eq!(stream.tracks()[0].child(0x23314F), None);
    let mut times = Vec::new();
    while let Some((_, packet)) = stream.next_packet().unwrap() {
        times.push(packet.time);
    }
    assert_eq!(times, [100, 200, 10, 1100].map(millis));
}

/// A read of the input that fails while the clusters are walked fails the
/// next packet with its error. The reader does not take it for the end of
/// the file
#[test]
fn a_read_that_fails_in_the_clusters_fails_the_next_packet() {
    struct FailingFrom<R> {
        inner: R,
        fails: Rc<Cell<bool>>,
    }

    impl<R: Read> Read for FailingFrom<R> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            match self.fails.get() {
                true => Err(io::Error::other("the disk is gone")),
                false => self.inner.read(bytes),
            }
        }
    }

    impl<R: Seek> Seek for FailingFrom<R> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    // frames larger than any read buffer, so that each comes by a read
    let large = vec![7u8; 1 << 20];
    let clusters = vec![
        cluster(0, vec![frame(1, 0, &large)]),
        cluster(40, vec![frame(1, 0, &large)]),
    ];
    let file = file(tracks(), clusters);
    let fails = Rc::new(Cell::new(false));
    let input = FailingFrom {
        inner: Cursor::new(&file[..]),
        fails: Rc::clone(&fails),
    };
    let mut reader = MatroskaFile::open(input).unwrap();
    assert!(reader.next_packet().unwrap().is_some());

    fails.set(true);
    let failed = reader.next_packet().map(|read| read.is_some()).unwrap_err();
    assert!(matches!(failed, muxkit::Error::Io(_)), "{failed}");
}
