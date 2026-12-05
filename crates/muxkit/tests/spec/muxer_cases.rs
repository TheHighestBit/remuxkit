//! More cases of the muxer: rules a muxer could break and still write the
//! plain files of the other tests. A case that holds a choice of the
//! muxer's, where the RFCs leave one, says so

use std::io::Cursor;
use std::num::NonZeroU64;
use std::ops::Range;
use std::time::{Duration, UNIX_EPOCH};

use super::oracle::Document;
use muxkit::testing::{Element, cluster, matroska, simple_block, tag, track_entry};
use muxkit::{
    Additions, Attachment, AttachmentData, Chapters, Finished, Frames, Head, MatroskaFile, Muxer,
    MuxerOptions, Packet, Tags, TimestampScale, TrackEntry, TrackNumber,
};

const INFO: u32 = 0x1549A966;
const TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const MUXING_APP: u32 = 0x4D80;
const WRITING_APP: u32 = 0x5741;
const TRACKS: u32 = 0x1654AE6B;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const NAME: u32 = 0x536E;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const DEFAULT_DURATION: u32 = 0x23E383;
const TAG_TRACK_UID: u32 = 0x63C5;
const TAG_CHAPTER_UID: u32 = 0x63C4;
const CHAPTERS: u32 = 0x1043A770;
const EDITION_ENTRY: u32 = 0x45B9;
const CHAPTER_ATOM: u32 = 0xB6;
const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_TIME_START: u32 = 0x91;

const MILLIS: fn(u64) -> Duration = Duration::from_millis;

fn options() -> MuxerOptions {
    let mut options = MuxerOptions::new("an app 1.0");
    options.date = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    options.segment_uuid = Some([7; 16]);
    options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(1_000_000).unwrap());
    options
}

fn entry_of(track_type: u64, codec: &str, uid: u64, rest: Vec<Element>) -> TrackEntry {
    let mut fields = vec![
        Element::uint(TRACK_TYPE, track_type),
        Element::Data(CODEC_ID, codec.as_bytes().to_vec()),
    ];
    fields.extend(rest);
    TrackEntry::from_source(&track_entry(99, uid, fields).data()).unwrap()
}

fn video_with(uid: u64, rest: Vec<Element>) -> TrackEntry {
    let size = vec![
        Element::uint(PIXEL_WIDTH, 64),
        Element::uint(PIXEL_HEIGHT, 64),
    ];
    let mut fields = vec![Element::Master(VIDEO, size)];
    fields.extend(rest);
    entry_of(1, "V_MPEG2", uid, fields)
}

fn video(uid: u64) -> TrackEntry {
    video_with(uid, Vec::new())
}

fn audio(uid: u64) -> TrackEntry {
    entry_of(2, "A_AC3", uid, Vec::new())
}

fn subtitles(uid: u64) -> TrackEntry {
    entry_of(17, "S_TEXT/UTF8", uid, Vec::new())
}

fn key(millis: u64, frame: &[u8]) -> Packet<'_> {
    let mut packet = Packet::new(MILLIS(millis), frame);
    packet.keyframe = true;
    packet
}

fn muxed(head: Head, packets: &[(TrackNumber, Packet)]) -> (Vec<u8>, Finished<Cursor<Vec<u8>>>) {
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for (track, packet) in packets {
        muxer.write(*track, packet).unwrap();
    }
    let finished = muxer.finish().unwrap();

    (finished.output.get_ref().clone(), finished)
}

/// `file` breaks no rule the oracle knows, and `check` holds every
/// SeekHead entry and cue point
fn valid(file: &[u8]) -> Document<'_> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.mkv");
    std::fs::write(&path, file).unwrap();
    let checked = muxkit::check(&path);
    assert!(checked.is_ok(), "{checked:?}");

    let document = Document::read(file);
    assert!(
        document.violations.is_empty(),
        "the file breaks the RFCs:\n{}",
        document.violations.join("\n")
    );
    document
}

/// Frames of `sizes`, each filled with its place
fn frames_of_sizes(sizes: &[usize]) -> (Vec<u8>, Vec<Range<usize>>) {
    let mut data = Vec::new();
    let mut ranges = Vec::new();
    for (n, size) in sizes.iter().enumerate() {
        ranges.push(data.len()..data.len() + size);
        data.extend(std::iter::repeat_n((n % 251) as u8 + 1, *size));
    }
    (data, ranges)
}

/// Each cue point of `track`, as its time in ticks
fn cue_times(document: &Document, track: u64) -> Vec<u64> {
    let file = document.file;
    let mut times = Vec::new();
    for point in document
        .first("Cues")
        .into_iter()
        .flat_map(|cues| cues.all("CuePoint"))
    {
        for positions in point.all("CueTrackPositions") {
            if positions.uint_of("CueTrack", file) == Some(track) {
                times.push(point.uint_of("CueTime", file).unwrap());
            }
        }
    }
    times
}

/// Each Tag of `document`: its TargetTypeValue, the UIDs its Targets name,
/// and its SimpleTags
type TagRead = (Option<u64>, Vec<u64>, Vec<(String, String)>);
fn tags_of(document: &Document) -> Vec<TagRead> {
    let file = document.file;
    let mut tags = Vec::new();
    for tag in document
        .first("Tags")
        .into_iter()
        .flat_map(|tags| tags.all("Tag"))
    {
        let targets = tag.child("Targets");
        let level = targets.and_then(|targets| targets.uint_of("TargetTypeValue", file));
        let uids = (targets.into_iter())
            .flat_map(|targets| targets.all("TagTrackUID"))
            .map(|uid| uid.uint(file))
            .collect();
        let simple = (tag.all("SimpleTag"))
            .map(|s| {
                (
                    s.text_of("TagName", file).unwrap(),
                    s.text_of("TagString", file).unwrap_or_default(),
                )
            })
            .collect();
        tags.push((level, uids, simple));
    }
    tags
}

