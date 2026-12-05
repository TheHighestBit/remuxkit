//! Rules of the RFCs and of the plan that a muxer, or the reader under
//! it, breaks easily: each case here was broken once

use std::io::{self, Cursor, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, UNIX_EPOCH};

use super::oracle::Document;
use muxkit::testing::{Element, cluster, matroska, simple_block, tag, track_entry};
use muxkit::{
    Additions, Attachment, AttachmentData, Frames, Head, MatroskaFile, Muxer, MuxerOptions, Packet,
    Tags, TimestampScale, TrackEntry, TrackNumber,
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
const TAGS: u32 = 0x1254C367;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const SIMPLE_TAG: u32 = 0x67C8;
const TARGET_TYPE_VALUE: u32 = 0x68CA;
const TAG_TRACK_UID: u32 = 0x63C5;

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

fn key(millis: u64, frame: &[u8]) -> Packet<'_> {
    let mut packet = Packet::new(MILLIS(millis), frame);
    packet.keyframe = true;
    packet
}

fn muxed(head: Head, packets: &[(TrackNumber, Packet)]) -> Vec<u8> {
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for (track, packet) in packets {
        muxer.write(*track, packet).unwrap();
    }
    muxer.finish().unwrap().output.into_inner()
}

fn valid(file: &[u8]) -> Document<'_> {
    let document = Document::read(file);
    assert!(
        document.violations.is_empty(),
        "the file breaks the RFCs:\n{}",
        document.violations.join("\n")
    );
    document
}

/// RFC 9559 10.3: "Lacing MUST NOT be used to store a single frame in a
/// Block or SimpleBlock", and "When lacing is not used, i.e., to store a
/// single frame, the lacing bits (bits 5 and 6) of the Block or SimpleBlock
/// MUST be set to zero." A source may break this, and a reader then gives
/// a lace of one frame. The muxer writes that frame as no lace
#[test]
fn one_frame_is_never_written_as_a_lace() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let one = vec![std::ops::Range {
        start: 0,
        end: 5usize,
    }];
    let mut packet = key(0, &[]);
    packet.frames = Frames::laced(b"frame", &one);
    let file = muxed(head, &[(track, packet)]);
    let blocks = valid(&file).blocks();
    assert_eq!(blocks[0].frames, [b"frame".to_vec()]);
    assert_eq!(
        blocks[0].lacing, 0,
        "RFC 9559 10.3: lacing MUST NOT be used to store a single frame"
    );
}

/// A block lasts what its packet says, to the nanosecond, however it is
/// written: a block without a BlockDuration lasts its track's
/// DefaultDuration, which counts in nanoseconds (RFC 9559 5.1.4.1.13). A
/// block that needs a BlockGroup for another reason, as every block with a
/// BlockAdditional does, keeps that: a BlockDuration counts in ticks, and
/// would say 17 ms of a frame of 16.667.
///
/// This is a departure, and mkvmerge's: RFC 9559 5.1.3.5.3, Table 1, has
/// "BlockDuration MUST be set (minOccurs=1) if the associated TrackEntry
/// stores a DefaultDuration value". The plan names it
#[test]
fn a_group_that_lasts_its_tracks_default_duration_keeps_it_to_the_nanosecond() {
    let mut head = Head::new(options());
    let default = Element::uint(DEFAULT_DURATION, 16_666_667);
    let track = head
        .add_track(entry_of(1, "V_MPEGH/ISO/HEVC", 11, vec![default]))
        .unwrap();
    let lasts = Duration::from_nanos(16_666_667);
    let mut with_rpu = key(0, b"frame");
    with_rpu.duration = Some(lasts);
    with_rpu.additions = Additions::one(4, b"rpu");
    // a non-keyframe the reader gave from a group with a reference
    let references = [-17_000_000i64];
    let mut referencing = Packet::new(MILLIS(17), b"frame");
    referencing.duration = Some(lasts);
    referencing.references = &references;
    let file = muxed(head, &[(track, with_rpu), (track, referencing)]);
    let document = valid(&file);
    let groups = document.first("Cluster").unwrap().all("BlockGroup").count();
    assert_eq!(groups, 2, "both are groups");

    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut read = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        read.push((packet.duration, packet.keep_duration));
    }
    assert_eq!(read, [(Some(lasts), false); 2]);
}

