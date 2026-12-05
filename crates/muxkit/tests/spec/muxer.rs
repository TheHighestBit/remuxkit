//! The muxer, held to the RFCs by the oracle. A test hands the muxer
//! packets, has the oracle find the file valid, and then compares what the
//! oracle reads from RFC 9559 with what the muxer was given. A rule that
//! is the muxer's own choice, most often mkvmerge's, says so

use std::io::{Cursor, Seek, Write};
use std::num::NonZeroU64;
use std::time::{Duration, UNIX_EPOCH};

use muxkit::{
    Additions, Attachment, AttachmentData, Finished, Frames, Head, MatroskaFile, Muxer,
    MuxerOptions, Packet, TimestampScale, TrackEntry, TrackNumber,
};

use super::*;

const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const DEFAULT_DURATION: u32 = 0x23E383;
const FLAG_LACING: u32 = 0x9C;
const MAX_BLOCK_ADDITION_ID: u32 = 0x55EE;
const TARGET_TYPE_VALUE: u32 = 0x68CA;
const TAG_TRACK_UID: u32 = 0x63C5;
const VOID: u32 = 0xEC;

const MILLIS: fn(u64) -> Duration = Duration::from_millis;

/// Options that give the same bytes on every run, at a scale of 1 ms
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

    // the muxer numbers the track anew
    TrackEntry::from_source(&track_entry(99, uid, fields).data()).unwrap()
}

fn video(uid: u64) -> TrackEntry {
    let size = vec![
        Element::uint(PIXEL_WIDTH, 64),
        Element::uint(PIXEL_HEIGHT, 64),
    ];
    entry_of(1, "V_MPEG2", uid, vec![Element::Master(VIDEO, size)])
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

/// The file a muxer of `head` writes of `packets`, and what it says of it
fn muxed(head: Head, packets: &[(TrackNumber, Packet)]) -> (Vec<u8>, Finished<Cursor<Vec<u8>>>) {
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for (track, packet) in packets {
        muxer.write(*track, packet).unwrap();
    }
    let finished = muxer.finish().unwrap();

    (finished.output.get_ref().clone(), finished)
}

/// A head of a video, an audio and a subtitle track, with their numbers
fn three_tracks() -> (Head, [TrackNumber; 3]) {
    let mut head = Head::new(options());
    let tracks = [video(11), audio(12), subtitles(13)].map(|e| head.add_track(e).unwrap());

    (head, tracks)
}

/// `file` breaks no rule of the RFCs, and every position a seek depends on
/// names what it says: the SeekHead's elements, and each cue point's
/// cluster and block
fn valid_and_seekable(file: &[u8]) -> Document<'_> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.mkv");
    fs::write(&path, file).unwrap();
    let checked = muxkit::check(&path);
    assert!(checked.is_ok(), "{checked:?}");

    valid(file)
}

/// What the oracle reads of track `track`: each block's time in ticks and
/// its frames
fn frames_of(blocks: &[Block], track: TrackNumber) -> Vec<(i64, Vec<Vec<u8>>)> {
    let of_track = blocks.iter().filter(|block| block.track == track.get());
    of_track
        .map(|block| (block.time, block.frames.clone()))
        .collect()
}

/// A muxed file is a valid Matroska file whose every seek position holds,
/// and each track decodes to the frames it was given, at their times
#[test]
fn a_muxed_file_is_valid_and_holds_what_it_was_given() {
    let (head, [video, audio, text]) = three_tracks();
    let mut line = key(40, b"a line");
    line.duration = Some(MILLIS(900));
    line.keep_duration = true;
    let packets = [
        (video, key(0, b"v0")),
        (audio, key(0, b"a0")),
        (audio, key(32, b"a32")),
        (video, Packet::new(MILLIS(40), b"v40")),
        (text, line),
        (audio, key(64, b"a64")),
        (video, key(80, b"v80")),
    ];
    let (file, finished) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    let blocks = document.blocks();

    for track in [video, audio, text] {
        let given: Vec<(i64, Vec<Vec<u8>>)> = (packets.iter())
            .filter(|(of, _)| *of == track)
            .map(|(_, p)| {
                (
                    p.time.as_millis() as i64,
                    vec![p.frames.only().unwrap().to_vec()],
                )
            })
            .collect();
        assert_eq!(frames_of(&blocks, track), given, "track {}", track.get());
    }
    let keyframes: Vec<bool> = (blocks.iter())
        .filter(|block| block.track == video.get())
        .map(|block| block.keyframe)
        .collect();
    assert_eq!(keyframes, [true, false, true]);

    // the crate's own reader gives the same packets back
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut read = Vec::new();
    while let Some((track, packet)) = reader.next_packet().unwrap() {
        read.push((track, packet.time, packet.frames.only().unwrap().to_vec()));
    }
    let given: Vec<_> = (packets.iter())
        .map(|(track, p)| (track.get(), p.time, p.frames.only().unwrap().to_vec()))
        .collect();
    assert_eq!(read, given);
    assert_eq!(reader.take_warnings(), []);

    assert_eq!(finished.duration, Some(MILLIS(940)));
}

/// RFC 9559 5.1.2: Info names the app that muxed the file and the app that
/// wrote it (5.1.2.13, 5.1.2.14), and its Duration counts in ticks (5.1.2.10).
/// That the Duration runs from the earliest block's time to the latest
/// block's end is mkvmerge's rule
#[test]
fn info_says_who_wrote_the_file_and_how_long_it_lasts() {
    let (mut head, [video, _, _]) = three_tracks();
    head = {
        let mut options = options();
        options.title = Some("A title".to_owned());
        let mut titled = Head::new(options);
        for entry in [self::video(11), audio(12), subtitles(13)] {
            titled.add_track(entry).unwrap();
        }
        drop(head);
        titled
    };
    let mut last = key(2000, b"v");
    last.duration = Some(MILLIS(40));
    let (file, finished) = muxed(head, &[(video, key(1000, b"v")), (video, last)]);
    let document = valid_and_seekable(&file);
    let info = document.first("Info").unwrap();
    assert!(
        info.text_of("MuxingApp", &file)
            .unwrap()
            .starts_with("muxkit ")
    );
    assert_eq!(info.text_of("WritingApp", &file).unwrap(), "an app 1.0");
    assert_eq!(info.text_of("Title", &file).unwrap(), "A title");
    assert_eq!(info.uint_of("TimestampScale", &file), Some(1_000_000));
    assert_eq!(info.child("SegmentUUID").unwrap().bytes(&file), [7; 16]);
    // DateUTC counts nanoseconds from 2001 (RFC 8794 7.6)
    let date = info.child("DateUTC").unwrap().int(&file);
    assert_eq!(date, (1_700_000_000 - 978_307_200) * 1_000_000_000);

    let duration = info.child("Duration").unwrap().bytes(&file);
    let ticks = f64::from_be_bytes(duration.try_into().unwrap());
    assert_eq!(ticks, 1040.0);
    assert_eq!(finished.duration, Some(MILLIS(1040)));
}