/// With `room: 0` Info is written again with its Duration into exactly the
/// bytes kept for it, whatever its length: where its size takes a byte
/// more with the Duration, and where one byte is left over. No element
/// takes one byte: RFC 8794 has none under two
#[test]
fn info_with_its_duration_fits_the_bytes_kept_for_it_at_any_length() {
    for title in 0..160 {
        let mut options = options();
        options.room = 0;
        options.title = Some("t".repeat(title));
        let mut head = Head::new(options);
        let track = head.add_track(audio(12)).unwrap();
        let mut last = key(40, b"a");
        last.duration = Some(MILLIS(40));
        let (file, _) = muxed(head, &[(track, key(0, b"a")), (track, last)]);
        let document = valid(&file);
        let info = document.first("Info").unwrap();
        let duration = info.child("Duration").unwrap().bytes(&file);
        assert_eq!(f64::from_be_bytes(duration.try_into().unwrap()), 80.0);
        assert_eq!(info.text_of("Title", &file).unwrap().len(), title);
        // the elements still follow each other without a gap
        let names: Vec<&str> = (document.segment.children.iter())
            .map(|n| n.name())
            .collect();
        assert_eq!(names.iter().filter(|name| **name == "Tracks").count(), 1);
    }
}

/// With `room: 0`, an entry as large as the room asked of `reserve_track`
/// fits, and so does the MaxBlockAdditionID that `finish` adds to an entry
/// (RFC 9559 5.1.4.1.16), at its largest
#[test]
fn the_room_kept_for_a_late_entry_and_for_what_finish_adds_is_there() {
    let mut options = options();
    options.room = 0;
    let mut head = Head::new(options);
    let first = head.add_track(audio(12)).unwrap();
    let late = head.reserve_track(400, None, false).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();

    let name = Element::Data(NAME, vec![b'n'; 370]);
    let entry = entry_of(2, "A_AC3", 16, vec![name]);
    assert!(entry.data().len() <= 400 && entry.data().len() > 380);
    muxer.replace_entry(late, entry).unwrap();
    let mut wide = key(0, b"frame");
    wide.additions = Additions::one(u64::MAX, b"addition");
    muxer.write(first, &wide).unwrap();
    muxer.write(late, &key(0, b"frame")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid(&file);
    let entries: Vec<&super::oracle::Node> = (document.first("Tracks").unwrap())
        .all("TrackEntry")
        .collect();
    assert_eq!(
        entries[0].uint_of("MaxBlockAdditionID", &file),
        Some(u64::MAX)
    );
    assert_eq!(entries[1].text_of("Name", &file).unwrap().len(), 370);
}

/// RFC 9559 10.1: a block's time is a signed 16 bits from its cluster's
/// Timestamp. Out of time order, a block that lies before the cluster's
/// first is as far from the cluster's latest block as it is: here 20,000,
/// then 40,000, then 0 ticks. All three in one cluster would need 40,000
#[test]
fn blocks_out_of_order_and_too_far_apart_do_not_share_a_cluster() {
    let mut options = options();
    options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(100_000).unwrap());
    let mut head = Head::new(options);
    let track = head.add_track(audio(12)).unwrap();
    let packets = [
        (track, key(2000, b"first")),
        (track, key(4000, b"late")),
        (track, key(0, b"early")),
        (track, key(3276, b"x")),
        (track, key(1, b"y")),
    ];
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    let blocks = document.blocks();
    let times: Vec<i64> = blocks.iter().map(|block| block.time).collect();
    assert_eq!(times, [20_000, 40_000, 0, 32_760, 10]);
    for cluster in document.segment.all("Cluster") {
        let timestamp = cluster.uint_of("Timestamp", &file).unwrap() as i64;
        let at = document.segment_position(cluster);
        for block in blocks.iter().filter(|block| block.cluster == at) {
            let own = block.time - timestamp;
            assert!((0..=32_767).contains(&own), "{own} from its cluster");
        }
    }
}

/// A block that comes later and lies earlier moves the times of the blocks
/// before it in its own cluster, here the third, and of no other
#[test]
fn an_early_block_in_a_later_cluster_moves_only_its_clusters_times() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let frame = |n: u8| vec![n; 40 + n as usize];
    let frames: Vec<Vec<u8>> = (0..12).map(frame).collect();
    // each keyframe but the first starts a cluster
    let times = [
        0u64, 40, 80, 1000, 1040, 1080, 2100, 2140, 2060, 2180, 3000, 2990,
    ];
    let keys = [
        true, false, false, true, false, false, true, false, false, false, true, false,
    ];
    let packets: Vec<_> = (0..12)
        .map(|n| {
            let mut packet = Packet::new(MILLIS(times[n]), &frames[n]);
            packet.keyframe = keys[n];
            (track, packet)
        })
        .collect();
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    let blocks = document.blocks();
    let read: Vec<(i64, &[u8])> = blocks.iter().map(|b| (b.time, &b.payload[..])).collect();
    let given: Vec<(i64, &[u8])> = (0..12).map(|n| (times[n] as i64, &frames[n][..])).collect();
    assert_eq!(read, given);
    let timestamps: Vec<u64> = (document.segment.all("Cluster"))
        .map(|cluster| cluster.uint_of("Timestamp", &file).unwrap())
        .collect();
    assert_eq!(
        timestamps,
        [0, 1000, 2060, 2990],
        "each its earliest block's"
    );
}