/// RFC 9559 5.1.2.10: Duration has "range: > 0x0p+0". A file whose blocks
/// span no time, as one block without a duration does, states none
#[test]
fn infos_duration_is_never_0() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let file = muxed(head, &[(track, key(500, b"a"))]);
    let document = valid(&file);
    let info = document.first("Info").unwrap();
    if let Some(duration) = info.child("Duration") {
        let ticks = f64::from_be_bytes(duration.bytes(&file).try_into().unwrap());
        assert!(
            ticks > 0.0,
            "RFC 9559 5.1.2.10: Duration is {ticks}, and its range is > 0"
        );
    }
}

/// A Tag whose SimpleTag does not read as children: its TagName says it has
/// 5 bytes, and 2 follow
fn damaged_tag(uid: u64) -> Vec<u8> {
    let targets = Element::Master(
        TARGETS,
        vec![
            Element::uint(TARGET_TYPE_VALUE, 50),
            Element::uint(TAG_TRACK_UID, uid),
        ],
    );
    let broken = Element::Data(SIMPLE_TAG, vec![0x45, 0xA3, 0x85, b'B', b'P']);
    Element::Master(TAG, vec![targets, broken]).bytes()
}

/// A Tag that is damaged below its first level is one a reader gives: it
/// checks one level. When the statistics are written the file's clusters
/// are on disk, so such a Tag does not fail the file. It is written as it
/// is, which is the muxer's choice
#[test]
fn a_tag_damaged_inside_does_not_fail_the_file_at_its_end() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let Ok(tags) = Tags::from_source(&damaged_tag(12)) else {
        return; // refusing it here is a fix
    };
    head.add_tags(&tags);
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(track, &key(0, b"a")).unwrap();
    let finished = muxer.finish();
    assert!(
        finished.is_ok(),
        "finish failed at the end of the file: {:?}",
        finished.err()
    );
}

/// The same through the reader: a source with such a Tag is read to its
/// end and written to a file that is whole
#[test]
fn a_source_with_a_damaged_tag_remuxes() {
    let info = Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            Element::Data(MUXING_APP, b"a library".to_vec()),
            Element::Data(WRITING_APP, b"an app".to_vec()),
        ],
    );
    let entry = track_entry(
        1,
        12,
        vec![
            Element::uint(TRACK_TYPE, 2),
            Element::Data(CODEC_ID, b"A_AC3".to_vec()),
        ],
    );
    let tags = Element::Data(TAGS, damaged_tag(12));
    let source = matroska(vec![
        info,
        Element::Master(TRACKS, vec![entry]),
        tags,
        cluster(0, vec![simple_block(1, 0, b"a0")]),
    ]);

    let mut reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
    let mut head = Head::new(options());
    let track = head.add_track(reader.tracks()[0].clone()).unwrap();
    if let Some(tags) = reader.tags() {
        head.add_tags(tags);
    }
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        muxer.write(track, &packet).unwrap();
    }
    let finished = muxer.finish();
    assert!(
        finished.is_ok(),
        "the remux failed in finish: {:?}",
        finished.err()
    );
}

/// An audio entry whose TrackEntry element takes exactly `length` bytes.
/// `None` for a length no entry has: one byte under where a size grows
fn entry_of_length(uid: u64, length: usize) -> Option<TrackEntry> {
    for pad in 0..length {
        let name = Element::Data(NAME, vec![b'n'; pad]);
        let fields = vec![
            Element::uint(TRACK_TYPE, 2),
            Element::Data(CODEC_ID, b"A_AC3".to_vec()),
            name,
        ];
        let element = track_entry(1, uid, fields);
        if element.bytes().len() == length {
            return TrackEntry::from_source(&element.data()).ok();
        }
    }
    None
}

