//! A track read by its file's cue points. RFC 9559 5.1.5 has a CuePoint
//! name a block by its cluster's position in the Segment's data
//! (5.1.5.1.2.2) and by the block's place in that cluster's data
//! (5.1.5.1.2.3). Nothing makes the Cues list every block of a track, so a
//! reader goes by them only where a count the caller trusts says they do.
//! What it then gives is held to what the walk of the clusters gives

use std::cell::{Cell, RefCell};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::rc::Rc;
use std::time::Duration;

use muxkit::{
    Additions, Frames, Head, MatroskaFile, Muxer, MuxerOptions, Packet, PacketBuf, TrackEntry,
};

use super::*;

/// A Cluster's Timestamp, and its PrevSize
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const PREV_SIZE: u32 = 0xAB;

/// Counts the bytes read of what it wraps
struct Counted<R> {
    inner: R,
    read: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(bytes)?;
        self.read.set(self.read.get() + read as u64);

        Ok(read)
    }
}

impl<R: Seek> Seek for Counted<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

/// Notes the bytes that each read of what it wraps gives
struct ReadSizes<R> {
    inner: R,
    reads: Rc<RefCell<Vec<usize>>>,
}

impl<R: Read> Read for ReadSizes<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(bytes)?;
        self.reads.borrow_mut().push(read);

        Ok(read)
    }
}

impl<R: Seek> Seek for ReadSizes<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

fn entry_of_kind(kind: u64, codec: &str, uid: u64) -> TrackEntry {
    TrackEntry::from_source(&entry(1, uid, kind, codec, Vec::new()).data()).unwrap()
}

/// A film of a minute as the muxer writes it: a video frame of 20 KB every
/// 40 ms with a keyframe a second, an audio frame every 32 ms, and a line
/// of subtitles every 2.5 s that lasts 2 s. The subtitle track is number
/// 3. Track 4 holds signs, one every 7 s. Returns the file and how many
/// lines it has
fn film() -> (Vec<u8>, u64) {
    let (file, lines, _) = film_with_signs();

    (file, lines)
}

/// `film`, and how many signs it has
fn film_with_signs() -> (Vec<u8>, u64, u64) {
    let mut head = Head::new(MuxerOptions::new("an app 1.0"));
    let video = head
        .add_track(entry_of_kind(1, "V_MPEG4/ISO/AVC", 101))
        .unwrap();
    let audio = head.add_track(entry_of_kind(2, "A_AC3", 102)).unwrap();
    let lines = head
        .add_track(entry_of_kind(17, "S_TEXT/UTF8", 103))
        .unwrap();
    let signs = head
        .add_track(entry_of_kind(17, "S_TEXT/UTF8", 104))
        .unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();

    let picture = vec![7u8; 20_000];
    let (mut count, mut sign_count) = (0, 0);
    for millis in (0..60_000u64).step_by(8) {
        let at = Duration::from_millis(millis);
        if millis % 40 == 0 {
            let mut frame = Packet::new(at, &picture);
            frame.keyframe = millis % 1000 == 0;
            muxer.write(video, &frame).unwrap();
        }
        if millis % 32 == 0 {
            let mut frame = Packet::new(at, b"some audio");
            frame.keyframe = true;
            muxer.write(audio, &frame).unwrap();
        }
        if millis % 2500 == 200 {
            let text = format!("line {count}");
            let mut line = Packet::new(at, text.as_bytes());
            line.keyframe = true;
            line.duration = Some(Duration::from_secs(2));
            line.keep_duration = true;
            muxer.write(lines, &line).unwrap();
            count += 1;
        }
        if millis % 7000 == 200 {
            let mut sign = Packet::new(at, b"a sign");
            sign.keyframe = true;
            sign.duration = Some(Duration::from_secs(1));
            sign.keep_duration = true;
            muxer.write(signs, &sign).unwrap();
            sign_count += 1;
        }
    }
    let file = muxer.finish().unwrap().output.into_inner();

    (file, count, sign_count)
}

/// Every packet `reader` gives, each held on its own, with its TrackNumber
fn packets<R: Read + Seek>(reader: &mut MatroskaFile<R>) -> Vec<(u64, PacketBuf)> {
    let mut packets = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        packets.push((number, packet.to_buf()));
    }

    packets
}

