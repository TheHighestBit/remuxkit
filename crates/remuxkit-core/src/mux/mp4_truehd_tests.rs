use std::path::Path;

use muxkit::ebml::read_uint;
use muxkit::id;

use super::tests::{output, run};
use super::{Mux, MuxedChapters, MuxedTrack, Source};
use crate::spec::Edit;
use crate::testing::{Mp4File, Mp4Run, Mp4Sample, Mp4Track, mp4_mvex, sound_entry, with_fragments};

/// The major sync of a TrueHD access unit, after its length and its input
/// timing
const MAJOR_SYNC: [u8; 4] = [0xF8, 0x72, 0x6F, 0xBA];

/// A TrueHD access unit of 16 bytes, of 8 words: with a major sync where
/// `major`. Its other bytes are `n`
fn unit(major: bool, n: u8) -> Vec<u8> {
    let mut unit = vec![0x00, 0x08, 0, n];
    unit.extend(if major { MAJOR_SYNC } else { [n; 4] });
    unit.extend([n; 8]);

    unit
}

/// A sample of `units`, each a major-sync unit where its flag is set,
/// lasting 40 ticks of 48 kHz for each unit
fn sample_of(units: &[bool], first: u8) -> Mp4Sample {
    let bytes: Vec<u8> = (units.iter().zip(first..))
        .flat_map(|(major, n)| unit(*major, n))
        .collect();

    Mp4Sample::new(&bytes, 40 * units.len() as u32)
}

/// A TrueHD track keyed 1 at 48 kHz of `samples`
fn truehd(samples: Vec<Mp4Sample>) -> Mp4Track {
    let entry = sound_entry(b"mlpa", 0, 2, 16, 48000, &[]);

    Mp4Track::new(1, b"soun", entry, 48000, samples)
}

/// The mux of `file`, written as `in.mp4` in `dir`, into `out.mkv`: its
/// track 1
fn job(dir: &Path, file: &[u8]) -> Mux {
    let input = dir.join("in.mp4");
    std::fs::write(&input, file).unwrap();

    Mux {
        sources: vec![Source::Mp4(input)],
        output: dir.join("out.mkv"),
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number: 1,
            label: "0".to_owned(),
            uid: 1001,
            named: None,
            entry: muxkit::EntryEdits::default(),
            sync: None,
            alone: false,
            tap: None,
            conversion: None,
        }],
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// Each block of the output: its time in nanoseconds, its bytes and
/// whether it is a key block
fn blocks(job: &Mux) -> Vec<(u128, Vec<u8>, bool)> {
    assert_eq!(run(job).unwrap(), Vec::<String>::new());
    let mut reader = output(job);
    let mut blocks = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        let frame = packet.frames.iter().next().unwrap().to_vec();
        blocks.push((packet.time.as_nanos(), frame, packet.keyframe));
    }

    blocks
}

/// The DefaultDuration of the output's track
fn default_duration(job: &Mux) -> Option<u64> {
    let reader = output(job);
    let entry = reader.tracks().first().unwrap();

    entry
        .child(id::DEFAULT_DURATION)
        .and_then(|data| read_uint(data).ok())
}

/// The output of a TrueHD track holds one access unit to a block, as
/// mkvmerge writes TrueHD. The units of a sample share its duration
/// evenly, the first at the sample's time. A block is a key block where
/// its unit starts with a major sync, whatever the tables say of the
/// sample. The track states no DefaultDuration
#[test]
fn a_truehd_sample_is_written_as_its_access_units() {
    let dir = tempfile::tempdir().unwrap();
    let mut second = sample_of(&[true, false], 4);
    second.sync = false;
    let file = Mp4File::new(vec![truehd(vec![
        sample_of(&[true, false, false, false], 0),
        second,
    ])]);
    let job = job(dir.path(), &file.bytes());

    let expected = [
        (0, unit(true, 0), true),
        (833_333, unit(false, 1), false),
        (1_666_666, unit(false, 2), false),
        (2_500_000, unit(false, 3), false),
        (3_333_333, unit(true, 4), true),
        (4_166_666, unit(false, 5), false),
    ];
    let written = blocks(&job);
    // the output counts in its own ticks
    let near = |(at, bytes, key): &(u128, Vec<u8>, bool), want: &(u128, Vec<u8>, bool)| {
        at.abs_diff(want.0) < 1_000 && *bytes == want.1 && *key == want.2
    };
    assert_eq!(written.len(), expected.len(), "{written:?}");
    assert!(
        written
            .iter()
            .zip(&expected)
            .all(|(got, want)| near(got, want)),
        "{written:?}"
    );
    assert_eq!(default_duration(&job), None);
}

/// A fragmented file's TrueHD is written so too. Its fragments mark each
/// sample a sync sample, and a block is a key block where its unit starts
/// with a major sync all the same
#[test]
fn a_fragmented_truehd_track_is_keyed_by_its_major_syncs() {
    let dir = tempfile::tempdir().unwrap();
    let mut init = Mp4File::new(vec![truehd(Vec::new())]);
    init.moov_first = true;
    init.movie_boxes = vec![mp4_mvex(&[1])];
    let samples = vec![sample_of(&[true, false], 0), sample_of(&[false, false], 2)];
    let run = Mp4Run {
        track_id: 1,
        decode_time: None,
        samples,
    };
    let file = with_fragments(&init.bytes(), &[vec![run]]);
    let job = job(dir.path(), &file);

    let keys: Vec<bool> = blocks(&job).into_iter().map(|(.., key)| key).collect();
    assert_eq!(keys, [true, false, false, false]);
}

/// A sample that does not split into whole access units is one block, key
/// as the tables say: one whose unit runs past its end, one of a unit of
/// length 0, and one with bytes left after its last unit
#[test]
fn a_truehd_sample_of_no_whole_units_is_one_block_keyed_by_the_tables() {
    let dir = tempfile::tempdir().unwrap();
    // a major-sync unit that states 32 bytes, in 16
    let mut past_its_end = unit(true, 0);
    past_its_end[1] = 0x10;
    let mut not_sync = Mp4Sample::new(&past_its_end, 40);
    not_sync.sync = false;
    let of_length_0 = Mp4Sample::new(&[0, 0, 0, 0, 1, 2, 3, 4], 40);
    let mut left_over = unit(false, 2);
    left_over.push(9);
    let mut left_over = Mp4Sample::new(&left_over, 40);
    left_over.sync = false;
    let file = Mp4File::new(vec![truehd(vec![not_sync, of_length_0, left_over])]);
    let job = job(dir.path(), &file.bytes());

    let written: Vec<(usize, bool)> = (blocks(&job).into_iter())
        .map(|(_, bytes, key)| (bytes.len(), key))
        .collect();
    assert_eq!(written, [(16, false), (8, true), (17, false)]);
}