/// `finish` sets a MaxBlockAdditionID in each entry. An entry that
/// `replace_entry` takes leaves the bytes for that, so a file whose entry
/// was accepted does not fail at its end
#[test]
fn an_entry_that_was_accepted_does_not_fail_the_file_at_its_end() {
    let mut options = options();
    options.room = 0;
    let mut head = Head::new(options);
    let late = head.reserve_track(100, None, false).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();

    // the largest entry `replace_entry` takes
    let mut accepted = None;
    for length in (60..200).rev() {
        let Some(entry) = entry_of_length(1000 + length as u64, length) else {
            continue;
        };
        if muxer.replace_entry(late, entry).is_ok() {
            accepted = Some(length);
            break;
        }
    }
    let accepted = accepted.expect("an entry of 60 bytes fits a room of 100");
    assert!(accepted >= 100, "the room asked for is given: {accepted}");

    let mut packet = key(0, b"frame");
    packet.additions = Additions::one(4, b"hdr10+");
    muxer.write(late, &packet).unwrap();
    let finished = muxer.finish();
    assert!(
        finished.is_ok(),
        "replace_entry took an entry of {accepted} bytes, and finish then failed: {:?}",
        finished.err()
    );
}

/// BlockAddID is "1-18446744073709551615" (RFC 9559 5.1.3.5.2.3), so a
/// MaxBlockAdditionID takes up to eleven bytes, and an entry that then
/// passes 126 bytes one more for its size. With `room: 0` and many such
/// tracks the bytes are there
#[test]
fn finish_has_the_room_its_own_additions_need() {
    let mut options = options();
    options.room = 0;
    let mut head = Head::new(options);
    // each TrackEntry's data is 120 bytes: 11 more pass 126
    let tracks: Vec<TrackNumber> = (0..12)
        .map(|n| {
            let entry = entry_of_length(100 + n, 122).unwrap();
            head.add_track(entry).unwrap()
        })
        .collect();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for track in &tracks {
        let mut packet = key(0, b"frame");
        packet.additions = Additions::one(1 << 56, b"addition");
        muxer.write(*track, &packet).unwrap();
    }
    let finished = muxer.finish();
    assert!(finished.is_ok(), "finish failed: {:?}", finished.err());
    valid(&finished.unwrap().output.into_inner());
}

/// RFC 9559 5.1.8.1.1.3: a TagTrackUID other than 0 "MUST match the
/// TrackUID value of a track found in this Segment." A track the head kept
/// room for and whose entry never came is no track of the file: it gets no
/// statistics Tag, and `Finished` does not list it
#[test]
fn a_track_without_an_entry_gets_no_statistics_tag() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let _never = head.reserve_track(300, None, false).unwrap();
    let file = muxed(head, &[(track, key(0, b"a"))]);
    valid(&file);
}

/// A writer that takes half of one write and then fails once, as a full
/// disk does, and works again after it
struct Flaky {
    inner: Cursor<Vec<u8>>,
    /// The write, counted from 0, that is cut in half
    cut: usize,
    writes: usize,
    failed: bool,
}