/// DefaultDuration is the time one frame takes (RFC 9559 5.1.4.1.13), so a
/// lace lasts it times its frames: for the BlockDuration, which is written
/// when the duration is another, for DURATION, and for Info's Duration
#[test]
fn a_lace_lasts_its_tracks_default_duration_times_its_frames() {
    let mut head = Head::new(options());
    let default = Element::uint(DEFAULT_DURATION, 32_000_000);
    let track = head
        .add_track(entry_of(2, "A_AC3", 12, vec![default]))
        .unwrap();
    let (data, ranges) = frames_of_sizes(&[10, 20, 30]);
    let mut lace = key(0, &[]);
    lace.frames = Frames::laced(&data, &ranges);
    lace.duration = Some(MILLIS(96));
    let mut silent = key(96, &[]);
    silent.frames = Frames::laced(&data, &ranges);
    let mut short = key(192, &[]);
    short.frames = Frames::laced(&data, &ranges);
    short.duration = Some(MILLIS(32));
    let (file, finished) = muxed(head, &[(track, lace), (track, silent)]);
    let blocks = valid(&file).blocks();
    // three frames of 32 ms last 96 ms: what the default says
    let durations: Vec<Option<u64>> = blocks.iter().map(|block| block.duration).collect();
    assert_eq!(durations, [None, None]);
    assert_eq!(finished.tracks[0].duration, MILLIS(192));
    assert_eq!(finished.duration, Some(MILLIS(192)));

    // and one frame's time on a lace of three is not what the default says
    let mut head = Head::new(options());
    let default = Element::uint(DEFAULT_DURATION, 32_000_000);
    let track = head
        .add_track(entry_of(2, "A_AC3", 12, vec![default]))
        .unwrap();
    let (file, _) = muxed(head, &[(track, short)]);
    assert_eq!(valid(&file).blocks()[0].duration, Some(32));
}

/// RFC 9559 10.2: a SimpleBlock has an invisible and a discardable flag.
/// 10.1: a Block has the invisible flag, and its first four bits are
/// "Reserved bits MUST be set to 0"
#[test]
fn the_flags_of_a_block_come_back_and_its_reserved_bits_are_0() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let mut packets = Vec::new();
    for bits in 0..8u8 {
        let mut packet = Packet::new(MILLIS(u64::from(bits) * 40), b"frame");
        packet.keyframe = bits & 1 != 0;
        packet.discardable = bits & 2 != 0;
        packet.invisible = bits & 4 != 0;
        packets.push((track, packet));
    }
    // the same in groups, which a DiscardPadding asks for
    for bits in 0..8u8 {
        let mut packet = packets[bits as usize].1;
        packet.time = MILLIS(400 + u64::from(bits) * 40);
        packet.discard_padding = Some(1);
        packets.push((track, packet));
    }
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    let blocks = document.blocks();
    for (block, (_, given)) in blocks.iter().zip(&packets) {
        assert_eq!(block.keyframe, given.keyframe, "at {}", block.time);
        assert_eq!(block.invisible, given.invisible, "at {}", block.time);
        if given.discard_padding.is_none() {
            assert_eq!(block.discardable, given.discardable, "at {}", block.time);
        }
    }

    let mut groups = 0;
    for cluster in document.segment.all("Cluster") {
        for group in cluster.all("BlockGroup") {
            let flags = group.child("Block").unwrap().bytes(&file)[3];
            assert_eq!(
                flags & 0xF0,
                0,
                "RFC 9559 10.1: reserved bits of {flags:#04x}"
            );
            // the last bit is "Unused" in a Block (10.1), and a
            // SimpleBlock's discardable flag (10.2). The muxer leaves it 0
            assert_eq!(
                flags & 0x01,
                0,
                "the bit a Block does not use, of {flags:#04x}"
            );
            groups += 1;
        }
        for simple in cluster.all("SimpleBlock") {
            let flags = simple.bytes(&file)[3];
            assert_eq!(
                flags & 0x70,
                0,
                "RFC 9559 10.2: reserved bits of {flags:#04x}"
            );
        }
    }
    assert_eq!(groups, 8);
}