/// A reader that goes by the cue points gives the packets of its track
/// that the walk of the clusters gives, each in every field, and in the
/// file's order
#[test]
fn a_track_read_by_its_cue_points_gives_what_the_walk_gives() {
    let (file, lines) = film();
    valid(&file);

    let mut walk = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    walk.read_tracks(&[3]);
    let walked = packets(&mut walk);
    assert_eq!(walked.len() as u64, lines);

    let mut by_cues = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert!(by_cues.read_by_cues(&[(3, lines)]).unwrap());
    assert_eq!(packets(&mut by_cues), walked);
    assert!(by_cues.next_packet().unwrap().is_none());
}

/// Several tracks read by their cue points come as the walk gives them:
/// each track's packets, in the order the file has the blocks of both
#[test]
fn two_tracks_read_by_their_cue_points_come_in_the_files_order() {
    let (file, lines, signs) = film_with_signs();
    let mut walk = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    walk.read_tracks(&[3, 4]);
    let walked = packets(&mut walk);
    assert_eq!(walked.len() as u64, lines + signs);

    let mut by_cues = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert!(by_cues.read_by_cues(&[(4, signs), (3, lines)]).unwrap());
    assert_eq!(packets(&mut by_cues), walked);
}

/// The read by cue points goes straight to each block: it reads the Cues,
/// and for each line its cluster's start and the line, and nothing of the
/// video and the audio between them. The walk reads a part of every
/// megabyte to step from block to block
#[test]
fn a_read_by_cue_points_reads_nothing_between_its_blocks() {
    let (file, lines) = film();
    let read_of = |by_cues: bool| {
        let read = Rc::new(Cell::new(0));
        let counted = Counted {
            inner: Cursor::new(&file[..]),
            read: Rc::clone(&read),
        };
        let mut reader = MatroskaFile::open(counted).unwrap();
        match by_cues {
            true => assert!(reader.read_by_cues(&[(3, lines)]).unwrap()),
            false => reader.read_tracks(&[3]),
        }
        // the look for a block before 0 reads the start of a file whatever
        // comes after it, and is no part of either read
        reader.look_as_blocks_are_read();
        let opened = read.get();
        assert_eq!(packets(&mut reader).len() as u64, lines);

        read.get() - opened
    };

    let (by_cues, by_walk) = (read_of(true), read_of(false));
    assert!(
        by_cues * 8 < by_walk,
        "{by_cues} bytes read by the cue points, {by_walk} by the walk"
    );
    // a cluster's start and a line are a few dozen bytes, and the read of
    // each asks for 4 KiB, not for all the reader's buffer holds
    assert!(
        by_cues <= lines * 2 * (4 << 10),
        "{by_cues} bytes read for {lines} lines"
    );
}

/// A film of 24 MB: 120 video frames of 200 KB, and an audio frame of
/// `sound` bytes behind every third one. The video track is number 1, and
/// the audio track number 2
fn film_of_large_frames(sound: usize) -> Vec<u8> {
    let mut head = Head::new(MuxerOptions::new("an app 1.0"));
    let video = head
        .add_track(entry_of_kind(1, "V_MPEG4/ISO/AVC", 101))
        .unwrap();
    let audio = head.add_track(entry_of_kind(2, "A_AC3", 102)).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let (picture, sound) = (vec![7u8; 200_000], vec![8u8; sound]);
    for frame in 0..120u64 {
        let at = Duration::from_millis(frame * 40);
        let mut packet = Packet::new(at, &picture);
        packet.keyframe = frame % 25 == 0;
        muxer.write(video, &packet).unwrap();
        // three video frames lie between two audio frames
        if frame % 3 == 0 {
            let mut packet = Packet::new(at, &sound);
            packet.keyframe = true;
            muxer.write(audio, &packet).unwrap();
        }
    }

    muxer.finish().unwrap().output.into_inner()
}