impl Write for Flaky {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.writes;
        self.writes += 1;
        if n == self.cut && bytes.len() > 1 {
            return self.inner.write(&bytes[..bytes.len() / 2]);
        }
        if n == self.cut + 1 && !self.failed {
            self.failed = true;
            return Err(io::Error::other("no space left on device"));
        }
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for Flaky {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

/// Once a write to the output failed, a part of a cluster may lie in the
/// file, at a place the muxer cannot know. Every later call fails, and
/// `finish` gives no file that says it is whole
#[test]
fn a_muxer_whose_write_failed_gives_no_broken_file() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    // write 0 is the head. Each later keyframe writes the cluster before it
    let output = Flaky {
        inner: Cursor::new(Vec::new()),
        cut: 2,
        writes: 0,
        failed: false,
    };
    let mut muxer = Muxer::start(output, head).unwrap();
    let written: Vec<bool> = (0..8u64)
        .map(|n| muxer.write(track, &key(n * 40, &[n as u8; 64])).is_ok())
        .collect();
    let accepted = written.iter().take_while(|written| **written).count();
    assert!(accepted < 8, "no write of the output failed");
    assert!(
        written[accepted..].iter().all(|written| !written),
        "{written:?}"
    );

    // refusing to finish is a fix. A file that is given must be valid
    let Ok(finished) = muxer.finish() else {
        return;
    };
    let file = finished.output.inner.into_inner();
    let document = Document::read(&file);
    assert!(
        document.violations.is_empty(),
        "finish said Ok after a failed write, and the file breaks the RFCs:\n{}",
        document.violations.join("\n")
    );
    assert_eq!(document.blocks().len(), accepted);
}

/// A Cluster's Timestamp is an unsigned integer of up to eight octets (RFC
/// 8794 7.2). That the muxer holds a time to 2^63 ticks is its choice:
/// readers count times in signed 64 bits, the oracle among them
#[test]
fn a_time_of_2_to_the_63_ticks_or_more_is_refused() {
    let mut options = options();
    options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(1).unwrap());
    let mut head = Head::new(options);
    let track = head.add_track(audio(12)).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let mut first = key(0, b"a");
    first.time = Duration::from_nanos((1 << 63) - 5);
    let mut second = key(0, b"b");
    second.time = Duration::from_nanos(1 << 63);
    muxer.write(track, &first).unwrap();
    assert!(muxer.write(track, &second).is_err());

    let file = muxer.finish().unwrap().output.into_inner();
    let times: Vec<i64> = valid(&file).blocks().iter().map(|b| b.time).collect();
    assert_eq!(times, [i64::MAX - 4]);
}

/// DateUTC counts from 2001 as a signed integer (RFC 8794 7.6), so a
/// source's date may lie before 1970, and a remux that keeps it hands it
/// to the muxer. The file and its statistics are dated all the same
#[test]
fn a_date_before_1970_is_written() {
    let mut options = options();
    options.date = Some(UNIX_EPOCH - Duration::from_secs(86_400));
    let mut head = Head::new(options);
    let track = head.add_track(audio(12)).unwrap();
    let written = catch_unwind(AssertUnwindSafe(|| {
        let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
        muxer.write(track, &key(0, b"a")).unwrap();
        muxer.finish().map(|finished| finished.output.into_inner())
    }));
    let written = written.expect("the muxer panicked on a date before 1970");
    if let Ok(file) = written {
        valid(&file);
    }
}

/// A size a caller states that no file can hold is refused: an attachment
/// of more bytes than an element's size counts (RFC 8794 6.1), and room
/// past what a file keeps
#[test]
fn a_size_too_large_is_an_error_and_no_panic() {
    let attached = catch_unwind(|| {
        let mut head = Head::new(options());
        head.add_track(audio(12)).unwrap();
        let attachment = Attachment {
            name: "a.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            description: None,
            uid: None,
            data: AttachmentData::Stream {
                length: u64::MAX,
                data: Box::new(Cursor::new(vec![0; 16])),
            },
        };
        head.add_attachment(attachment).is_err()
    });
    let reserved = catch_unwind(|| {
        let mut head = Head::new(options());
        head.reserve_track(u64::MAX, None, false).unwrap();
        head.reserve_track(u64::MAX, None, false).unwrap();
        Muxer::start(Cursor::new(Vec::new()), head).is_err()
    });
    let roomy = catch_unwind(|| {
        let mut options = options();
        options.room = u64::MAX;
        let mut head = Head::new(options);
        head.add_track(audio(12)).unwrap();
        Muxer::start(Cursor::new(Vec::new()), head).is_err()
    });
    let outcomes = [attached.ok(), reserved.ok(), roomy.ok()];
    assert_eq!(
        outcomes,
        [Some(true); 3],
        "an attachment of u64::MAX bytes, two reserved tracks of u64::MAX, a room of u64::MAX: \
         None is a panic, Some(false) a file"
    );
}