/// RFC 9559 10: "The TrackNumber is coded using the Variable-Size Integer
/// (VINT) mechanism", "The value can be coded using up to 8 octets". A
/// block of a track above 126 names it in two
#[test]
fn a_block_of_a_track_above_126_names_its_track() {
    let mut head = Head::new(options());
    let tracks: Vec<TrackNumber> = (0..300)
        .map(|n| head.add_track(audio(1000 + n)).unwrap())
        .collect();
    let frames: Vec<Vec<u8>> = (0..300u16).map(|n| n.to_be_bytes().to_vec()).collect();
    let packets: Vec<_> = [0usize, 125, 126, 127, 128, 255, 256, 299]
        .iter()
        .map(|n| (tracks[*n], key(0, &frames[*n])))
        .collect();
    let (file, finished) = muxed(head, &packets);
    let document = valid(&file);
    let read: Vec<(u64, Vec<u8>)> = (document.blocks().iter())
        .map(|block| (block.track, block.payload.clone()))
        .collect();
    let given: Vec<(u64, Vec<u8>)> = [1u64, 126, 127, 128, 129, 256, 257, 300]
        .iter()
        .map(|number| (*number, frames[*number as usize - 1].clone()))
        .collect();
    assert_eq!(read, given);
    assert_eq!(finished.tracks[127].frames, 1);
    assert_eq!(cue_times(&document, 300), [0]);

    // the crate's reader and a reader that shares none of its code agree
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut numbers = Vec::new();
    while let Some((number, _)) = reader.next_packet().unwrap() {
        numbers.push(number);
    }
    assert_eq!(numbers, [1, 126, 127, 128, 129, 256, 257, 300]);
    let mut other = matroska_demuxer::MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut frame = matroska_demuxer::Frame::default();
    let mut numbers = Vec::new();
    while other.next_frame(&mut frame).unwrap() {
        numbers.push(frame.track);
    }
    assert_eq!(numbers, [1, 126, 127, 128, 129, 256, 257, 300]);
}

/// RFC 9559 10.3.3, Table 37: a size difference in n octets lies between
/// -(2^(7n-1) - 1) and 2^(7n-1). Frames whose sizes differ by what lies at
/// the edge of each length come back, to their last byte
#[test]
fn an_ebml_lace_holds_differences_at_the_edges_of_each_length() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let edges: [i64; 9] = [62, 63, 64, 65, 8190, 8191, 8192, 8193, 1_048_575];
    let mut laces = Vec::new();
    for edge in edges {
        // up by the edge, down by it, and both from a first size that takes
        // one, two and three octets as a VINT
        for first in [0i64, 126, 127, 16_383] {
            let up = [first, first + edge, first, first + edge + 1, 5];
            laces.push(frames_of_sizes(&up.map(|size| size as usize)));
        }
    }
    laces.push(frames_of_sizes(&[0, 1_048_576, 0, 1_048_577, 0]));
    let mut packets = Vec::new();
    for (n, (data, ranges)) in laces.iter().enumerate() {
        let mut packet = key(n as u64, &[]);
        packet.frames = Frames::laced(data, ranges);
        packets.push((track, packet));
    }
    let (file, _) = muxed(head, &packets);
    let blocks = valid(&file).blocks();
    assert_eq!(blocks.len(), laces.len());
    for (block, (data, ranges)) in blocks.iter().zip(&laces) {
        let given: Vec<usize> = ranges.iter().map(Range::len).collect();
        let read: Vec<usize> = block.frames.iter().map(Vec::len).collect();
        assert_eq!(read, given);
        assert_eq!(block.frames.concat(), *data);
    }

    // a reader that shares no code with the crate, or with the oracle
    let mut other = matroska_demuxer::MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut frame = matroska_demuxer::Frame::default();
    let mut sizes = Vec::new();
    while other.next_frame(&mut frame).unwrap() {
        sizes.push(frame.data.len());
    }
    let given: Vec<usize> = (laces.iter())
        .flat_map(|(_, ranges)| ranges.iter().map(Range::len))
        .collect();
    assert_eq!(sizes, given);
}

/// RFC 9559 22.1: "CuePoint elements SHOULD be numerically sorted in
/// storage order by the value of the CueTime element." Here a subtitle
/// line is written ahead of a video keyframe that lies before it
#[test]
fn cue_points_are_in_the_order_of_their_times_whatever_the_order_of_the_blocks() {
    let mut head = Head::new(options());
    let video = head.add_track(video(11)).unwrap();
    let text = head.add_track(subtitles(13)).unwrap();
    let mut line = key(900, b"a line");
    line.duration = Some(MILLIS(100));
    line.keep_duration = true;
    let packets = [
        (video, key(0, b"k")),
        (text, line),
        (video, key(500, b"k")),
        (text, key(500, b"at the keyframe's time")),
        (video, key(400, b"k")),
    ];
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    let cues = document.first("Cues").unwrap();
    let points: Vec<(u64, u64)> = (cues.all("CuePoint"))
        .map(|point| {
            let positions = point.child("CueTrackPositions").unwrap();
            (
                point.uint_of("CueTime", &file).unwrap(),
                positions.uint_of("CueTrack", &file).unwrap(),
            )
        })
        .collect();
    // by time, and by track at one time: the second is the muxer's choice
    assert_eq!(points, [(0, 1), (400, 1), (500, 1), (500, 2), (900, 2)]);
    assert!(
        document
            .advice
            .iter()
            .all(|advice| !advice.contains("CueTime"))
    );

    // RFC 9559 22.1: "If the referenced
    // frame is not stored within the first SimpleBlock or first BlockGroup
    // within its Cluster element, then the CueRelativePosition element
    // SHOULD be written". Neither the oracle nor `check` misses one that is
    // not there. The lines at 900 and at 500 are not their clusters' first
    let relative: Vec<Option<u64>> = (cues.walk().into_iter())
        .filter(|node| node.name() == "CueTrackPositions")
        .map(|positions| positions.uint_of("CueRelativePosition", &file))
        .collect();
    assert!(relative.iter().all(Option::is_some), "{relative:?}");
    let blocks = document.blocks();
    let line = blocks.iter().find(|block| block.time == 900).unwrap();
    assert_eq!(relative[4], Some(line.relative as u64));
    assert_ne!(
        line.relative, blocks[0].relative,
        "not its cluster's first block"
    );
}