/// A walk for one track passes over the blocks of the others by a seek.
/// Where it lands behind a large block, the next thing is often the head
/// of another one, so it asks for little there, and for more only where it
/// goes on reading. A film's video frames are large blocks, and a walk for
/// its audio lands behind each. A larger buffer changes nothing of it
#[test]
fn a_walk_reads_little_where_it_lands_behind_a_large_block() {
    let file = film_of_large_frames(10);
    for buffer in [64 << 10, 4 << 20] {
        let read = Rc::new(Cell::new(0));
        let counted = Counted {
            inner: Cursor::new(&file[..]),
            read: Rc::clone(&read),
        };
        let mut reader = MatroskaFile::open_with_read_buffer(counted, buffer).unwrap();
        reader.read_tracks(&[2]);
        reader.look_as_blocks_are_read();
        let opened = read.get();
        assert_eq!(packets(&mut reader).len(), 40);

        // 160 blocks, at 4 KiB each and 64 KiB more here and there. 64 KiB
        // at each would be 10 MiB
        let walked = read.get() - opened;
        assert!(walked < 160 * (8 << 10), "{walked} bytes read of 24 MB");
    }
}

/// The reads of a reader that jumps over no large block grow to the whole
/// buffer, since a drive gives large reads faster. It is a reader that
/// keeps most of a file, or one of a file whose blocks are all small. The
/// packets are those of the small buffer
#[test]
fn a_reader_that_makes_no_far_jump_comes_to_reads_of_a_whole_buffer() {
    const BUFFER: usize = 4 << 20;
    let read_through = |file: &[u8], buffer: usize, tracks: &[u64]| {
        let reads = Rc::new(RefCell::new(Vec::new()));
        let input = ReadSizes {
            inner: Cursor::new(file),
            reads: Rc::clone(&reads),
        };
        let mut reader = MatroskaFile::open_with_read_buffer(input, buffer).unwrap();
        reader.read_tracks(tracks);
        reader.look_as_blocks_are_read();
        let packets = packets(&mut reader);

        (packets, reads.take())
    };

    // the video frames of `film` take 20 KB, and its audio alone passes
    // over each
    let (large_frames, (small_frames, _)) = (film_of_large_frames(6_000), film());
    let kept: [(&[u8], &[u64]); 3] = [
        (&large_frames, &[1, 2]),
        (&large_frames, &[1]),
        (&small_frames, &[2]),
    ];
    for (file, tracks) in kept {
        let (small, _) = read_through(file, 64 << 10, tracks);
        let (large, reads) = read_through(file, BUFFER, tracks);
        assert!(
            small == large,
            "the buffer changed the packets of {tracks:?}"
        );

        // the files take 24 and 30 MB, up to 8 buffers. Three reads of each
        // smaller size come before those, and a few that open the file
        assert_eq!(reads.iter().max(), Some(&BUFFER), "{reads:?}");
        assert!(reads.len() < 40, "{} reads: {reads:?}", reads.len());
    }
}

/// A reader whose reads have grown to its whole buffer passes over a large
/// block, and its next reads are small again. Else each block it lands
/// behind would cost a read of the whole buffer
#[test]
fn a_reader_that_passes_over_large_blocks_comes_back_to_small_reads() {
    let file = film_of_large_frames(6_000);
    let reads = Rc::new(RefCell::new(Vec::new()));
    let input = ReadSizes {
        inner: Cursor::new(&file[..]),
        reads: Rc::clone(&reads),
    };
    let mut reader = MatroskaFile::open_with_read_buffer(input, 4 << 20).unwrap();
    reader.look_as_blocks_are_read();
    for _ in 0..100 {
        assert!(reader.next_packet().unwrap().is_some());
    }
    assert_eq!(reads.take().into_iter().max(), Some(4 << 20));

    reader.read_tracks(&[2]);
    packets(&mut reader);
    let reads = reads.take();
    assert!(!reads.is_empty(), "the buffer held the rest of the file");
    // 4 KiB behind each block, and one read of 64 KiB for an audio frame
    assert_eq!(reads.iter().max(), Some(&(64 << 10)), "{reads:?}");
}