/// A file without a block has no Duration, and is a valid file all the
/// same: Duration is optional (RFC 9559 5.1.2.10)
#[test]
fn a_file_without_a_block_is_valid_and_states_no_duration() {
    let (head, _) = three_tracks();
    let (file, finished) = muxed(head, &[]);
    let document = valid_and_seekable(&file);
    assert!(document.first("Info").unwrap().child("Duration").is_none());
    assert!(document.first("Cluster").is_none());
    assert!(document.first("Cues").is_none());
    assert_eq!(finished.duration, None);
}

/// The layout is the muxer's choice, and mkvmerge's: the SeekHead, Info,
/// Tracks, Attachments, Chapters, the clusters, Cues, Tags. Info and
/// Tracks are each followed by a Void of the room asked for or a little
/// more, which an edit in place fills
#[test]
fn the_layout_is_the_one_an_edit_in_place_plans_with() {
    let (mut head, [video, _, _]) = three_tracks();
    head.set_chapters(muxkit::Chapters::from_source(&chapters().data()).unwrap());
    let attachment = Attachment {
        name: "a.txt".to_owned(),
        media_type: "text/plain".to_owned(),
        description: None,
        uid: Some(5),
        data: AttachmentData::Bytes(b"data".to_vec()),
    };
    head.add_attachment(attachment).unwrap();
    let (file, _) = muxed(head, &[(video, key(0, b"v"))]);
    let document = valid_and_seekable(&file);
    let children = &document.segment.children;
    let order: Vec<&str> = children.iter().map(|node| node.name()).collect();
    let expected = [
        "SeekHead",
        "Void",
        "Info",
        "Void",
        "Tracks",
        "Void",
        "Attachments",
        "Chapters",
        "Cluster",
        "Cues",
        "Tags",
    ];
    assert_eq!(order, expected);

    let voids: Vec<usize> = (children.iter())
        .filter(|node| node.id == VOID)
        .map(|node| node.data.end - node.at)
        .collect();
    assert!(voids[1] >= 1024 && voids[1] < 1100, "after Info: {voids:?}");
    assert!(
        voids[2] >= 1024 && voids[2] < 1100,
        "after Tracks: {voids:?}"
    );

    // RFC 9559 6.3 asks for every Top-Level Element in a SeekHead. That
    // the clusters are left out is mkvmerge's choice, and the plan's
    let listed = document.first("SeekHead").unwrap().all("Seek").count();
    assert_eq!(listed, 6);
}

/// RFC 9559 10.1: a block's time is a signed 16 bits from its cluster's
/// Timestamp. Blocks that lie further apart than that go to clusters of
/// their own, at any scale. That a cluster's Timestamp is its earliest
/// block's time, and that its blocks span 5 s or 32,700 ticks at the most,
/// is mkvmerge's rule
#[test]
fn blocks_too_far_apart_for_one_cluster_go_to_clusters_of_their_own() {
    for (scale, times) in [
        (1_000_000u64, vec![0u64, 4000, 5000, 5001, 70_000, 71_000]),
        (20_832, vec![0, 500, 681, 682, 3000]),
        (1, vec![0, 1, 2]),
    ] {
        let mut options = options();
        options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(scale).unwrap());
        let mut head = Head::new(options);
        let track = head.add_track(audio(12)).unwrap();
        let frames: Vec<Vec<u8>> = (0..times.len()).map(|n| vec![n as u8; 3]).collect();
        let packets: Vec<_> = (times.iter().zip(&frames))
            .map(|(time, frame)| (track, key(*time, frame)))
            .collect();
        let (file, _) = muxed(head, &packets);
        let document = valid_and_seekable(&file);
        let blocks = document.blocks();

        // each time comes back to the nearest tick
        let ticks: Vec<i64> = blocks.iter().map(|block| block.time).collect();
        let expected: Vec<i64> = (times.iter())
            .map(|millis| ((millis * 1_000_000 + scale / 2) / scale) as i64)
            .collect();
        assert_eq!(ticks, expected, "scale {scale}");

        for cluster in document.segment.all("Cluster") {
            let at = document.segment_position(cluster);
            let timestamp = cluster.uint_of("Timestamp", &file).unwrap() as i64;
            let of_cluster = blocks.iter().filter(|block| block.cluster == at);
            let own: Vec<i64> = of_cluster.map(|block| block.time - timestamp).collect();
            let most = (5_000_000_000 / scale).min(32_700) as i64;
            assert!(own.iter().all(|own| (0..=most).contains(own)), "{own:?}");
            assert_eq!(own.iter().min(), Some(&0), "the earliest block's time");
        }
    }
}

/// A cluster starts at each keyframe of the first video track but its
/// first, so a seek to a keyframe reads from a cluster's start. The rule
/// is mkvmerge's, and the WebM guidelines ask for it
#[test]
fn a_cluster_starts_at_each_keyframe_of_the_first_video_track() {
    let (head, [video, audio, _]) = three_tracks();
    let packets = [
        (audio, key(0, b"a")),
        (video, key(0, b"k1")),
        (video, Packet::new(MILLIS(40), b"p")),
        (audio, key(40, b"a")),
        (video, key(80, b"k2")),
        (audio, key(80, b"a")),
        (video, key(120, b"k3")),
    ];
    let (file, _) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    let blocks = document.blocks();
    let clusters: Vec<usize> = (document.segment.all("Cluster"))
        .map(|cluster| document.segment_position(cluster))
        .collect();
    assert_eq!(clusters.len(), 3);
    for (cluster, frame) in clusters[1..].iter().zip([b"k2", b"k3"]) {
        let first = blocks.iter().find(|block| block.cluster == *cluster);
        assert_eq!(first.unwrap().payload, frame);
    }
}

/// A cluster ends once its frames pass 1,500,000 bytes, so a file of large
/// frames is not one cluster. The bound is mkvmerge's. RFC 9559 25.1
/// recommends five megabytes at the most
#[test]
fn a_cluster_ends_once_its_frames_pass_its_size() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let frame = vec![0x55; 400_000];
    let packets: Vec<_> = (0..10).map(|n| (track, key(n * 10, &frame))).collect();
    let (file, _) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    let sizes: Vec<usize> = (document.segment.all("Cluster"))
        .map(|cluster| cluster.data.len())
        .collect();
    assert!(sizes.len() >= 2, "{sizes:?}");
    assert!(sizes.iter().all(|size| *size <= 5_000_000), "{sizes:?}");
    assert_eq!(document.blocks().len(), 10);
}

/// Packets that come out of the order of their times are written in the
/// order they come, each at its time. A cluster's Timestamp is then still
/// its earliest block's, so no block lies before its cluster
#[test]
fn packets_out_of_time_order_keep_their_order_and_their_times() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let packets = [
        (track, key(100, b"i")),
        (track, Packet::new(MILLIS(220), b"p")),
        (track, Packet::new(MILLIS(60), b"b")),
        (track, Packet::new(MILLIS(140), b"b")),
    ];
    let (file, _) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    let blocks = document.blocks();
    let times: Vec<i64> = blocks.iter().map(|block| block.time).collect();
    assert_eq!(times, [100, 220, 60, 140]);
    let cluster = document.first("Cluster").unwrap();
    assert_eq!(cluster.uint_of("Timestamp", &file), Some(60));
}