/// `TrackStatistics::duration` runs "From its earliest block's time to its
/// latest block's end", and the DURATION tag says the same, for a track
/// that does not start at 0 too
#[test]
fn a_tracks_statistics_count_from_its_earliest_block() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let mut last = key(3000, &[0; 100]);
    last.duration = Some(MILLIS(500));
    let packets = [
        (track, key(2000, &[0; 100])),
        (track, key(1500, &[0; 100])),
        (track, last),
    ];
    let (file, finished) = muxed(head, &packets);
    assert_eq!(finished.tracks[0].duration, MILLIS(2000));
    assert_eq!(finished.duration, Some(MILLIS(2000)));
    let document = valid(&file);
    let tags = tags_of(&document);
    let value = |name: &str| {
        let found = tags[0].2.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    };
    assert_eq!(value("DURATION"), Some("00:00:02.000000000"));
    // 300 bytes in 2 s
    assert_eq!(value("BPS"), Some("1200"));
    // the Tag the muxer makes names its level and the track
    // alone. That it states the 50 that is the default (RFC 9559
    // 5.1.8.1.1.1) is a choice, and mkvmerge's
    assert_eq!((tags[0].0, &tags[0].1[..]), (Some(50), &[12][..]));
}

/// A block says how long it lasts by its duration, or by its track's
/// DefaultDuration. Where neither does, RFC 9559 has no rule for where a
/// track's last frame ends. This is the muxer's choice: the last block of
/// an audio or a video track is taken to last as long as the track's
/// blocks lie apart on average, so that the track and the Segment end
/// with the last frame, and not where it starts. mkvmerge reads each
/// frame's length from the frame itself. A subtitle's blocks do not
/// follow one another, and its last block lasts nothing. Neither does a
/// track's only block: one block says nothing of how far apart they lie
#[test]
fn a_last_frame_of_no_stated_length_lasts_as_its_tracks_frames_lie_apart() {
    let mut head = Head::new(options());
    let sound = head.add_track(audio(12)).unwrap();
    let text = head.add_track(subtitles(13)).unwrap();
    let once = head.add_track(audio(14)).unwrap();
    let packets = [
        (sound, key(0, &[0; 10])),
        (text, key(0, b"a line")),
        (once, key(500, &[0; 10])),
        (sound, key(1000, &[0; 10])),
        (sound, key(2000, &[0; 10])),
        (text, key(2500, b"another")),
    ];
    let (file, finished) = muxed(head, &packets);
    let lasting: Vec<Duration> = finished.tracks.iter().map(|t| t.duration).collect();
    assert_eq!(lasting, [MILLIS(3000), MILLIS(2500), MILLIS(0)]);
    assert_eq!(finished.duration, Some(MILLIS(3000)));

    let document = valid(&file);
    let duration = document.first("Info").unwrap().child("Duration").unwrap();
    let ticks = f64::from_be_bytes(duration.bytes(&file).try_into().unwrap());
    assert_eq!(ticks, 3000.0);
    let tags = tags_of(&document);
    let stated = |track: usize| {
        let found = tags[track].2.iter().find(|(name, _)| name == "DURATION");
        found.map(|(_, value)| value.as_str())
    };
    assert_eq!(stated(0), Some("00:00:03.000000000"));
    assert_eq!(stated(1), Some("00:00:02.500000000"));
}