/// The count the caller trusts decides. Cue points that list another
/// number of the track's blocks are not gone by, and the reader then
/// walks the clusters as it would have: a track whose cue points are only
/// some of its blocks, as a video track's are its keyframes, loses none
#[test]
fn cue_points_that_list_another_count_of_blocks_are_not_gone_by() {
    let (file, lines) = film();
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert!(!reader.read_by_cues(&[(3, lines + 1)]).unwrap());
    assert!(!reader.read_by_cues(&[(3, lines - 1)]).unwrap());
    // the video track has 1500 frames, and a cue point for each second
    assert!(!reader.read_by_cues(&[(1, 1500)]).unwrap());
    // a track whose cue points do not list it keeps the others on the walk
    assert!(!reader.read_by_cues(&[(3, lines), (1, 1500)]).unwrap());

    // the reader is as it was: it gives every track
    let all = packets(&mut reader);
    let of = |track: u64| all.iter().filter(|(number, _)| *number == track).count();
    assert_eq!((of(1), of(2), of(3) as u64), (1500, 1875, lines));
}

/// A file built by hand: Info, the Tracks of a video track 1 and a
/// subtitle track 3, two clusters, then the Cues `cues` makes. `cues` is
/// given where each cluster starts in the Segment's data. The first
/// cluster is at 0 and holds a video frame, then a line at 100 ms. The
/// second is at 5000 and holds a line, then a video frame. With `checked`
/// each cluster starts with a CRC-32
fn two_clusters(checked: bool, cues: impl Fn([u64; 2]) -> Vec<Element>) -> Vec<u8> {
    let of = |timestamp: u64, blocks: Vec<Element>| {
        let Element::Master(id, children) = cluster(timestamp, blocks) else {
            unreachable!("a cluster is a master");
        };
        match checked {
            true => Element::Checked(id, children),
            false => Element::Master(id, children),
        }
    };
    let clusters = [
        of(
            0,
            vec![
                frame(1, 0, true, b"a video frame"),
                frame(3, 100, true, b"a line"),
            ],
        ),
        of(
            5000,
            vec![
                frame(3, 20, true, b"another line"),
                frame(1, 40, true, b"more video"),
            ],
        ),
    ];

    file_of_clusters(clusters, cues)
}

/// A file built by hand: Info, the Tracks of a video track 1 and a
/// subtitle track 3, the two `clusters`, then the Cues `cues` makes. `cues`
/// is given where each cluster starts in the Segment's data
fn file_of_clusters(clusters: [Element; 2], cues: impl Fn([u64; 2]) -> Vec<Element>) -> Vec<u8> {
    let tracks = Element::Master(
        TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
            entry(3, 103, 17, "S_TEXT/UTF8", Vec::new()),
        ],
    );
    let layout = |seeks: &[(u32, u64)], cluster_at: [u64; 2]| {
        let mut elements = vec![seek_head(seeks), info(None), tracks.clone()];
        elements.extend(clusters.clone());
        elements.push(Element::Master(CUES, cues(cluster_at)));
        elements
    };

    // every position takes eight bytes, so the second layout is the size
    // of the first
    let first = layout(&[(INFO, 0), (TRACKS, 0), (CUES, 0)], [0, 0]);
    let mut at = 0;
    let (mut seeks, mut cluster_at) = (Vec::new(), Vec::new());
    for element in &first {
        match element.id() {
            INFO | TRACKS | CUES => seeks.push((element.id(), at)),
            CLUSTER => cluster_at.push(at),
            _ => {}
        }
        at += element.bytes().len() as u64;
    }

    matroska(layout(&seeks, [cluster_at[0], cluster_at[1]]))
}

/// How far into a cluster's data a block starts that lies behind the
/// blocks `ahead`. The data starts with a CRC-32 of 6 bytes when `checked`,
/// then the Timestamp of `timestamp`
fn place_in_cluster(checked: bool, timestamp: u64, ahead: &[Element]) -> u64 {
    let Element::Master(_, children) = cluster(timestamp, ahead.to_vec()) else {
        unreachable!("a cluster is a master");
    };
    let ahead: usize = children.iter().map(|child| child.bytes().len()).sum();

    ahead as u64 + if checked { 6 } else { 0 }
}

/// The places of the two lines of `two_clusters` in their clusters' data
fn places_of_the_lines(checked: bool) -> [u64; 2] {
    let video = [frame(1, 0, true, b"a video frame")];

    [
        place_in_cluster(checked, 0, &video),
        place_in_cluster(checked, 5000, &[]),
    ]
}

/// The times of the two lines of track 3 that a read by cue points gives
fn lines_by_cues(file: &[u8]) -> Result<Vec<(u128, Vec<u8>)>, String> {
    cued_lines(file, 2)
}

