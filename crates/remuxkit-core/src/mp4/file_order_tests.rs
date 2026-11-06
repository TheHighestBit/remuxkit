use std::cell::Cell;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::rc::Rc;

use super::Mp4Error;
use super::clock::{Move, Packing, TrackClock};
use super::entry::MatroskaEntry;
use super::file_order::{FileOrderReader, TrackBlocks};
use super::movie::Movie;
use super::payload::PayloadChange;
use crate::testing::{
    Mp4File, Mp4Sample, Mp4Track, hvcc, mp4_box, mp4_full_box, sound_entry, timed_text_entry,
    timed_text_sample, visual_entry,
};

/// One frame as the reader gives it
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadFrame {
    track_id: u32,
    time: i64,
    keyframe: bool,
    data: Vec<u8>,
}

/// Every frame of every track of `file`, in the order the reader gives
/// them, and the reader's count of the bytes it read and of all bytes
fn read_all(file: &[u8], file_length: u64) -> Result<(Vec<ReadFrame>, u64, u64), Mp4Error> {
    let movie = Movie::read(&mut Cursor::new(file)).unwrap();
    let entries: Vec<MatroskaEntry> = (movie.tracks.iter())
        .map(|track| MatroskaEntry::read(&movie, track, &mut Cursor::new(file)).unwrap())
        .collect();
    let clocks: Vec<TrackClock> = (movie.tracks.iter().zip(&entries))
        .map(|(track, entry)| TrackClock::of(track, movie.timescale, entry.packing).unwrap())
        .collect();
    let moved = Move::of(&clocks);
    let tracks = (entries.iter().zip(&clocks))
        .map(|(entry, clock)| TrackBlocks::new(entry.track_id, clock, moved, entry.payload))
        .collect();

    let mut reader = FileOrderReader::new(Cursor::new(file), file_length, tracks)?;
    let mut frames = Vec::new();
    while let Some(frame) = reader.next()? {
        frames.push(ReadFrame {
            track_id: frame.track_id,
            time: frame.time,
            keyframe: frame.keyframe,
            data: frame.data.to_vec(),
        });
    }

    Ok((frames, reader.bytes_read(), reader.bytes()))
}

fn hevc(track_id: u32, samples: Vec<Mp4Sample>) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);

    Mp4Track::new(track_id, b"vide", entry, 1000, samples)
}

#[test]
fn the_frames_of_several_tracks_come_in_file_order_as_frames() {
    let mut video = hevc(
        1,
        (0..6)
            .map(|n| Mp4Sample {
                sync: n % 3 == 0,
                ..Mp4Sample::new(&[n; 3], 40)
            })
            .collect(),
    );
    video.chunk_sizes = vec![2];
    let text_samples = [
        timed_text_sample("", &[]),
        timed_text_sample("One", &[(0, 1)]),
        timed_text_sample("", &[]),
        timed_text_sample("Two", &[]),
    ];
    let text = Mp4Track::new(
        2,
        b"sbtl",
        timed_text_entry(),
        1000,
        text_samples
            .iter()
            .map(|sample| Mp4Sample::new(sample, 60))
            .collect(),
    );
    // big-endian floats, packed into chunks of two samples
    let floats = sound_entry(b"fl32", 0, 1, 32, 1000, &[]);
    let mut pcm = Mp4Track::new(
        3,
        b"soun",
        floats,
        1000,
        (0..5).map(|n| Mp4Sample::new(&[n, 1, 2, 3], 1)).collect(),
    );
    pcm.constant_size = true;
    pcm.chunk_sizes = vec![2];
    let file = Mp4File::new(vec![video, text, pcm]).bytes();

    let (frames, read, bytes) = read_all(&file, file.len() as u64).unwrap();
    let order: Vec<u32> = frames.iter().map(|frame| frame.track_id).collect();
    // each round of chunks holds the video's, the text's and the PCM's.
    // The empty cues are read and make no frame
    assert_eq!(order, [1, 1, 3, 1, 1, 2, 3, 1, 1, 3, 2]);
    let data: Vec<&[u8]> = frames.iter().map(|frame| &frame.data[..]).collect();
    let expected: [&[u8]; 11] = [
        &[0; 3],
        &[1; 3],
        &[3, 2, 1, 0, 3, 2, 1, 1],
        &[2; 3],
        &[3; 3],
        b"<i>O</i>ne",
        &[3, 2, 1, 2, 3, 2, 1, 3],
        &[4; 3],
        &[5; 3],
        &[3, 2, 1, 4],
        b"Two",
    ];
    assert_eq!(data, expected);
    let video: Vec<(i64, bool)> = (frames.iter())
        .filter(|frame| frame.track_id == 1)
        .map(|frame| (frame.time, frame.keyframe))
        .collect();
    let ms = 1_000_000;
    let expected: Vec<(i64, bool)> = (0..6).map(|n| (n * 40 * ms, n % 3 == 0)).collect();
    assert_eq!(video, expected);
    let pcm: Vec<i64> = (frames.iter())
        .filter(|frame| frame.track_id == 3)
        .map(|frame| frame.time)
        .collect();
    assert_eq!(pcm, [0, 2 * ms, 4 * ms]);
    let text = frames.iter().filter(|frame| frame.track_id == 2);
    assert_eq!(
        text.map(|frame| frame.time).collect::<Vec<_>>(),
        [60 * ms, 180 * ms]
    );
    // the empty cues' bytes count as read
    assert_eq!(read, bytes);
    let text_bytes: usize = text_samples.iter().map(Vec::len).sum();
    assert_eq!(bytes as usize, 6 * 3 + text_bytes + 5 * 4);
}