/// RFC 9559 10.4: "When a frame in a BlockGroup is not a RAP, the
/// BlockGroup MUST contain at least a ReferenceBlock". So a packet that is
/// no keyframe and needs a group names a reference, whether it was given
/// one or not. That the muxer never writes one of 0, which some readers
/// take for none, is its choice
#[test]
fn a_block_that_is_no_keyframe_reads_as_none_in_a_group_too() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let grouped = |millis: u64, frame: &'static [u8]| {
        let mut packet = Packet::new(MILLIS(millis), frame);
        packet.duration = Some(MILLIS(7));
        packet.keep_duration = true;
        packet
    };
    let mut keyframe = grouped(0, b"key");
    keyframe.keyframe = true;
    let references = [-40_000_000, 0];
    let mut given = grouped(80, b"given");
    given.references = &references;
    let packets = [
        (track, grouped(0, b"first of its track")),
        (track, keyframe),
        (track, grouped(0, b"at the tick of the one before")),
        (track, grouped(40, b"after")),
        (track, given),
    ];
    let (file, _) = muxed(head, &packets);
    let blocks = valid_and_seekable(&file).blocks();
    let keyframes: Vec<bool> = blocks.iter().map(|block| block.keyframe).collect();
    assert_eq!(keyframes, [false, true, false, false, false]);

    let references: Vec<&[i64]> = blocks.iter().map(|block| &block.references[..]).collect();
    assert_eq!(references, [&[-1][..], &[], &[-1], &[-40], &[-40, -1]]);
}

/// A block without a BlockDuration lasts its track's DefaultDuration (RFC
/// 9559 5.1.4.1.13, 5.1.3.5.3). The muxer writes a BlockDuration, and so a
/// BlockGroup, when the packet asks for it, or when it is not what the
/// DefaultDuration says. The rule is mkvmerge's, and keeps a kept track's
/// SimpleBlocks SimpleBlocks
#[test]
fn a_block_duration_is_written_where_the_default_does_not_say_it() {
    let mut head = Head::new(options());
    let default = Element::uint(DEFAULT_DURATION, 40_000_000);
    let with_default = head
        .add_track(entry_of(1, "V_MPEG2", 11, vec![default]))
        .unwrap();
    let without = head.add_track(audio(12)).unwrap();
    let lasting = |millis: u64, lasts: u64, keep: bool| {
        let mut packet = key(millis, b"f");
        packet.duration = Some(MILLIS(lasts));
        packet.keep_duration = keep;
        packet
    };
    let packets = [
        (with_default, lasting(0, 40, false)),
        (with_default, lasting(40, 40, true)),
        (with_default, lasting(80, 25, false)),
        (with_default, key(120, b"f")),
        (without, lasting(0, 32, false)),
        (without, lasting(32, 32, true)),
    ];
    let (file, finished) = muxed(head, &packets);
    let blocks = valid_and_seekable(&file).blocks();
    let durations: Vec<Option<u64>> = blocks.iter().map(|block| block.duration).collect();
    assert_eq!(durations, [None, Some(40), Some(25), None, None, Some(32)]);

    // a packet that states no duration lasts the DefaultDuration
    assert_eq!(finished.tracks[0].duration, MILLIS(160));
}

/// A subtitle's end rounds as a time, as mkvmerge rounds it, so a line
/// ends at the tick nearest to its end and not a tick off: at a scale of
/// 1 ms, a line from 0.6 ms that lasts 0.6 ms ends at tick 1
#[test]
fn a_subtitles_duration_is_its_rounded_end_less_its_rounded_start() {
    let mut head = Head::new(options());
    let text = head.add_track(subtitles(13)).unwrap();
    let mut line = Packet::new(Duration::from_micros(600), b"a line");
    line.keyframe = true;
    line.duration = Some(Duration::from_micros(600));
    line.keep_duration = true;
    let (file, _) = muxed(head, &[(text, line)]);
    let blocks = valid_and_seekable(&file).blocks();
    assert_eq!((blocks[0].time, blocks[0].duration), (1, Some(0)));
}

/// RFC 9559 10.3: a lace holds its frames, each to its last byte. A kept
/// track's laces stay laces, block for block, which is this plan's choice
/// against mkvmerge's, but for a lace of one frame: "Lacing MUST NOT be
/// used to store a single frame". The form of a lace is the muxer's
/// choice: fixed-size for frames of one size, EBML for others, and Xiph
/// for a lace with an empty frame ahead of its last, which libmatroska
/// does not read from an EBML lace. RFC 9559 10.3 also says "When the
/// FlagLacing ... is set to 0, all blocks of that track MUST NOT use
/// lacing", so an entry that says 0 says 1 once a lace is written
#[test]
fn a_lace_holds_its_frames_and_its_track_allows_lacing() {
    let mut head = Head::new(options());
    let unlaced = Element::uint(FLAG_LACING, 0);
    let laced = head
        .add_track(entry_of(2, "A_MPEG/L3", 12, vec![unlaced.clone()]))
        .unwrap();
    let plain = head
        .add_track(entry_of(2, "A_AC3", 14, vec![unlaced]))
        .unwrap();

    let frames_of_sizes = |sizes: &[usize]| -> (Vec<u8>, Vec<std::ops::Range<usize>>) {
        let mut data = Vec::new();
        let mut ranges = Vec::new();
        for (n, size) in sizes.iter().enumerate() {
            ranges.push(data.len()..data.len() + size);
            data.extend(std::iter::repeat_n((n % 251) as u8 + 1, *size));
        }
        (data, ranges)
    };
    let laces = [
        frames_of_sizes(&[5, 5, 5]),
        frames_of_sizes(&[800, 500, 1000, 3]),
        frames_of_sizes(&[1, 9000, 1, 70, 6]),
        frames_of_sizes(&[40]),
        frames_of_sizes(&[2; 256]),
        frames_of_sizes(&[0, 3, 0]),
    ];
    let mut packets = Vec::new();
    for (n, (data, ranges)) in laces.iter().enumerate() {
        let mut packet = key(n as u64 * 10, &[]);
        packet.frames = Frames::laced(data, ranges);
        packets.push((laced, packet));
    }
    packets.push((plain, key(0, b"one frame")));
    let (file, finished) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    let blocks = document.blocks();

    for (block, (data, ranges)) in blocks.iter().zip(&laces) {
        let given: Vec<Vec<u8>> = ranges.iter().map(|r| data[r.clone()].to_vec()).collect();
        assert_eq!(block.frames, given);
    }
    // the lacing bits: 0 for none, 1 Xiph, 2 fixed-size, 3 EBML
    let forms: Vec<u8> = blocks.iter().map(|block| block.lacing).collect();
    assert_eq!(forms, [2, 3, 3, 0, 2, 1, 0]);

    let entries: Vec<&oracle::Node> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(entries[0].uint_of("FlagLacing", &file), Some(1));
    assert_eq!(
        entries[1].uint_of("FlagLacing", &file),
        Some(0),
        "no lace, no change"
    );

    // a frame of a lace counts as a frame
    assert_eq!(finished.tracks[0].frames, 3 + 4 + 5 + 1 + 256 + 3);
}

/// A lace's count of frames less one takes one byte (RFC 9559 10.3), so no
/// lace holds more than 256
#[test]
fn a_lace_of_more_frames_than_one_holds_is_refused() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let data = vec![0; 257];
    let ranges: Vec<_> = (0..257).map(|n| n..n + 1).collect();
    let mut packet = key(0, &[]);
    packet.frames = Frames::laced(&data, &ranges);
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    assert!(muxer.write(track, &packet).is_err());
}