/// The times of the `count` lines of track 3 that a read by cue points
/// gives
fn cued_lines(file: &[u8], count: u64) -> Result<Vec<(u128, Vec<u8>)>, String> {
    let mut reader = MatroskaFile::open(Cursor::new(file)).unwrap();
    if !reader.read_by_cues(&[(3, count)]).unwrap() {
        return Err("the cue points are not gone by".to_owned());
    }
    let mut lines = Vec::new();
    loop {
        match reader.next_packet() {
            Ok(Some((_, packet))) => {
                let line = packet.frames.only().unwrap().to_vec();
                lines.push((packet.time.as_millis(), line));
            }
            Ok(None) => return Ok(lines),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// The times of the lines of track 3 that the walk of the clusters gives
fn walked_lines(file: &[u8]) -> Vec<(u128, Vec<u8>)> {
    let mut reader = MatroskaFile::open(Cursor::new(file)).unwrap();
    reader.read_tracks(&[3]);
    let lines = packets(&mut reader).into_iter().map(|(_, held)| {
        let packet = held.as_packet();
        (
            packet.time.as_millis(),
            packet.frames.only().unwrap().to_vec(),
        )
    });

    lines.collect()
}

/// A block's time counts from its cluster's Timestamp (RFC 9559 10.1),
/// and a CuePoint's place in a cluster counts from the start of that
/// cluster's data (5.1.5.1.2.3), a CRC-32 that comes first in it included.
/// So a reader that goes to a block reads its cluster's Timestamp first
#[test]
fn a_block_read_by_a_cue_point_counts_from_its_clusters_timestamp() {
    for checked in [false, true] {
        let [first, second] = places_of_the_lines(checked);
        let file = two_clusters(checked, |cluster_at| {
            vec![
                cue_point(100, 3, cluster_at[0], Some(first)),
                cue_point(5020, 3, cluster_at[1], Some(second)),
            ]
        });
        valid(&file);

        let lines = lines_by_cues(&file).unwrap();
        let expected: [(u128, &[u8]); 2] = [(100, b"a line"), (5020, b"another line")];
        assert_eq!(lines, expected.map(|(time, line)| (time, line.to_vec())));
    }
}

/// Cue points that name a cluster and no place in it, as older files have
/// them, do not say where a block lies, and are not gone by. One such cue
/// point of the track is enough: the others may be as many as the track
/// has blocks and still not be those blocks. Neither are Cues gone by that
/// list no block of the track
#[test]
fn cue_points_without_a_place_in_their_cluster_are_not_gone_by() {
    let [first, second] = places_of_the_lines(false);
    let without_places = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], None),
            cue_point(5020, 3, cluster_at[1], None),
        ]
    });
    let one_without_a_place = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], Some(first)),
            cue_point(5020, 3, cluster_at[1], Some(second)),
            cue_point(5020, 3, cluster_at[1], None),
        ]
    });
    let of_another_track = two_clusters(false, |cluster_at| {
        vec![
            cue_point(0, 1, cluster_at[0], Some(place_in_cluster(false, 0, &[]))),
            cue_point(5040, 1, cluster_at[1], None),
        ]
    });
    for file in [without_places, one_without_a_place, of_another_track] {
        assert_eq!(
            lines_by_cues(&file).unwrap_err(),
            "the cue points are not gone by"
        );
    }
}

/// Nothing keeps Cues from naming one block twice. The count the caller
/// gives is of blocks, so a block that two cue points name counts once
#[test]
fn a_block_that_two_cue_points_name_counts_once() {
    let [first, second] = places_of_the_lines(false);
    let file = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], Some(first)),
            cue_point(100, 3, cluster_at[0], Some(first)),
            cue_point(5020, 3, cluster_at[1], Some(second)),
        ]
    });

    assert_eq!(lines_by_cues(&file).unwrap(), walked_lines(&file));
    assert_eq!(walked_lines(&file).len(), 2);
}