/// RFC 9559 5.1.6.1.3: FileMediaType is a string, which holds printable
/// ASCII (RFC 8794 7.4). An attachment whose media type is none is refused
/// where it is added
#[test]
fn a_media_type_that_is_no_ascii_string_is_refused() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let attachment = Attachment {
        name: "a.txt".to_owned(),
        media_type: "text/pl\u{e4}in".to_owned(),
        description: None,
        uid: None,
        data: AttachmentData::Bytes(b"data".to_vec()),
    };
    assert!(head.add_attachment(attachment).is_err());
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(track, &key(0, b"a")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    assert!(valid(&file).first("Attachments").is_none());
}

/// RFC 9559 5.1.2.1: "The value of the UID MUST contain at least one bit
/// set to 1." One of all zeros is drawn anew
#[test]
fn a_segment_uuid_of_all_zeros_is_not_written() {
    let mut options = options();
    options.segment_uuid = Some([0; 16]);
    let mut head = Head::new(options);
    let track = head.add_track(audio(12)).unwrap();
    let Ok(mut muxer) = Muxer::start(Cursor::new(Vec::new()), head) else {
        return; // refusing it is a fix
    };
    muxer.write(track, &key(0, b"a")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid(&file);
    let uuid = document.first("Info").unwrap().child("SegmentUUID");
    assert!(
        uuid.is_none_or(|uuid| uuid.bytes(&file).iter().any(|byte| *byte != 0)),
        "RFC 9559 5.1.2.1: a SegmentUUID MUST have one bit set at least"
    );
}

/// `TimestampScale::ByTracks` is a millisecond with a video track. A track
/// whose entry comes late may be one, and the scale is picked ahead of it,
/// so such a file counts in milliseconds. That is the muxer's choice
#[test]
fn the_scale_by_the_tracks_counts_a_track_whose_entry_comes_late() {
    const AUDIO: u32 = 0xE1;
    const SAMPLING_FREQUENCY: u32 = 0xB5;
    let mut options = options();
    options.timestamp_scale = TimestampScale::ByTracks;
    let mut head = Head::new(options);
    let rate = Element::Data(SAMPLING_FREQUENCY, 48_000f64.to_be_bytes().to_vec());
    let sound = entry_of(2, "A_AC3", 12, vec![Element::Master(AUDIO, vec![rate])]);
    let late = head.reserve_track(8192, None, false).unwrap();
    let sound = head.add_track(sound).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(sound, &key(0, b"a")).unwrap();
    muxer.replace_entry(late, video(11)).unwrap();
    muxer.write(late, &key(0, b"v")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid(&file);
    let info = document.first("Info").unwrap();
    assert_eq!(
        info.uint_of("TimestampScale", &file),
        Some(1_000_000),
        "a file with a video track"
    );
}

/// MakeMKV gives a track a SOURCE_ID, and lists it in `_STATISTICS_TAGS`
/// beside the statistics. It is none, and stays, as mkvmerge keeps it.
/// The names the list holds beside it go
#[test]
fn a_source_id_its_statistics_tags_list_is_kept() {
    let mut head = Head::new(options());
    let track = head.add_track(video(11)).unwrap();
    let targets = vec![Element::uint(TAG_TRACK_UID, 11)];
    let makemkv = tag(
        targets,
        &[
            ("BPS", "39657999"),
            ("DURATION", "00:43:59.637000000"),
            ("NUMBER_OF_FRAMES", "63288"),
            ("NUMBER_OF_BYTES", "13085340344"),
            ("SOURCE_ID", "001011"),
            (
                "_STATISTICS_WRITING_APP",
                "MakeMKV v1.16.4 win(x64-release)",
            ),
            ("_STATISTICS_WRITING_DATE_UTC", "2021-10-02 19:32:44"),
            (
                "_STATISTICS_TAGS",
                "BPS DURATION NUMBER_OF_FRAMES NUMBER_OF_BYTES SOURCE_ID",
            ),
        ],
    );
    head.add_tags(&Tags::from_source(&makemkv.bytes()).unwrap());
    let file = muxed(head, &[(track, key(0, b"v"))]);
    let document = valid(&file);
    let mut values = Vec::new();
    for simple in document.first("Tags").unwrap().walk() {
        if simple.name() == "SimpleTag"
            && simple.text_of("TagName", &file).as_deref() == Some("SOURCE_ID")
        {
            values.push(simple.text_of("TagString", &file).unwrap());
        }
    }
    assert_eq!(values, ["001011"], "the track's SOURCE_ID");
}

/// RFC 9559 11.2 and 11.3: a block lies at "( Cluster\\Timestamp + ( block
/// timestamp * TrackTimestampScale ) ) * TimestampScale", and "The Matroska
/// Reader SHOULD use the nearest rounding value in nanoseconds". A block 3
/// track ticks of 0.5 into its cluster lies 1.5 ms into it, between two
/// ticks of the Segment
#[test]
fn a_tracks_scale_gives_times_between_two_ticks() {
    const BLOCK_DURATION: u32 = 0x9B;
    const BLOCK_GROUP: u32 = 0xA0;
    const BLOCK: u32 = 0xA1;
    let info = Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            Element::Data(MUXING_APP, b"a library".to_vec()),
            Element::Data(WRITING_APP, b"an app".to_vec()),
        ],
    );
    let entry = track_entry(
        1,
        12,
        vec![
            Element::uint(TRACK_TYPE, 2),
            Element::Data(CODEC_ID, b"A_AC3".to_vec()),
            Element::Data(0x23314F, 0.5f64.to_be_bytes().to_vec()),
        ],
    );
    let lasting = Element::Master(
        BLOCK_GROUP,
        vec![
            Element::Data(BLOCK, muxkit::testing::block(1, 5, 0, b"b")),
            Element::uint(BLOCK_DURATION, 7),
        ],
    );
    let source = matroska(vec![
        info,
        Element::Master(TRACKS, vec![entry]),
        cluster(100, vec![simple_block(1, 3, b"a"), lasting]),
    ]);
    let mut reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
    let mut read = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        read.push((packet.time, packet.duration));
    }
    let micros = Duration::from_micros;
    assert_eq!(
        read,
        [
            (micros(101_500), None),
            (micros(102_500), Some(micros(3_500)))
        ],
        "(100 + 3 * 0.5) ms, and (100 + 5 * 0.5) ms lasting 7 * 0.5 ms"
    );
}