/// What a BlockGroup holds beside its frames comes back as it was given:
/// each BlockMore with its BlockAddID (RFC 9559 5.1.3.5.2), the
/// DiscardPadding (5.1.3.5.7), the CodecState (5.1.3.5.6) and the children
/// the packet does not name. MaxBlockAdditionID is "The maximum value of
/// BlockAddID" (5.1.4.1.16) of what the track's blocks hold
#[test]
fn a_groups_other_children_come_back_as_they_were_given() {
    let mut head = Head::new(options());
    let stale = Element::uint(MAX_BLOCK_ADDITION_ID, 9);
    let track = head
        .add_track(entry_of(1, "V_MPEG2", 11, vec![stale.clone()]))
        .unwrap();
    let dropped = head
        .add_track(entry_of(1, "V_MPEG2", 15, vec![stale]))
        .unwrap();
    head.leave_out_additions(dropped, &[4]);

    // ReferencePriority, which a packet has no field for (RFC 9559 5.1.3.5.4)
    let unnamed = Element::uint(0xFA, 77).bytes();
    let listed = [(1u64, 0..3usize), (4, 3..8)];
    let mut full = key(0, b"frame");
    full.additions = Additions::listed(b"onefour!", &listed);
    full.discard_padding = Some(-6_500_000);
    full.codec_state = Some(b"a state");
    full.unnamed_children = &unnamed;
    let mut hdr = key(0, b"frame");
    hdr.additions = Additions::one(4, b"left out");
    let (file, finished) = muxed(head, &[(track, full), (dropped, hdr)]);
    let document = valid_and_seekable(&file);
    let blocks = document.blocks();

    let block = &blocks[0];
    assert_eq!(
        block.additions,
        [(1, b"one".to_vec()), (4, b"four!".to_vec())]
    );
    assert_eq!(block.discard_padding, Some(-6_500_000));
    assert_eq!(block.codec_state.as_deref(), Some(&b"a state"[..]));
    assert_eq!(block.others, std::slice::from_ref(&unnamed));
    assert!(block.keyframe);
    assert_eq!(blocks[1].additions, [], "the BlockMore the head left out");

    let entries: Vec<&oracle::Node> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(entries[0].uint_of("MaxBlockAdditionID", &file), Some(4));
    let stale = entries[1].child("MaxBlockAdditionID");
    assert!(stale.is_none(), "no BlockMore, no highest ID");

    // NUMBER_OF_BYTES counts the BlockAdditional bytes too, as mkvmerge does
    assert_eq!(finished.tracks[0].bytes, 5 + 8);
    assert_eq!(finished.tracks[1].bytes, 5);
}

/// Each cue point, by track, as its time in ticks
fn cue_times(document: &Document, track: TrackNumber) -> Vec<u64> {
    let file = document.file;
    let Some(cues) = document.first("Cues") else {
        return Vec::new();
    };

    let mut times = Vec::new();
    for point in cues.all("CuePoint") {
        for positions in point.all("CueTrackPositions") {
            if positions.uint_of("CueTrack", file) == Some(track.get()) {
                times.push(point.uint_of("CueTime", file).unwrap());
            }
        }
    }
    times
}

/// Which blocks get a cue point is the muxer's choice, and mkvmerge's:
/// each keyframe of a video track, and each block of a subtitle track with
/// its CueDuration. Audio gets none beside video. `check` holds each
/// point's positions to its block (RFC 9559 5.1.5.1.2), and the oracle's
/// advice their order by time (22.1)
#[test]
fn cue_points_name_the_keyframes_of_video_and_the_lines_of_subtitles() {
    let (head, [video, audio, text]) = three_tracks();
    let mut line = key(50, b"a line");
    line.duration = Some(MILLIS(700));
    line.keep_duration = true;
    let packets = [
        (video, key(0, b"k")),
        (audio, key(0, b"a")),
        (video, Packet::new(MILLIS(40), b"p")),
        (text, line),
        (audio, key(600, b"a")),
        (video, key(80, b"k")),
    ];
    let (file, _) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    // but for the clusters no SeekHead lists, which is mkvmerge's choice
    // and the plan's, the file follows each SHOULD the oracle knows
    let advice = document.advice.iter();
    let other: Vec<&String> = advice
        .filter(|advice| !advice.contains("Cluster"))
        .collect();
    assert_eq!(other, Vec::<&String>::new());
    assert_eq!(cue_times(&document, video), [0, 80]);
    assert_eq!(cue_times(&document, text), [50]);
    assert_eq!(cue_times(&document, audio), []);

    let cues = document.first("Cues").unwrap();
    let durations: Vec<Option<u64>> = (cues.walk().into_iter())
        .filter(|node| node.name() == "CueTrackPositions")
        .map(|positions| positions.uint_of("CueDuration", &file))
        .collect();
    assert_eq!(durations, [None, Some(700), None]);
}

/// Without a video track an audio track gets a cue point at its first
/// block, and at the first block half a second or more after its last
/// one. The rule is mkvmerge's
#[test]
fn audio_alone_gets_a_cue_point_every_half_second() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let packets: Vec<_> = (0..40).map(|n| (track, key(n * 32, b"a"))).collect();
    let (file, _) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    assert_eq!(cue_times(&document, track), [0, 512, 1024]);
}

/// RFC 9559 5.1.5.1.2.6: CueCodecState is the Segment Position of the
/// CodecState that holds for the cue point's block, and 0 while the state
/// is the entry's. A block that changes its codec's state gets a cue
/// point that says where. 22.1: "If a CuePoint element references a
/// Cluster element that includes a CodecState element, then that CuePoint
/// element MUST use a CueCodecState element", so the cue point of the
/// block ahead of it in that cluster states the 0
#[test]
fn a_block_with_a_codec_state_gets_a_cue_point_that_names_it() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let mut changed = key(100, b"a");
    changed.codec_state = Some(b"new state");
    let (file, _) = muxed(head, &[(track, key(0, b"a")), (track, changed)]);
    let document = valid_and_seekable(&file);
    let cues = document.first("Cues").unwrap();
    let named: Vec<Option<u64>> = (cues.walk().into_iter())
        .filter(|node| node.name() == "CueTrackPositions")
        .map(|positions| positions.uint_of("CueCodecState", &file))
        .collect();

    let states = document.segment.walk();
    let state = states
        .iter()
        .find(|node| node.name() == "CodecState")
        .unwrap();
    let state_at = document.segment_position(state) as u64;
    assert_eq!(named, [Some(0), Some(state_at)]);
    assert_eq!(state.bytes(&file), b"new state");
}