/// Signed 8-bit samples become the unsigned ones of the same values, as
/// Matroska's 8-bit PCM holds them
#[test]
fn signed_8_bit_samples_come_as_unsigned_ones() {
    let signed = sound_entry(b"twos", 0, 1, 8, 1000, &[]);
    let samples = [-128i8, -1, 0, 127].map(|value| Mp4Sample::new(&[value as u8], 1));
    let mut pcm = Mp4Track::new(1, b"soun", signed, 1000, samples.to_vec());
    pcm.constant_size = true;
    pcm.chunk_sizes = vec![4];
    let file = Mp4File::new(vec![pcm]).bytes();

    let (frames, _, _) = read_all(&file, file.len() as u64).unwrap();
    let data: Vec<&[u8]> = frames.iter().map(|frame| &frame.data[..]).collect();
    assert_eq!(data, [&[0, 127, 128, 255][..]]);
}

/// A file that counts the seeks that reach it, past those that only ask
/// where it is
struct Seeks {
    inner: Cursor<Vec<u8>>,
    seeks: Rc<Cell<usize>>,
}

impl Read for Seeks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Seek for Seeks {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if to != SeekFrom::Current(0) {
            self.seeks.set(self.seeks.get() + 1);
        }

        self.inner.seek(to)
    }
}

/// How many seeks the read of the first track of a file takes, when the
/// samples of a second track of `between` bytes each lie between its own
fn seeks_past(between: usize) -> usize {
    let small = hevc(1, (0..4).map(|n| Mp4Sample::new(&[n; 10], 40)).collect());
    let large = hevc(
        2,
        (0..4)
            .map(|_| Mp4Sample::new(&vec![9; between], 40))
            .collect(),
    );
    let file = Mp4File::new(vec![small, large]).bytes();
    let movie = Movie::read(&mut Cursor::new(&file)).unwrap();
    let clock = TrackClock::of(&movie.tracks[0], movie.timescale, Packing::Samples).unwrap();
    let tracks = vec![TrackBlocks::new(
        1,
        &clock,
        Move::default(),
        PayloadChange::Same,
    )];
    let seeks = Rc::default();
    let input = Seeks {
        inner: Cursor::new(file.clone()),
        seeks: Rc::clone(&seeks),
    };

    let mut reader = FileOrderReader::new(input, file.len() as u64, tracks).unwrap();
    let mut frames = 0;
    while let Some(frame) = reader.next().unwrap() {
        assert_eq!(frame.data, [frames; 10]);
        frames += 1;
    }

    assert_eq!(frames, 4);
    seeks.get()
}

#[test]
fn a_short_gap_is_read_through_and_a_long_one_is_a_seek() {
    // the reads start at the start of the file, ahead of the first sample
    assert_eq!(seeks_past(100_000), 0);
    assert_eq!(seeks_past(3 << 20), 3);
}

#[test]
fn a_sample_past_the_end_of_the_file_fails_before_it_is_read() {
    let file = Mp4File::new(vec![hevc(1, vec![Mp4Sample::new(&[1; 50], 40)])]).bytes();
    // the sample lies after the ftyp and the mdat's header
    match read_all(&file, 60) {
        Err(Mp4Error::SampleOutsideFile { track_id: 1, .. }) => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_sample_larger_than_the_reader_reads_fails_before_it_is_read() {
    let mut track = hevc(1, vec![Mp4Sample::new(&[1; 50], 40)]);
    let huge = 300u32 << 20;
    let stsz = [0, 1, huge]
        .iter()
        .flat_map(|word: &u32| word.to_be_bytes())
        .collect::<Vec<_>>();
    track.table_boxes = vec![mp4_full_box(b"stsz", 0, 0, &stsz)];
    let file = Mp4File::new(vec![track]).bytes();
    match read_all(&file, u64::MAX) {
        Err(Mp4Error::SampleTooLarge { track_id: 1, size }) => assert_eq!(size, u64::from(huge)),
        other => panic!("{other:?}"),
    }
}