/// A block is one track's. Cue points that put a block of each of two
/// tracks at one place are wrong of one of them, so they are not gone by
#[test]
fn cue_points_that_put_two_tracks_at_one_place_are_not_gone_by() {
    let [first, second] = places_of_the_lines(false);
    let file = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], Some(first)),
            cue_point(100, 1, cluster_at[0], Some(first)),
            cue_point(5020, 3, cluster_at[1], Some(second)),
        ]
    });
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert!(!reader.read_by_cues(&[(3, 2), (1, 1)]).unwrap());
    // the reader is as it was, and walks the clusters for every track
    assert_eq!(packets(&mut reader).len(), 4);

    // each track by itself has the count the caller gives
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert!(reader.read_by_cues(&[(3, 2)]).unwrap());
}

/// An input that fails while the Cues are read fails the call. A file
/// whose Cues do not read is another case: those list nothing
#[test]
fn an_input_that_fails_at_the_cues_fails_the_call() {
    struct Failing<R> {
        inner: R,
        fails: Rc<Cell<bool>>,
    }

    impl<R: Read> Read for Failing<R> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            match self.fails.get() {
                true => Err(io::Error::other("the disk is gone")),
                false => self.inner.read(bytes),
            }
        }
    }

    impl<R: Seek> Seek for Failing<R> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    let (file, lines) = film();
    let fails = Rc::new(Cell::new(false));
    let input = Failing {
        inner: Cursor::new(&file[..]),
        fails: Rc::clone(&fails),
    };
    let mut reader = MatroskaFile::open(input).unwrap();
    fails.set(true);
    let failed = reader.read_by_cues(&[(3, lines)]).unwrap_err();
    assert!(matches!(failed, muxkit::Error::Io(_)), "{failed}");
}

/// What a read of the two lines of track 3 by the cue points fails with,
/// and whether the reader says a cue point led astray
fn failed_read_by_cues(file: &[u8]) -> (muxkit::Error, bool) {
    let mut reader = MatroskaFile::open(Cursor::new(file)).unwrap();
    assert!(reader.read_by_cues(&[(3, 2)]).unwrap());
    assert!(!reader.a_cue_point_led_astray());
    loop {
        match reader.next_packet() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the read came to its end"),
            Err(error) => return (error, reader.a_cue_point_led_astray()),
        }
    }
}

/// A cue point that leads to another track's block, or to no block, fails
/// the read, and the reader says that a cue point did it. The caller's
/// count said the cue points list the track's blocks, and a block that is
/// not where they say is lost otherwise. The file's blocks are whole, so
/// the walk of the clusters still gives each line
#[test]
fn a_cue_point_that_leads_to_no_block_of_the_track_fails_the_read() {
    let [first, second] = places_of_the_lines(false);
    // the video frame of the first cluster, in place of its line
    let of_video = place_in_cluster(false, 0, &[]);
    let to_another_track = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], Some(of_video)),
            cue_point(5020, 3, cluster_at[1], Some(second)),
        ]
    });
    // one byte into the line's element
    let into_the_block = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], Some(first + 1)),
            cue_point(5020, 3, cluster_at[1], Some(second)),
        ]
    });
    // past the cluster's end
    let outside = two_clusters(false, |cluster_at| {
        vec![
            cue_point(100, 3, cluster_at[0], Some(first)),
            cue_point(5020, 3, cluster_at[1], Some(second + 4000)),
        ]
    });
    // an element that is no block, with the line right behind it. The
    // line is a block of the track, and it does not start where the cue
    // point says
    let line = frame(3, 20, true, b"another line");
    let behind_another_element = file_of_clusters(
        [
            cluster(
                0,
                vec![
                    frame(1, 0, true, b"a video frame"),
                    frame(3, 100, true, b"a line"),
                ],
            ),
            cluster(5000, vec![Element::uint(PREV_SIZE, 40), line]),
        ],
        |cluster_at| {
            vec![
                cue_point(100, 3, cluster_at[0], Some(first)),
                cue_point(5020, 3, cluster_at[1], Some(second)),
            ]
        },
    );

    for file in [
        to_another_track,
        into_the_block,
        outside,
        behind_another_element,
    ] {
        let (error, led_astray) = failed_read_by_cues(&file);
        assert!(
            matches!(error, muxkit::Error::Track { number: 3, .. }),
            "{error}"
        );
        assert!(led_astray, "{error}");
        assert_eq!(walked_lines(&file).len(), 2);
    }
}