/// The statistics of each track, as tags that name the track alone: a
/// choice, and mkvmerge's. What they say is counted from the blocks
/// written. The tags a source brought are replaced, and what else its Tag
/// says stays
#[test]
fn each_track_gets_statistics_in_place_of_those_its_tags_hold() {
    let (mut head, [video, audio, _]) = three_tracks();
    let level = |uid: u64| {
        vec![
            Element::uint(TARGET_TYPE_VALUE, 50),
            Element::uint(TAG_TRACK_UID, uid),
        ]
    };
    let source = [
        tag(
            level(11),
            &[
                ("BPS", "1"),
                ("NUMBER_OF_FRAMES", "999"),
                ("OLD_COUNT", "5"),
                ("SOURCE_ID", "001011"),
                ("_STATISTICS_WRITING_APP", "another app"),
                ("_STATISTICS_TAGS", "BPS NUMBER_OF_FRAMES OLD_COUNT"),
            ],
        ),
        tag(Vec::new(), &[("TITLE", "of the file")]),
        // of a track of the output, and not at the level of a track
        tag(
            vec![
                Element::uint(TARGET_TYPE_VALUE, 30),
                Element::uint(TAG_TRACK_UID, 12),
            ],
            &[("BPS", "7")],
        ),
    ];
    let tags: Vec<u8> = source.iter().flat_map(Element::bytes).collect();
    head.add_tags(&muxkit::Tags::from_source(&tags).unwrap());
    let mut last = key(1000, &[0; 250]);
    last.duration = Some(MILLIS(1000));
    let packets = [
        (video, key(0, &[0; 250])),
        (video, last),
        (audio, key(0, b"a")),
    ];
    let (file, finished) = muxed(head, &packets);
    let document = valid_and_seekable(&file);

    let mut of_track = std::collections::BTreeMap::new();
    let mut others = Vec::new();
    for tag in document.first("Tags").unwrap().all("Tag") {
        let targets = tag.child("Targets");
        let uid = targets.and_then(|targets| targets.uint_of("TagTrackUID", &file));
        let simple: Vec<(String, String)> = (tag.all("SimpleTag"))
            .map(|s| {
                (
                    s.text_of("TagName", &file).unwrap(),
                    s.text_of("TagString", &file).unwrap(),
                )
            })
            .collect();
        let level = targets.and_then(|targets| targets.uint_of("TargetTypeValue", &file));
        match uid {
            Some(uid) if level != Some(30) => {
                assert!(
                    of_track.insert(uid, simple).is_none(),
                    "two Tags of track {uid}"
                );
            }
            _ => others.push(simple),
        }
    }
    let value = |uid: u64, name: &str| -> Option<&str> {
        let simple: &Vec<(String, String)> = &of_track[&uid];
        let found = simple.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    };

    assert_eq!(value(11, "NUMBER_OF_FRAMES"), Some("2"));
    assert_eq!(value(11, "NUMBER_OF_BYTES"), Some("500"));
    assert_eq!(value(11, "DURATION"), Some("00:00:02.000000000"));
    assert_eq!(value(11, "BPS"), Some("2000"));
    assert_eq!(value(11, "_STATISTICS_WRITING_APP"), Some("an app 1.0"));
    assert_eq!(
        value(11, "_STATISTICS_WRITING_DATE_UTC"),
        Some("2023-11-14 22:13:20")
    );
    assert_eq!(
        value(11, "SOURCE_ID"),
        Some("001011"),
        "what else the Tag says"
    );
    assert_eq!(
        value(11, "OLD_COUNT"),
        None,
        "a statistic the source listed"
    );
    let names = of_track[&11]
        .iter()
        .filter(|(name, _)| name == "BPS")
        .count();
    assert_eq!(names, 1);
    assert_eq!(value(12, "NUMBER_OF_FRAMES"), Some("1"));
    assert_eq!(value(13, "NUMBER_OF_FRAMES"), Some("0"));

    // a Tag of the file stays, and so does one that is not at the level of
    // a track: its BPS is no statistic of the track's blocks
    let title = ("TITLE".to_owned(), "of the file".to_owned());
    let of_a_part = ("BPS".to_owned(), "7".to_owned());
    assert_eq!(others, [vec![title], vec![of_a_part]]);

    let counted = finished.tracks[0];
    assert_eq!((counted.uid, counted.frames, counted.bytes), (11, 2, 500));
    assert_eq!(counted.duration, MILLIS(2000));
}

/// Without statistics the tags come out as they went in, and a file
/// without tags has no Tags
#[test]
fn without_statistics_the_tags_are_the_ones_given() {
    let tags = tag(Vec::new(), &[("TITLE", "of the file")]).bytes();
    for given in [Some(&tags), None] {
        let mut options = options();
        options.statistics = false;
        let mut head = Head::new(options);
        let track = head.add_track(audio(12)).unwrap();
        if let Some(tags) = given {
            head.add_tags(&muxkit::Tags::from_source(tags).unwrap());
        }
        let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
        let document = valid_and_seekable(&file);
        let written = document.first("Tags").map(|tags| tags.bytes(&file));
        assert_eq!(written, given.map(|tags| &tags[..]));
    }
}

/// The scale by the tracks is mkvmerge's: a millisecond with a video
/// track, and without one a little under one sample of the audio track
/// with the highest rate, so that no two samples share a tick
#[test]
fn the_scale_by_the_tracks_is_a_millisecond_with_video_and_a_sample_without() {
    let rate = |hz: f64| {
        let rate = Element::Data(SAMPLING_FREQUENCY, hz.to_be_bytes().to_vec());
        entry_of(2, "A_AC3", 12, vec![Element::Master(AUDIO, vec![rate])])
    };
    let cases: [(Vec<TrackEntry>, u64); 4] = [
        (vec![rate(48_000.0), video(11)], 1_000_000),
        (vec![rate(44_100.0), rate(48_000.0)], 20_832),
        (vec![audio(12)], 124_999),
        (vec![subtitles(13)], 1_000_000),
    ];
    for (entries, scale) in cases {
        let mut options = options();
        options.timestamp_scale = TimestampScale::ByTracks;
        let mut head = Head::new(options);
        let tracks: Vec<_> = entries
            .into_iter()
            .map(|e| head.add_track(e).unwrap())
            .collect();
        let (file, _) = muxed(head, &[(tracks[0], key(1000, b"f"))]);
        let document = valid_and_seekable(&file);
        let info = document.first("Info").unwrap();
        assert_eq!(info.uint_of("TimestampScale", &file), Some(scale));
        let ticks = document.blocks()[0].time as u64;
        assert_eq!(ticks, (1_000_000_000 + scale / 2) / scale);
    }
}