/// With a TrackTimestampScale above 1 a block lies up to 32,768 times the
/// scale before its cluster, so the look for a block before 0 reaches the
/// clusters that far in
#[test]
fn a_block_before_0_by_its_tracks_scale_moves_the_file() {
    let info = Element::Master(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            Element::Data(MUXING_APP, b"a library".to_vec()),
            Element::Data(WRITING_APP, b"an app".to_vec()),
        ],
    );
    let entry = track_entry(
        1,
        12,
        vec![
            Element::uint(TRACK_TYPE, 2),
            Element::Data(CODEC_ID, b"A_AC3".to_vec()),
            Element::Data(0x23314F, 10.0f64.to_be_bytes().to_vec()),
        ],
    );
    // 40,000 - 5,000 * 10 = -10,000 ticks, and 40,000 - 4,000 * 10 = 0
    let source = matroska(vec![
        info,
        Element::Master(TRACKS, vec![entry]),
        cluster(
            40_000,
            vec![simple_block(1, -5000, b"a"), simple_block(1, -4000, b"b")],
        ),
    ]);
    let mut reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
    let moved = reader.moved_by().unwrap();
    let mut times = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        times.push(packet.time);
    }
    let warnings = reader.take_warnings();
    // the two blocks lie 10 s apart, wherever the reader puts them
    assert_eq!(
        times[1] - times[0],
        Duration::from_secs(10),
        "moved by {moved:?}, warnings {warnings:?}"
    );
}