/// What the muxer does with tags beyond the plain case. Each rule but the
/// second is the muxer's choice, and mkvmerge's:
///
/// - a Tag of two tracks, or of a track and a chapter, describes no track
///   alone, and takes no statistics;
/// - RFC 9559 5.1.8.1.2: a Tag has one SimpleTag at least, so a Tag left
///   with none is not written;
/// - of two Tags of one track, the statistics are written once;
/// - `_STATISTICS_TAGS` lists the names written, for the next muxer;
/// - without a date nothing is dated, and Info has no DateUTC
#[test]
fn statistics_go_to_the_tag_of_a_track_alone_once_and_name_themselves() {
    let mut options = options();
    options.date = None;
    let mut head = Head::new(options);
    let first = head.add_track(audio(21)).unwrap();
    let second = head.add_track(audio(22)).unwrap();
    head.set_chapters(
        Chapters::from_source(
            &Element::Master(
                CHAPTERS,
                vec![Element::Master(
                    EDITION_ENTRY,
                    vec![Element::Master(
                        CHAPTER_ATOM,
                        vec![
                            Element::uint(CHAPTER_UID, 71),
                            Element::uint(CHAPTER_TIME_START, 0),
                        ],
                    )],
                )],
            )
            .data(),
        )
        .unwrap(),
    );
    let uid = |uid: u64| Element::uint(TAG_TRACK_UID, uid);
    let source = [
        // of both tracks
        tag(
            vec![uid(21), uid(22)],
            &[("BPS", "1"), ("COMMENT", "of both")],
        ),
        // of a track and a chapter
        tag(
            vec![uid(21), Element::uint(TAG_CHAPTER_UID, 71)],
            &[("TITLE", "of a track and a chapter")],
        ),
        // of the first track alone, twice. The second holds statistics only
        tag(vec![uid(21)], &[("ARTIST", "of the first"), ("BPS", "2")]),
        tag(vec![uid(21)], &[("BPS", "3"), ("NUMBER_OF_FRAMES", "4")]),
        // the second track lists a name of its own as a statistic
        tag(
            vec![uid(22)],
            &[
                ("OWN_COUNT", "5"),
                ("COMMENT", "kept"),
                ("_STATISTICS_TAGS", "OWN_COUNT"),
            ],
        ),
        // the first track has a tag of that name, which it does not list
        tag(vec![uid(21)], &[("OWN_COUNT", "not a statistic here")]),
    ];
    let source: Vec<u8> = source.iter().flat_map(Element::bytes).collect();
    head.add_tags(&Tags::from_source(&source).unwrap());
    let (file, _) = muxed(head, &[(first, key(0, b"a")), (second, key(0, b"bb"))]);
    let document = valid(&file);
    assert!(document.first("Info").unwrap().child("DateUTC").is_none());

    let tags = tags_of(&document);
    let names = |tag: &TagRead| -> Vec<String> { tag.2.iter().map(|(n, _)| n.clone()).collect() };
    let ours = ["BPS", "DURATION", "NUMBER_OF_FRAMES", "NUMBER_OF_BYTES"];
    let with_statistics: Vec<&TagRead> = (tags.iter())
        .filter(|tag| tag.2.iter().any(|(name, _)| name == "NUMBER_OF_BYTES"))
        .collect();
    assert_eq!(
        with_statistics.len(),
        2,
        "one Tag of statistics a track: {tags:#?}"
    );
    for tag in &with_statistics {
        assert_eq!(tag.1.len(), 1, "of a track alone");
        let names = names(tag);
        for name in ours {
            assert_eq!(names.iter().filter(|n| *n == name).count(), 1, "{name}");
        }
        assert!(
            !names.iter().any(|name| name.contains("DATE")),
            "nothing is dated"
        );
        let listed = tag
            .2
            .iter()
            .find(|(name, _)| name == "_STATISTICS_TAGS")
            .unwrap();
        let listed: Vec<&str> = listed.1.split(' ').collect();
        for name in ours {
            assert!(listed.contains(&name), "_STATISTICS_TAGS lists {name}");
        }
    }
    let frames = |uid: u64| {
        let tag = with_statistics.iter().find(|tag| tag.1 == [uid]).unwrap();
        let bytes = tag
            .2
            .iter()
            .find(|(name, _)| name == "NUMBER_OF_BYTES")
            .unwrap();
        bytes.1.clone()
    };
    assert_eq!((frames(21).as_str(), frames(22).as_str()), ("1", "2"));

    // what else the Tags say stays, and no Tag is left without a SimpleTag
    let all: Vec<(Vec<u64>, Vec<String>)> =
        tags.iter().map(|tag| (tag.1.clone(), names(tag))).collect();
    assert!(all.iter().all(|(_, names)| !names.is_empty()), "{all:#?}");
    assert!(
        all.contains(&(vec![21, 22], vec!["COMMENT".to_owned()])),
        "{all:#?}"
    );
    assert!(
        all.iter()
            .any(|(uids, names)| uids == &[21] && names == &["TITLE"])
    );
    assert!(
        all.iter()
            .any(|(uids, names)| uids == &[21] && names[0] == "ARTIST")
    );
    assert!(
        all.iter()
            .any(|(uids, names)| uids == &[22] && names[0] == "COMMENT")
    );
    // a name the second track lists is no statistic of the first
    assert!(
        all.iter()
            .any(|(uids, names)| uids == &[21] && names.contains(&"OWN_COUNT".to_owned())),
        "{all:#?}"
    );
    assert!(
        !all.iter()
            .any(|(uids, names)| uids == &[22] && names.contains(&"OWN_COUNT".to_owned()))
    );
}

/// A finished file's Segment states its size, and ends where the file
/// does. It is of unknown size only while the file is written
#[test]
fn a_finished_segment_states_its_size() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
    let document = valid(&file);
    assert!(!document.segment.unknown_size);
    assert_eq!(document.segment.data.end, file.len());
    assert_eq!(document.segment.data.start - document.segment.at, 4 + 8);
}

/// `AttachmentData::Stream` is "`length` bytes": a stream that holds more
/// gives its first `length` bytes, and what follows lies where the
/// SeekHead says (RFC 9559 5.1.1.1.2)
#[test]
fn chapters_after_a_streamed_attachment_lie_where_the_seek_head_says() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let atom = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
        ],
    );
    let chapters = Element::Master(CHAPTERS, vec![Element::Master(EDITION_ENTRY, vec![atom])]);
    head.set_chapters(Chapters::from_source(&chapters.data()).unwrap());
    let longer: Vec<u8> = (0..5000u32).map(|n| n as u8).collect();
    for (name, length) in [
        ("first.bin", 3000u64),
        ("second.bin", 0),
        ("third.bin", 5000),
    ] {
        let attachment = Attachment {
            name: name.to_owned(),
            media_type: "application/octet-stream".to_owned(),
            description: None,
            uid: None,
            data: AttachmentData::Stream {
                length,
                data: Box::new(Cursor::new(longer.clone())),
            },
        };
        head.add_attachment(attachment).unwrap();
    }
    let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
    let document = valid(&file);
    let attachments = document.first("Attachments").unwrap();
    let data: Vec<&[u8]> = (attachments.all("AttachedFile"))
        .map(|file_node| file_node.child("FileData").unwrap().bytes(&file))
        .collect();
    assert_eq!(data, [&longer[..3000], &[], &longer[..]]);
    assert_eq!(
        document.first("Chapters").unwrap().bytes(&file),
        chapters.data()
    );
    assert_eq!(document.first("SeekHead").unwrap().all("Seek").count(), 6);
}