/// RFC 9559 5.1.4.1.1 and 5.1.4.1.2: a TrackNumber and a TrackUID are not
/// 0, and a TrackUID is "A UID that identifies the Track", so no two
/// tracks share one. The tracks are numbered from 1 in the order they are
/// added. A UID is kept where it can be, as a copy keeps it (RFC 9559 8)
#[test]
fn tracks_are_numbered_in_their_order_and_no_two_share_a_uid() {
    let mut head = Head::new(options());
    let without = {
        let fields = vec![
            Element::uint(TRACK_TYPE, 2),
            Element::Data(CODEC_ID, b"A_AC3".to_vec()),
        ];
        TrackEntry::from_source(&Element::Master(0xAE, fields).data()).unwrap()
    };
    let entries = [audio(21), audio(21), audio(0), without, audio(22)];
    let tracks: Vec<TrackNumber> = (entries.into_iter())
        .map(|entry| head.add_track(entry).unwrap())
        .collect();
    let numbers: Vec<u64> = tracks.iter().map(|track| track.get()).collect();
    assert_eq!(numbers, [1, 2, 3, 4, 5]);
    let uids: Vec<u64> = tracks.iter().map(|t| head.track_uid(*t).unwrap()).collect();
    assert_eq!((uids[0], uids[4]), (21, 22), "a UID that is free is kept");

    let packets: Vec<_> = tracks.iter().map(|track| (*track, key(0, b"a"))).collect();
    let (file, finished) = muxed(head, &packets);
    let document = valid_and_seekable(&file);
    let entries = document.first("Tracks").unwrap().all("TrackEntry");
    let written: Vec<(u64, u64)> = entries
        .map(|e| {
            (
                e.uint_of("TrackNumber", &file).unwrap(),
                e.uint_of("TrackUID", &file).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        written,
        numbers
            .iter()
            .copied()
            .zip(uids.clone())
            .collect::<Vec<_>>()
    );
    let mut distinct = uids.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), 5);
    assert!(uids.iter().all(|uid| *uid != 0));
    assert_eq!(
        finished.tracks.iter().map(|t| t.uid).collect::<Vec<_>>(),
        uids
    );

    let of_blocks: Vec<u64> = document.blocks().iter().map(|block| block.track).collect();
    assert_eq!(of_blocks, numbers);
}

/// An entry that is not known when the file starts takes the room the
/// head kept for it, once it comes: the file is valid before and after,
/// and the track's blocks follow its entry
#[test]
fn an_entry_that_comes_late_takes_the_room_kept_for_it() {
    let mut head = Head::new(options());
    let first = head.add_track(audio(12)).unwrap();
    let late = head.reserve_track(200, None, false).unwrap();
    let uid = head.track_uid(late).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(first, &key(0, b"a")).unwrap();
    assert!(
        muxer.write(late, &key(0, b"v")).is_err(),
        "a packet ahead of its entry"
    );

    // an entry that takes more than the room kept for it
    let name = Element::Data(NAME, vec![b'n'; 3000]);
    let large = entry_of(1, "V_MPEG2", 16, vec![name]);
    assert!(muxer.replace_entry(late, large).is_err());

    muxer.replace_entry(late, video(16)).unwrap();
    muxer.write(late, &key(40, b"v")).unwrap();
    let finished = muxer.finish().unwrap();
    let file = finished.output.into_inner();
    let document = valid_and_seekable(&file);
    let entries: Vec<&oracle::Node> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].uint_of("TrackNumber", &file), Some(2));
    assert_eq!(
        entries[1].uint_of("TrackUID", &file),
        Some(uid),
        "the UID the head drew"
    );
    assert_eq!(entries[1].text_of("CodecID", &file).unwrap(), "V_MPEG2");
    assert_eq!(
        frames_of(&document.blocks(), late),
        [(40, vec![b"v".to_vec()])]
    );
    assert_eq!(cue_times(&document, late), [40]);
}

/// A track kept for a picture whose entry comes late is the first video
/// track where no earlier track is one. A cluster starts at each of its
/// keyframes, and not at another video track's. Audio gets no cue point of
/// its own, from the first packet on, ahead of the picture's entry. Each
/// video track's keyframe gets a cue point (RFC 9559 23.1, as mkvmerge
/// writes them)
#[test]
fn a_track_kept_for_a_picture_decides_the_clusters_ahead_of_its_entry() {
    let mut head = Head::new(options());
    let audio = head.add_track(audio(12)).unwrap();
    let picture = head.reserve_track(200, None, true).unwrap();
    let other = head.add_track(video(14)).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for millis in [0, 500, 1000] {
        muxer.write(audio, &key(millis, b"a")).unwrap();
    }
    muxer.write(other, &key(1000, b"o1")).unwrap();
    muxer.replace_entry(picture, video(13)).unwrap();
    muxer.write(picture, &key(1000, b"k1")).unwrap();
    muxer.write(other, &key(1040, b"o2")).unwrap();
    muxer.write(picture, &key(1040, b"k2")).unwrap();
    muxer.write(audio, &key(1040, b"a")).unwrap();
    let finished = muxer.finish().unwrap();
    let file = finished.output.into_inner();

    let document = valid_and_seekable(&file);
    let blocks = document.blocks();
    let firsts: Vec<&[u8]> = (document.segment.all("Cluster"))
        .map(|cluster| document.segment_position(cluster))
        .map(|at| {
            let first = blocks.iter().find(|block| block.cluster == at);
            first.unwrap().payload.as_slice()
        })
        .collect();
    assert_eq!(firsts, [&b"a"[..], b"k2"]);
    assert_eq!(cue_times(&document, audio), Vec::<u64>::new());
    assert_eq!(cue_times(&document, picture), [1000, 1040]);
    assert_eq!(cue_times(&document, other), [1000, 1040]);
}

/// A track kept for a picture takes no entry of another kind
#[test]
fn a_track_kept_for_a_picture_refuses_an_entry_of_sound() {
    let mut head = Head::new(options());
    let picture = head.reserve_track(200, None, true).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();

    assert!(muxer.replace_entry(picture, audio(12)).is_err());
    muxer.replace_entry(picture, video(13)).unwrap();
    muxer.write(picture, &key(0, b"k")).unwrap();
    let finished = muxer.finish().unwrap();
    valid_and_seekable(&finished.output.into_inner());
}