/// RFC 9559 5.1.4.1.15: TrackTimestampScale has "range: > 0x0p+0". The
/// reader takes one of 0, below 0 or NaN for 1, and gives an entry without
/// it, so that no reader of the output scales the times it did not
#[test]
fn a_tracks_scale_the_reader_does_not_apply_is_not_passed_on() {
    for scale in [0.0f64, -2.0, f64::NAN] {
        let fields = vec![
            Element::uint(TRACK_TYPE, 2),
            Element::Data(CODEC_ID, b"A_AC3".to_vec()),
            Element::Data(0x23314F, scale.to_be_bytes().to_vec()),
        ];
        let info = Element::Master(
            INFO,
            vec![
                Element::uint(TIMESTAMP_SCALE, 1_000_000),
                Element::Data(MUXING_APP, b"a library".to_vec()),
                Element::Data(WRITING_APP, b"an app".to_vec()),
            ],
        );
        let source = matroska(vec![
            info,
            Element::Master(TRACKS, vec![track_entry(1, 12, fields)]),
            cluster(0, vec![simple_block(1, 7, b"a")]),
        ]);
        let reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
        assert_eq!(
            reader.tracks()[0].child(0x23314F),
            None,
            "a TrackTimestampScale of {scale} stays in the entry the reader gives"
        );
    }
}

/// RFC 9559 22.1: "If a CuePoint element references a Cluster element
/// that includes a CodecState element, then that CuePoint element MUST use
/// a CueCodecState element." CueCodecState is "The Segment Position of the
/// Codec State corresponding to this Cues element. 0 means that the data is
/// taken from the initial TrackEntry" (5.1.5.1.2.6). So a later cue point
/// of the track names the state too
#[test]
fn a_cue_point_after_a_codec_state_in_its_cluster_names_the_state() {
    let mut head = Head::new(options());
    let track = head.add_track(audio(12)).unwrap();
    let mut changed = key(100, b"a");
    changed.codec_state = Some(b"new state");
    let packets = [
        (track, key(0, b"a")),
        (track, changed),
        (track, key(700, b"a")),
    ];
    let file = muxed(head, &packets);
    let document = valid(&file);
    assert_eq!(document.segment.all("Cluster").count(), 1);
    let states = document.segment.walk();
    let state = states
        .iter()
        .find(|node| node.name() == "CodecState")
        .unwrap();
    let state_at = document.segment_position(state) as u64;
    let cues = document.first("Cues").unwrap();
    let named: Vec<(u64, Option<u64>)> = (cues.all("CuePoint"))
        .map(|point| {
            let positions = point.child("CueTrackPositions").unwrap();
            (
                point.uint_of("CueTime", &file).unwrap(),
                positions.uint_of("CueCodecState", &file),
            )
        })
        .collect();
    assert_eq!(
        named.len(),
        3,
        "a cue point at 0, at the state, and 0.6 s after it"
    );
    assert_eq!(
        named[1..],
        [(100, Some(state_at)), (700, Some(state_at))],
        "RFC 9559 22.1: each CuePoint that references the Cluster MUST use a CueCodecState"
    );
}

/// An entry that `replace_entry` refuses leaves the muxer as it was: the
/// track has no entry, and takes no packet
#[test]
fn a_refused_entry_is_not_taken() {
    let mut head = Head::new(options());
    let first = head.add_track(audio(12)).unwrap();
    let late = head.reserve_track(200, None, false).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(first, &key(0, b"a")).unwrap();
    let name = Element::Data(NAME, vec![b'n'; 3000]);
    let large = entry_of(1, "V_MPEG2", 16, vec![name]);
    assert!(
        muxer.replace_entry(late, large).is_err(),
        "more than its room"
    );

    let taken = muxer.write(late, &key(0, b"v")).is_ok();
    let finished = muxer.finish();
    assert!(
        !taken && finished.is_ok(),
        "after the refusal a packet of the track was {}, and finish gave {:?}",
        if taken { "taken" } else { "refused" },
        finished.err()
    );
}