/// RFC 9559 5.1.6.1.5: FileUID has "range: not 0". An attachment given a
/// UID of 0 gets one drawn
#[test]
fn a_file_uid_of_0_is_drawn_anew() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let attachment = Attachment {
        name: "a.bin".to_owned(),
        media_type: "application/octet-stream".to_owned(),
        description: None,
        uid: Some(0),
        data: AttachmentData::Bytes(b"data".to_vec()),
    };
    assert_ne!(head.add_attachment(attachment).unwrap(), 0);
    let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
    let document = valid(&file);
    let attached = document
        .first("Attachments")
        .unwrap()
        .child("AttachedFile")
        .unwrap();
    assert_ne!(attached.uint_of("FileUID", &file), Some(0));
}

/// RFC 9559 7: "DocTypeVersion MUST be equal to or greater than the
/// highest Matroska version number of any element present". ChapterAtom is
/// recursive (5.1.7.1.4), so an element of version 5 counts in a nested
/// one too
#[test]
fn an_element_of_version_5_in_a_nested_chapter_makes_the_file_version_5() {
    let nested = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 4),
            Element::uint(CHAPTER_TIME_START, 0),
            Element::uint(0x4588, 1),
        ],
    );
    let middle = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 3),
            Element::uint(CHAPTER_TIME_START, 0),
            nested,
        ],
    );
    let outer = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 2),
            Element::uint(CHAPTER_TIME_START, 0),
            middle,
        ],
    );
    let chapters = Element::Master(EDITION_ENTRY, vec![outer]).bytes();
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    head.set_chapters(Chapters::from_source(&chapters).unwrap());
    let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
    let document = Document::read(&file);
    assert_eq!(document.ebml.uint_of("DocTypeVersion", &file), Some(5));
}

/// A video track whose entry comes late is the first video track from
/// then on: each of its keyframes but the first starts a cluster, which is
/// the muxer's rule and mkvmerge's, audio gets no cue point beside it, and
/// its packets without a duration last its DefaultDuration
#[test]
fn a_video_track_whose_entry_comes_late_is_a_video_track_from_then_on() {
    let mut head = Head::new(options());
    let sound = head.add_track(audio(12)).unwrap();
    let late = head.reserve_track(300, None, false).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(sound, &key(0, b"a")).unwrap();
    let default = Element::uint(DEFAULT_DURATION, 40_000_000);
    muxer
        .replace_entry(late, video_with(16, vec![default]))
        .unwrap();
    for (millis, keyframe) in [
        (0u64, true),
        (40, false),
        (80, true),
        (120, false),
        (160, true),
    ] {
        let mut packet = Packet::new(MILLIS(millis), b"v");
        packet.keyframe = keyframe;
        muxer.write(late, &packet).unwrap();
        muxer.write(sound, &key(millis + 600, b"a")).unwrap();
    }
    let finished = muxer.finish().unwrap();
    assert_eq!(
        finished.tracks[1].duration,
        MILLIS(200),
        "160 ms and a frame"
    );
    let file = finished.output.into_inner();
    let document = valid(&file);
    let blocks = document.blocks();
    let clusters: Vec<usize> = (document.segment.all("Cluster"))
        .map(|cluster| document.segment_position(cluster))
        .collect();
    assert_eq!(clusters.len(), 3);
    for (cluster, time) in clusters[1..].iter().zip([80, 160]) {
        let first = blocks
            .iter()
            .find(|block| block.cluster == *cluster)
            .unwrap();
        assert_eq!((first.track, first.time), (2, time));
    }
    assert_eq!(cue_times(&document, 2), [0, 80, 160]);
    // the audio's first block came ahead of the video's entry
    assert_eq!(cue_times(&document, 1), [0]);
}

/// Four choices, each mkvmerge's and none the RFC's:
///
/// - a reference ahead of its block that rounds to 0 ticks is written as
///   +1, on the side it lay;
/// - without video, an audio block exactly half a second after the last
///   cue point gets one;
/// - a cue point has a CueDuration for a subtitle block that lasts, and
///   for no other;
/// - a cluster that ended for its size leaves the next one its whole size:
///   ten frames of 400,000 bytes are clusters of 4, 4 and 2
#[test]
fn the_choices_of_rounding_cueing_and_cluster_size() {
    let mut head = Head::new(options());
    let default = Element::uint(DEFAULT_DURATION, 40_000_000);
    let video = head.add_track(video_with(11, vec![default])).unwrap();
    let text = head.add_track(subtitles(13)).unwrap();
    let ahead = [300_000i64, -300_000];
    let mut referencing = Packet::new(MILLIS(40), b"b");
    referencing.references = &ahead;
    let mut lasting = key(0, b"k");
    lasting.duration = Some(MILLIS(40));
    lasting.keep_duration = true;
    let mut empty = key(10, b"a line of no duration");
    empty.duration = Some(Duration::ZERO);
    empty.keep_duration = true;
    let packets = [(video, lasting), (video, referencing), (text, empty)];
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    assert_eq!(document.blocks()[1].references, [1, -1]);
    let durations: Vec<Option<u64>> = (document.first("Cues").unwrap().walk().into_iter())
        .filter(|node| node.name() == "CueTrackPositions")
        .map(|positions| positions.uint_of("CueDuration", &file))
        .collect();
    assert_eq!(
        durations,
        [None, None],
        "the video keyframe, and the line of no duration"
    );

    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let packets: Vec<_> = (0..9).map(|n| (track, key(n * 250, b"a"))).collect();
    let (file, _) = muxed(head, &packets);
    assert_eq!(cue_times(&valid(&file), 1), [0, 500, 1000, 1500, 2000]);

    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let frame = vec![0x55; 400_000];
    let packets: Vec<_> = (0..10).map(|n| (track, key(n * 10, &frame))).collect();
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    let blocks = document.blocks();
    let sizes: Vec<usize> = (document.segment.all("Cluster"))
        .map(|cluster| {
            let at = document.segment_position(cluster);
            blocks.iter().filter(|block| block.cluster == at).count()
        })
        .collect();
    assert_eq!(sizes, [4, 4, 2]);
}