/// A track whose entry comes late keeps the UID the head was given for it,
/// as a copy keeps a track's UID (RFC 9559 8). A Tag can name the track by
/// it before the entry comes, and the file then has the track the Tag
/// names (RFC 9559 5.1.8.1.1.3). The entry that comes takes that UID,
/// whatever UID it states. An entry that the file writes in as many bytes
/// as the room asked for fits. A UID of 0, or one an earlier track has, is
/// drawn anew, as `add_track` draws one
#[test]
fn a_reserved_track_keeps_the_uid_it_was_given() {
    let kept = 0x0123_4567_89AB_CDEF;
    let mut head = Head::new(options());
    head.add_track(audio(12)).unwrap();
    let taken = head.reserve_track(300, Some(12), false).unwrap();
    let zero = head.reserve_track(300, Some(0), false).unwrap();
    let late = head.reserve_track(300, Some(kept), false).unwrap();
    let drawn = [taken, zero].map(|track| head.track_uid(track).unwrap());
    assert!(!drawn.contains(&12) && !drawn.contains(&0), "{drawn:?}");
    assert_ne!(drawn[0], drawn[1]);
    assert_eq!(head.track_uid(late), Some(kept));
    let after = head.add_track(audio(kept)).unwrap();
    assert_ne!(
        head.track_uid(after),
        Some(kept),
        "a UID a reserved track has"
    );

    let mut options = options();
    options.room = 0;
    let mut head = Head::new(options);
    let first = head.add_track(audio(12)).unwrap();
    let late = head.reserve_track(400, Some(kept), false).unwrap();
    let of_late = tag(
        vec![Element::uint(TAG_TRACK_UID, kept)],
        &[("COMMENT", "of the late track")],
    );
    head.add_tags(&muxkit::Tags::from_source(&of_late.bytes()).unwrap());
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(first, &key(0, b"a")).unwrap();

    // a name that makes the entry, as the file writes it, 400 bytes long
    let named = |uid, length| {
        entry_of(
            2,
            "A_AC3",
            uid,
            vec![Element::Data(NAME, vec![b'n'; length])],
        )
    };
    let length = (300..400)
        .find(|length| named(kept, *length).data().len() == 400)
        .unwrap();
    muxer.replace_entry(late, named(16, length)).unwrap();
    muxer.write(late, &key(40, b"l")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid_and_seekable(&file);
    let entries: Vec<&oracle::Node> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(entries[1].uint_of("TrackUID", &file), Some(kept));
    assert_eq!(entries[1].text_of("Name", &file).unwrap().len(), length);
    let comment = (document.first("Tags").unwrap().all("Tag")).find(|tag| {
        let simple = tag.child("SimpleTag").unwrap();
        simple.text_of("TagName", &file).as_deref() == Some("COMMENT")
    });
    let targets = comment.unwrap().child("Targets").unwrap();
    assert_eq!(targets.uint_of("TagTrackUID", &file), Some(kept));
    assert_eq!(
        frames_of(&document.blocks(), late),
        [(40, vec![b"l".to_vec()])]
    );
}

/// A packet of a track the head did not add is refused, and so is a time
/// the output's ticks cannot hold: a tick is an unsigned 64 bits at the
/// most (RFC 8794 7.2)
#[test]
fn a_packet_the_file_cannot_hold_is_refused_by_name() {
    let mut other = Head::new(options());
    for _ in 0..3 {
        other.add_track(audio(12)).unwrap();
    }
    let stranger = other.add_track(audio(12)).unwrap();

    let mut options = options();
    options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(1).unwrap());
    let mut head = Head::new(options);
    let track = head.add_track(audio(12)).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let refused = muxer.write(stranger, &key(0, b"a")).unwrap_err();
    assert!(refused.to_string().contains("track 4"), "{refused}");

    let mut late = key(0, b"a");
    late.time = Duration::MAX;
    let refused = muxer.write(track, &late).unwrap_err();
    assert!(refused.to_string().contains("time"), "{refused}");
    muxer.write(track, &key(0, b"a")).unwrap();
    valid_and_seekable(&muxer.finish().unwrap().output.into_inner());
}

/// An attachment comes back with what it was given: its name, its media
/// type, its description and its bytes, whether they were handed over or
/// streamed. A FileUID is not 0 and names one file (RFC 9559 5.1.6.1.5)
#[test]
fn attachments_come_back_as_they_were_given() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let streamed = vec![0x5A; 300_000];
    let attachment = |name: &str, uid: Option<u64>, data: AttachmentData| Attachment {
        name: name.to_owned(),
        media_type: "font/ttf".to_owned(),
        description: (name == "b.ttf").then(|| "the second".to_owned()),
        uid,
        data,
    };
    let stream = AttachmentData::Stream {
        length: streamed.len() as u64,
        data: Box::new(Cursor::new(streamed.clone())),
    };
    let uids = [
        head.add_attachment(attachment(
            "a.ttf",
            Some(5),
            AttachmentData::Bytes(b"abc".to_vec()),
        )),
        head.add_attachment(attachment("b.ttf", Some(5), stream)),
        head.add_attachment(attachment("c.ttf", None, AttachmentData::Bytes(Vec::new()))),
    ]
    .map(Result::unwrap);
    assert_eq!(uids[0], 5);
    assert!(uids[1] != 5 && uids[1] != 0 && uids[2] != 0 && uids[1] != uids[2]);

    let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
    valid_and_seekable(&file);
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let listed = reader.attachments().to_vec();
    let names: Vec<_> = listed
        .iter()
        .map(|file| file.name.as_deref().unwrap())
        .collect();
    assert_eq!(names, ["a.ttf", "b.ttf", "c.ttf"]);
    assert_eq!(
        listed
            .iter()
            .map(|file| file.uid.unwrap())
            .collect::<Vec<_>>(),
        uids
    );
    assert_eq!(listed[1].description.as_deref(), Some("the second"));
    assert_eq!(listed[0].media_type.as_deref(), Some("font/ttf"));
    for (file, data) in listed.iter().zip([&b"abc"[..], &streamed, b""]) {
        let mut copied = Vec::new();
        reader.copy_attachment(file, &mut copied).unwrap();
        assert_eq!(copied, data);
    }
}

/// A stream that ends ahead of the length it was said to have would leave
/// a FileData that runs into what follows it, so the head is refused
#[test]
fn an_attachment_shorter_than_it_says_is_refused() {
    let mut head = Head::new(options());
    head.add_track(audio(12)).unwrap();
    let short = Attachment {
        name: "a.bin".to_owned(),
        media_type: "application/octet-stream".to_owned(),
        description: None,
        uid: None,
        data: AttachmentData::Stream {
            length: 100,
            data: Box::new(Cursor::new(vec![0; 60])),
        },
    };
    head.add_attachment(short).unwrap();
    assert!(Muxer::start(Cursor::new(Vec::new()), head).is_err());
}

/// Chapters come back as they were given. RFC 9559 7: "DocTypeVersion MUST
/// be equal to or greater than the highest Matroska version number of any
/// element present in the Matroska file". Chapters with an element of
/// version 5, which RFC 9559 does not have and mkvmerge v100 knows, make
/// the file one of version 5. Any other file is of version 4, and a reader
/// of version 2 reads it. The oracle knows RFC 9559's elements alone, so it
/// judges the file of version 4
#[test]
fn chapters_come_back_and_set_the_files_version() {
    let plain = chapters().data();
    let edition_display = Element::Master(0x4520, vec![Element::Data(0x4521, b"A cut".to_vec())]);
    let skip = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 3),
            Element::uint(CHAPTER_TIME_START, 0),
            Element::uint(0x4588, 1),
        ],
    );
    let displayed = Element::Master(EDITION_ENTRY, vec![edition_display]).bytes();
    let skipped = Element::Master(EDITION_ENTRY, vec![skip]).bytes();
    for (data, version) in [(plain, 4), (displayed, 5), (skipped, 5)] {
        let mut head = Head::new(options());
        let track = head.add_track(audio(12)).unwrap();
        head.set_chapters(muxkit::Chapters::from_source(&data).unwrap());
        let (file, _) = muxed(head, &[(track, key(0, b"a"))]);
        let document = Document::read(&file);
        assert_eq!(document.first("Chapters").unwrap().bytes(&file), data);
        assert_eq!(
            document.ebml.uint_of("DocTypeVersion", &file),
            Some(version)
        );
        assert_eq!(document.ebml.uint_of("DocTypeReadVersion", &file), Some(2));
        if version == 4 {
            valid_and_seekable(&file);
        }
    }
}

/// A file that is cut short while it is written still reads up to its
/// last whole cluster: its Segment is of unknown size until the end (RFC
/// 8794 6.2 allows it for a Segment), as mkvmerge writes it
#[test]
fn a_file_cut_short_while_it_is_written_reads_to_its_last_cluster() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.mkv");
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let mut muxer = Muxer::start(fs::File::create(&path).unwrap(), head).unwrap();
    // a keyframe ends the cluster ahead of it
    for n in 0..3 {
        muxer.write(track, &key(n * 40, &[n as u8; 4])).unwrap();
    }
    assert!(muxer.bytes_written() > 0);
    drop(muxer);

    let mut reader = MatroskaFile::open(fs::File::open(&path).unwrap()).unwrap();
    let mut times = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        times.push(packet.time);
    }
    assert_eq!(times, [MILLIS(0), MILLIS(40)]);
}