/// A cluster's Timestamp should come first and does not have to (RFC 9559
/// 5.1.3.1), and every block of the cluster counts from it, one that lies
/// ahead of it too. A cue point may name such a block
#[test]
fn a_cued_block_ahead_of_its_clusters_timestamp_counts_from_it() {
    let [first, _] = places_of_the_lines(false);
    let ahead = frame(3, 20, true, b"another line");
    let video = frame(1, 40, true, b"more video");
    let timestamp = Element::uint(CLUSTER_TIMESTAMP, 5000);
    let behind_at = [&ahead, &timestamp, &video].map(|element| element.bytes().len() as u64);
    let behind_at: u64 = behind_at.iter().sum();
    let late_timestamp = Element::Master(
        CLUSTER,
        vec![ahead, timestamp, video, frame(3, 60, true, b"a third line")],
    );
    let file = file_of_clusters(
        [
            cluster(
                0,
                vec![
                    frame(1, 0, true, b"a video frame"),
                    frame(3, 100, true, b"a line"),
                ],
            ),
            late_timestamp,
        ],
        |cluster_at| {
            vec![
                cue_point(100, 3, cluster_at[0], Some(first)),
                cue_point(5020, 3, cluster_at[1], Some(0)),
                cue_point(5060, 3, cluster_at[1], Some(behind_at)),
            ]
        },
    );

    let lines = cued_lines(&file, 3).unwrap();
    assert_eq!(lines, walked_lines(&file));
    let times: Vec<u128> = lines.iter().map(|(time, _)| *time).collect();
    assert_eq!(times, [100, 5020, 5060]);
}

/// `next_track` tells the track of the packet that comes next, and leaves
/// it to be given, as `next_time` tells its time
#[test]
fn the_next_track_is_that_of_the_next_packet() {
    let (file, _) = film();
    let mut reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let mut count = 0;
    while let Some(track) = reader.next_track().unwrap() {
        assert_eq!(reader.next_track().unwrap(), Some(track));
        let (number, _) = reader.next_packet().unwrap().unwrap();
        assert_eq!(number, track);
        count += 1;
        if count == 500 {
            break;
        }
    }
    assert_eq!(count, 500);
}

/// A buffer that holds a packet in place of the one it held gives the new
/// packet back in every field, whatever the old one left in it: a packet
/// with BlockAdditions, ReferenceBlocks, a CodecState and a lace leaves
/// none of them to the plain packet that comes after it
#[test]
fn a_packet_buffer_holds_a_packet_in_place_of_another() {
    let lace = [0..2, 2..3, 3..7];
    let additions = [(1, 0..3), (4, 3..4)];
    let references = [-40_000_000, 80_000_000];
    let mut full = Packet::new(Duration::from_millis(1040), b"");
    full.duration = Some(Duration::from_millis(40));
    full.keep_duration = true;
    full.discardable = true;
    full.invisible = true;
    full.frames = Frames::laced(b"aabcccc", &lace);
    full.additions = Additions::listed(b"onex", &additions);
    full.discard_padding = Some(-5);
    full.codec_state = Some(b"state");
    full.references = &references;
    full.unnamed_children = &[0xFB, 0x81, 0x01];
    let mut plain = Packet::new(Duration::from_millis(80), b"a frame");
    plain.keyframe = true;

    let mut held = PacketBuf::default();
    for packet in [&full, &plain, &full, &plain] {
        held.hold(packet);
        assert_eq!(held, packet.to_buf());
    }
    let back = held.as_packet();
    assert_eq!(back.frames.only(), Some(&b"a frame"[..]));
    assert_eq!(back.additions.count(), 0);
    assert_eq!(back.references, [0i64; 0]);
    assert_eq!(back.codec_state, None);
    assert_eq!(back.unnamed_children, [0u8; 0]);
    assert_eq!((back.duration, back.discard_padding), (None, None));
    assert_eq!(held.len(), b"a frame".len());

    held.hold(&full);
    let back = held.as_packet();
    assert_eq!(back.additions.get(4), Some(&b"x"[..]));
    assert_eq!(back.references, references);
    assert_eq!(back.codec_state, Some(&b"state"[..]));
    // the bytes of the frames and of the BlockAdditionals
    assert_eq!(held.len(), 7 + 4);
}