/// A source file of one audio track with `fields` more in its entry, and
/// `clusters`
fn source(fields: Vec<Element>, clusters: Vec<Element>) -> Vec<u8> {
    let info = Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            Element::Data(MUXING_APP, b"a library".to_vec()),
            Element::Data(WRITING_APP, b"an app".to_vec()),
        ],
    );
    let mut entry = vec![
        Element::uint(TRACK_TYPE, 2),
        Element::Data(CODEC_ID, b"A_AC3".to_vec()),
    ];
    entry.extend(fields);
    let mut segment = vec![
        info,
        Element::Master(TRACKS, vec![track_entry(1, 12, entry)]),
    ];
    segment.extend(clusters);
    matroska(segment)
}

/// RFC 9559 11.2: a block lies at Cluster\\Timestamp + block timestamp *
/// TrackTimestampScale. A block 3 track ticks of 10 before a cluster at 20
/// lies 10 ticks before 0, and the file moves by that. 5.1.4.1.15 has
/// "range: > 0x0p+0": a scale of 0 or below is none, and the blocks keep
/// the times a reader without the element gives
#[test]
fn a_tracks_scale_counts_in_the_look_for_a_block_before_0_and_only_in_its_range() {
    let scale = |scale: f64| Element::Data(0x23314F, scale.to_be_bytes().to_vec());
    let clusters = || {
        vec![cluster(
            20,
            vec![simple_block(1, -3, b"a"), simple_block(1, 5, b"b")],
        )]
    };
    let times = |file: &[u8]| {
        let mut reader = MatroskaFile::open(Cursor::new(file)).unwrap();
        let moved = reader.moved_by().unwrap();
        let mut times = Vec::new();
        while let Some((_, packet)) = reader.next_packet().unwrap() {
            times.push(packet.time);
        }
        assert_eq!(reader.take_warnings(), []);
        (moved, times)
    };
    // 20 - 30 = -10, and 20 + 50 = 70: moved by 10 they lie at 0 and 80
    assert_eq!(
        times(&source(vec![scale(10.0)], clusters())),
        (MILLIS(10), vec![MILLIS(0), MILLIS(80)])
    );
    for out_of_range in [0.0, -10.0, f64::NAN, f64::INFINITY] {
        assert_eq!(
            times(&source(vec![scale(out_of_range)], clusters())),
            (MILLIS(0), vec![MILLIS(17), MILLIS(25)]),
            "a scale of {out_of_range}"
        );
    }
}

/// RFC 9559 5.1.4.1.16: MaxBlockAdditionID is "The maximum value of
/// BlockAddID", over all the track's blocks. That a BlockAddID of 1, the
/// element's default, is written all the same is the muxer's choice
#[test]
fn max_block_addition_id_is_the_highest_of_all_the_tracks_blocks() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let mut packets = Vec::new();
    for (n, id) in [4u64, 9, 1, 2].into_iter().enumerate() {
        let mut packet = key(n as u64 * 40, b"frame");
        packet.additions = Additions::one(id, b"more");
        packets.push((track, packet));
    }
    packets.push((track, key(160, b"frame")));
    let (file, _) = muxed(head, &packets);
    let document = valid(&file);
    let entry = document
        .first("Tracks")
        .unwrap()
        .child("TrackEntry")
        .unwrap();
    assert_eq!(entry.uint_of("MaxBlockAdditionID", &file), Some(9));
    let ids: Vec<Option<u64>> = (document.segment.walk().into_iter())
        .filter(|node| node.name() == "BlockMore")
        .map(|more| more.uint_of("BlockAddID", &file))
        .collect();
    assert_eq!(ids, [Some(4), Some(9), Some(1), Some(2)]);
}

/// The bound of 65,535 blocks a cluster is mkvmerge's, and the muxer's
/// choice: RFC 9559 has none
#[test]
fn a_cluster_holds_65535_blocks_at_the_most() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    // 70,000 blocks within the 5 s a cluster spans
    for n in 0..70_000u64 {
        let mut packet = key(0, b"a");
        packet.time = Duration::from_micros(n * 50);
        muxer.write(track, &packet).unwrap();
    }
    let file = muxer.finish().unwrap().output.into_inner();
    let document = Document::read(&file);
    assert_eq!(document.violations, Vec::<String>::new());
    let counts: Vec<usize> = (document.segment.all("Cluster"))
        .map(|cluster| cluster.all("SimpleBlock").count())
        .collect();
    assert_eq!(counts, [65_535, 4_465]);
}