/// The same head and the same packets give the same bytes, once the date,
/// the SegmentUUID and the UIDs are set
#[test]
fn set_options_give_the_same_bytes_on_every_run() {
    let write = || {
        let (head, [video, audio, text]) = three_tracks();
        let packets = [
            (video, key(0, b"v")),
            (audio, key(0, b"a")),
            (text, key(5, b"t")),
        ];
        muxed(head, &packets).0
    };
    assert_eq!(write(), write());
}

/// The muxer writes from where its output stands, so a file can follow
/// what a caller wrote ahead of it
#[test]
fn a_file_is_written_from_where_the_output_stands() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let mut output = Cursor::new(Vec::new());
    output.write_all(b"sixteen bytes...").unwrap();
    let mut muxer = Muxer::start(output, head).unwrap();
    muxer.write(track, &key(0, b"a")).unwrap();
    let mut finished = muxer.finish().unwrap();
    let end = finished.output.stream_position().unwrap();
    let bytes = finished.output.into_inner();
    assert_eq!(
        end as usize,
        bytes.len(),
        "the output stands at the file's end"
    );
    assert_eq!(&bytes[..16], b"sixteen bytes...");
    valid_and_seekable(&bytes[16..]);
}

/// A frame as the other reader gives it: its track, its time in ticks, its
/// bytes, a SimpleBlock's keyframe flag and a BlockDuration
type Read = (u64, u64, Vec<u8>, Option<bool>, Option<u64>);

/// A reader that shares no code with this crate reads the muxer's file as
/// the oracle does: the same tracks, and each frame at its time. It reads
/// a lace as its frames, and gives the keyframe flag of SimpleBlocks alone
#[test]
fn another_reader_reads_the_file_the_same() {
    let (head, [video, audio, text]) = three_tracks();
    let laced = [0..3usize, 3..5];
    let mut lace = key(64, &[]);
    lace.frames = Frames::laced(b"abcde", &laced);
    let mut line = key(40, b"a line");
    line.duration = Some(MILLIS(900));
    line.keep_duration = true;
    let packets = [
        (video, key(0, b"v0")),
        (audio, key(0, b"a0")),
        (video, Packet::new(MILLIS(40), b"v40")),
        (text, line),
        (audio, lace),
        (video, key(80, b"v80")),
    ];
    let (file, _) = muxed(head, &packets);
    valid_and_seekable(&file);

    let mut reader = matroska_demuxer::MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let types: Vec<_> = (reader.tracks().iter())
        .map(|track| {
            (
                track.track_number().get(),
                track.track_uid().get(),
                track.codec_id().to_owned(),
            )
        })
        .collect();
    let expected = [(1, 11, "V_MPEG2"), (2, 12, "A_AC3"), (3, 13, "S_TEXT/UTF8")];
    assert_eq!(
        types,
        expected.map(|(n, uid, codec)| (n, uid, codec.to_owned()))
    );
    assert_eq!(reader.info().writing_app(), "an app 1.0");

    let mut read = Vec::new();
    let mut frame = matroska_demuxer::Frame::default();
    while reader.next_frame(&mut frame).unwrap() {
        read.push((
            frame.track,
            frame.timestamp,
            frame.data.clone(),
            frame.is_keyframe,
            frame.duration,
        ));
    }
    let expected: Vec<Read> = vec![
        (1, 0, b"v0".to_vec(), Some(true), None),
        (2, 0, b"a0".to_vec(), Some(true), None),
        (1, 40, b"v40".to_vec(), Some(false), None),
        (3, 40, b"a line".to_vec(), None, Some(900)),
        (2, 64, b"abc".to_vec(), Some(true), None),
        (2, 64, b"de".to_vec(), Some(true), None),
        (1, 80, b"v80".to_vec(), Some(true), None),
    ];
    assert_eq!(read, expected);
}

/// RFC 9559 5.1.4.1: Tracks holds one TrackEntry at least. A file without
/// a track, which may hold attachments or chapters alone, has no Tracks,
/// and one whose only entry comes late has it once the entry is there
#[test]
fn a_file_without_a_track_entry_has_no_tracks_element() {
    let mut head = Head::new(options());
    head.set_chapters(muxkit::Chapters::from_source(&chapters().data()).unwrap());
    let (file, finished) = muxed(head, &[]);
    let document = valid_and_seekable(&file);
    assert!(document.first("Tracks").is_none());
    assert!(document.first("Chapters").is_some());
    assert_eq!(finished.tracks, []);

    let mut head = Head::new(options());
    let late = head.reserve_track(300, None, false).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.replace_entry(late, audio(12)).unwrap();
    muxer.write(late, &key(0, b"a")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid_and_seekable(&file);
    let tracks = document.first("Tracks").unwrap();
    assert_eq!(tracks.all("TrackEntry").count(), 1);
    assert_eq!(document.first("SeekHead").unwrap().all("Seek").count(), 4);
}

/// What `write` says of a packet is what the file holds of it. A block's
/// time counts in the Segment's ticks from its cluster's Timestamp (RFC
/// 9559 10.1), so it lies on a tick. A BlockDuration counts in ticks too
/// (5.1.3.5.3). A block without one lasts what its track's
/// DefaultDuration says, in nanoseconds (5.1.4.1.12), and a block of a
/// track that has neither states no length
#[test]
fn write_tells_when_the_file_has_a_packet_and_for_how_long() {
    let mut head = Head::new(options());
    let paced = vec![Element::uint(DEFAULT_DURATION, 32_500_000)];
    let entries = [entry_of(2, "A_AC3", 12, paced), subtitles(13)];
    let [sound, lines] = entries.map(|entry| head.add_track(entry).unwrap());

    let nanos = Duration::from_nanos;
    let mut line = key(0, b"a line");
    line.time = nanos(942_709_376);
    line.duration = Some(nanos(2_085_418_752));
    line.keep_duration = true;
    let mut frame = key(0, b"audio");
    frame.time = nanos(1_000_400_000);
    let mut unpaced = key(0, b"another");
    unpaced.time = nanos(5_000_600_000);

    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let given = [(lines, line), (sound, frame), (lines, unpaced)];
    let told = given.map(|(track, packet)| muxer.write(track, &packet).unwrap());
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid_and_seekable(&file);

    // the subtitle's end is 3028.128 ms, which the tick of 3028 ms is
    // nearest to
    let told: Vec<(Duration, Option<Duration>)> = told
        .iter()
        .map(|times| (times.time, times.duration))
        .collect();
    assert_eq!(
        told,
        [
            (MILLIS(943), Some(MILLIS(2085))),
            (MILLIS(1000), Some(nanos(32_500_000))),
            (MILLIS(5001), None),
        ]
    );
    let held: Vec<(i64, Option<u64>)> = (document.blocks().iter())
        .map(|block| (block.time, block.duration))
        .collect();
    assert_eq!(held, [(943, Some(2085)), (1000, None), (5001, None)]);
}
