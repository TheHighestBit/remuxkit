//! What the mux makes of an MP4 track of MPEG-4 part 2, MJPEG, ProRes,
//! DNxHR, H.263, AMR, A-law or mu-law: each sample of the tables a frame
//! at the time the reader's clock gives it, moved with the file's other
//! tracks. The shapes of file that ffmpeg read another way are
//! `mp4_codec_shapes_tests`

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{MatroskaFile, TrackEntry, id};

use super::tests::{output, run};
use super::{Mux, MuxedChapters, MuxedTrack, Source};
use crate::spec::{Edit, TrackSync};
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Run, Mp4Sample, Mp4Track, esds, ffmpeg_to_file, mp4_box, mp4_full_box,
    mp4_mvex, sound_entry, visual_entry, with_fragments,
};

/// The AudioSpecificConfig of AAC-LC in stereo at 48 kHz
const AAC_LC_48K_STEREO: [u8; 2] = [0x11, 0x90];

/// A kept track of source `source`, by its track_ID, with the UID the plan
/// draws for it
pub(super) fn kept_of(source: usize, track_id: u64, uid: u64) -> MuxedTrack {
    MuxedTrack {
        source,
        number: track_id,
        label: (track_id - 1).to_string(),
        uid,
        named: None,
        entry: muxkit::EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
        conversion: None,
    }
}

/// The mux of the MP4 file at `input` into `out.mkv` beside it: its tracks
/// `tracks`, by their track_IDs, under the UIDs 1001 and up
pub(super) fn job(input: PathBuf, tracks: &[u64]) -> Mux {
    let output = input.with_file_name("out.mkv");
    let kept = tracks.iter().zip(1001..);

    Mux {
        sources: vec![Source::Mp4(input)],
        output,
        webm: false,
        tracks: kept.map(|(id, uid)| kept_of(0, *id, uid)).collect(),
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// `bytes`, written as `name` in `dir`
pub(super) fn written(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();

    path
}

/// A block of the output
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Block {
    /// Its track's number in the output
    pub(super) number: u64,
    /// Its time, on the millisecond nearest
    pub(super) millis: u128,
    pub(super) bytes: Vec<u8>,
    pub(super) keyframe: bool,
    /// Its duration, on the millisecond nearest, where it states one
    pub(super) lasts: Option<u128>,
}

/// `time` on the millisecond nearest
fn nearest_millis(time: Duration) -> u128 {
    (time.as_nanos() + 500_000) / 1_000_000
}

/// Each block of the output of `job`, in the file's order
pub(super) fn blocks(job: &Mux) -> Vec<Block> {
    let mut reader = output(job);
    let mut blocks = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        blocks.push(Block {
            number,
            millis: nearest_millis(packet.time),
            bytes: packet.frames.iter().next().unwrap().to_vec(),
            keyframe: packet.keyframe,
            lasts: packet.duration.map(nearest_millis),
        });
    }

    blocks
}

/// The blocks of the output's track `number`
pub(super) fn of_track(job: &Mux, number: u64) -> Vec<Block> {
    blocks(job)
        .into_iter()
        .filter(|b| b.number == number)
        .collect()
}

/// The times in ms of the blocks of the output's track `number`
pub(super) fn times_of(job: &Mux, number: u64) -> Vec<u128> {
    of_track(job, number).iter().map(|b| b.millis).collect()
}

/// The frames of the blocks of the output's track `number`
pub(super) fn frames_of(job: &Mux, number: u64) -> Vec<Vec<u8>> {
    of_track(job, number).into_iter().map(|b| b.bytes).collect()
}

/// The output's entry of track `number`
pub(super) fn entry_of(job: &Mux, number: u64) -> TrackEntry {
    let reader = output(job);
    let mut entries = reader.tracks().iter();

    entries
        .find(|e| e.number() == Some(number))
        .unwrap()
        .clone()
}

pub(super) fn text(entry: &TrackEntry, id: u32) -> Option<String> {
    entry
        .child(id)
        .map(|data| String::from_utf8_lossy(data).into_owned())
}

pub(super) fn number(entry: &TrackEntry, id: u32) -> Option<u64> {
    entry.child(id).and_then(|data| read_uint(data).ok())
}

/// The value of the child `id` of the master `master_id` of `entry`
pub(super) fn number_in(entry: &TrackEntry, master_id: u32, id: u32) -> Option<u64> {
    let master = entry.child(master_id)?;
    let fields = children(master).ok()?;
    let field = fields.iter().find(|field| field.header.id == id)?;

    read_uint(field.data).ok()
}

/// A frame of a built video track
#[derive(Debug, Clone)]
pub(super) struct Frame {
    pub(super) bytes: Vec<u8>,
    /// Its place in the order the frames are shown
    pub(super) shown: u32,
    pub(super) keyframe: bool,
}

/// `count` frames of 64 by 48 at 25 Hz that the bundle's encoder writes in
/// `codec`, in the order they are decoded, and the codec's configuration.
/// `options` are the encoder's
pub(super) fn encoded_frames(
    dir: &Path,
    codec: &str,
    count: u32,
    options: &[&str],
) -> (Option<Vec<u8>>, Vec<Frame>) {
    let count = count.to_string();
    let source = ["-f", "lavfi", "-i", "testsrc2=size=64x48:rate=25"];
    let encode = [
        &["-frames:v", &count, "-c:v", codec][..],
        options,
        &["-f", "matroska"],
    ];
    let path = ffmpeg_to_file(dir, "frames.mkv", &[&source[..], &encode.concat()].concat());
    let mut file = MatroskaFile::open(File::open(&path).unwrap()).unwrap();
    let private = file.tracks()[0].codec_private().map(<[u8]>::to_vec);
    let mut frames = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        frames.push(Frame {
            bytes: packet.frames.iter().next().unwrap().to_vec(),
            // 40 ms a frame
            shown: (packet.time.as_millis() / 40) as u32,
            keyframe: packet.keyframe,
        });
    }

    (private, frames)
}

/// Eight MJPEG frames, each shown in the order it is decoded in. The
/// first and the fifth are sync samples
pub(super) fn mjpeg_frames(dir: &Path) -> Vec<Frame> {
    let (_, mut frames) = encoded_frames(dir, "mjpeg", 8, &[]);
    for (decoded, frame) in frames.iter_mut().enumerate() {
        frame.keyframe = decoded % 4 == 0;
    }

    frames
}

/// A video track of `track_id` of `frames` at 40 ms a frame in a timescale
/// of 1000, under `entry`. A frame's composition offset puts it at its
/// place in the order shown, one frame later than that place. Its keyframes
/// are its sync samples
pub(super) fn video_track(track_id: u32, entry: Vec<u8>, frames: &[Frame]) -> Mp4Track {
    let samples = (0i32..).zip(frames).map(|(decoded, frame)| Mp4Sample {
        bytes: frame.bytes.clone(),
        duration: 40,
        composition_offset: 40 * (frame.shown as i32 + 1 - decoded),
        sync: frame.keyframe,
    });

    Mp4Track::new(track_id, b"vide", entry, 1000, samples.collect())
}

/// An AAC track of `track_id` of `frames` frames of 1024 samples at 48 kHz,
/// 21 1/3 ms each, named `a0`, `a1` and so on
pub(super) fn aac(track_id: u32, frames: u8) -> Mp4Track {
    let entry = sound_entry(
        b"mp4a",
        0,
        2,
        16,
        48000,
        &[esds(0x40, Some(&AAC_LC_48K_STEREO))],
    );
    let samples = (0..frames).map(|n| Mp4Sample::new(format!("a{n}").as_bytes(), 1024));

    Mp4Track::new(track_id, b"soun", entry, 48000, samples.collect())
}

/// A track of A-law of `track_id`, of `samples` samples of one byte at
/// 8 kHz in one chunk, each byte its number. ffmpeg writes 16 into the
/// sample size field of such an entry
pub(super) fn a_law(track_id: u32, samples: u32) -> Mp4Track {
    let entry = sound_entry(b"alaw", 0, 1, 16, 8000, &[]);
    let samples = (0..samples).map(|n| Mp4Sample::new(&[n as u8], 1));
    let mut track = Mp4Track::new(track_id, b"soun", entry, 8000, samples.collect());
    track.chunk_sizes = vec![u32::MAX];
    track.constant_size = true;

    track
}

/// A fixture of `mp4-codecs/`, copied into `dir`
pub(super) fn fixture_in(dir: &Path, name: &str) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mp4-codecs");
    let path = dir.join(name);
    std::fs::copy(fixtures.join(name), &path).unwrap();

    path
}

/// The bytes of `file` at each of `samples`, an offset and a size
pub(super) fn samples_of(file: &Path, samples: &[(usize, usize)]) -> Vec<Vec<u8>> {
    let bytes = std::fs::read(file).unwrap();

    (samples.iter())
        .map(|&(offset, size)| bytes[offset..offset + size].to_vec())
        .collect()
}

/// MPEG-4 part 2 with two B frames between its I and P frames, under an
/// `mp4v` entry of object type 0x20, whose CodecPrivate is the VOL its
/// `esds` holds (ISO/IEC 14496-14, 3.1.2). Each frame is a sample of the
/// tables, and lies where the tables and the edit put it.
///
/// One media edit starts the media one frame in, where the first frame
/// shown lies. Every frame then lies at its place in the order shown, in
/// frames of 40 ms. The sync samples are the keyframes. A picture's
/// DefaultDuration is its most common `stts` delta
#[test]
fn mpeg4_part_2_with_b_frames_lies_where_its_tables_and_its_edit_put_it() {
    let dir = tempfile::tempdir().unwrap();
    let (vol, frames) = encoded_frames(dir.path(), "mpeg4", 9, &["-bf", "2", "-g", "12"]);
    let vol = vol.unwrap();
    let reordered = (frames.iter().enumerate()).any(|(decoded, f)| f.shown as usize != decoded);
    assert!(reordered, "the frames hold B frames");
    let entry = visual_entry(b"mp4v", 64, 48, &[esds(0x20, Some(&vol))]);
    let mut track = video_track(1, entry, &frames);
    track.edits = Some(vec![Mp4Edit::new(360, 40)]);
    let input = written(dir.path(), "in.mp4", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let expected: Vec<(u128, Vec<u8>, bool)> = (frames.iter())
        .map(|frame| {
            (
                40 * u128::from(frame.shown),
                frame.bytes.clone(),
                frame.keyframe,
            )
        })
        .collect();
    let given: Vec<(u128, Vec<u8>, bool)> = (blocks(&job).into_iter())
        .map(|b| (b.millis, b.bytes, b.keyframe))
        .collect();
    assert_eq!(given, expected);
    let entry = entry_of(&job, 1);
    assert_eq!(
        text(&entry, id::CODEC_ID).as_deref(),
        Some("V_MPEG4/ISO/ASP")
    );
    assert_eq!(entry.codec_private(), Some(&vol[..]));
    assert_eq!(number(&entry, id::DEFAULT_DURATION), Some(40_000_000));
    assert_eq!(number_in(&entry, id::VIDEO, id::PIXEL_WIDTH), Some(64));
    assert_eq!(number_in(&entry, id::VIDEO, id::PIXEL_HEIGHT), Some(48));
}

/// The entry of an MJPEG track holds what the reader takes of the boxes
/// that are no sample entry, as it takes them of any MP4 track: the
/// language of `mdhd` in both forms, the name of `udta/name` without the
/// white space around it, FlagEnabled 0 where `tkhd` does not mark the
/// track enabled, the display size `tkhd` states, and a Projection of the
/// turn its matrix gives (`r_qtmp4.cpp:984-999, 1674, 2173, 2966-2979`).
/// Where `tkhd` states no size, a `pasp` of 2:1 widens the 64 by 48 pixels
/// to a display size of 128 by 48. mkvmerge does not read `pasp`
#[test]
fn an_mjpeg_entry_holds_what_the_reader_takes_of_the_boxes_beside_its_sample_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (_, frames) = encoded_frames(dir.path(), "mjpeg", 2, &[]);
    let mut track = video_track(1, visual_entry(b"jpeg", 64, 48, &[]), &frames);
    // `ger`, as `mdhd` packs it in three letters of five bits less 0x60
    track.language = (7 << 10) | (5 << 5) | 18;
    track.name = Some(b" Bild ".to_vec());
    // in the movie, and not enabled
    track.flags = 0x2;
    (track.width, track.height) = (96, 48);
    // a, b, u, c, d, v, x, y, w of a quarter turn, which mkvmerge writes
    // as a roll of 90 [measured]
    track.matrix = [0, -0x1_0000, 0, 0x1_0000, 0, 0, 0, 0, 0x4000_0000];
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let entry = entry_of(&job, 1);
    assert_eq!(text(&entry, id::CODEC_ID).as_deref(), Some("V_MJPEG"));
    assert_eq!(entry.codec_private(), None);
    assert_eq!(text(&entry, id::LANGUAGE).as_deref(), Some("ger"));
    assert_eq!(text(&entry, id::LANGUAGE_BCP47).as_deref(), Some("de"));
    assert_eq!(text(&entry, id::NAME).as_deref(), Some("Bild"));
    assert_eq!(number(&entry, id::FLAG_ENABLED), Some(0));
    assert_eq!(number_in(&entry, id::VIDEO, id::DISPLAY_WIDTH), Some(96));
    assert_eq!(number_in(&entry, id::VIDEO, id::DISPLAY_HEIGHT), Some(48));
    let video = entry.child(id::VIDEO).unwrap();
    let fields = children(video).unwrap();
    let projection = fields.iter().find(|f| f.header.id == id::PROJECTION);
    let pose = children(projection.unwrap().data).unwrap();
    let roll = pose
        .iter()
        .find(|f| f.header.id == id::PROJECTION_POSE_ROLL);
    let roll = f32::from_be_bytes(roll.unwrap().data.try_into().unwrap());
    assert_eq!(roll, 90.0);
    let encoded: Vec<Vec<u8>> = frames.iter().map(|frame| frame.bytes.clone()).collect();
    assert_eq!(frames_of(&job, 1), encoded);

    let pasp = mp4_box(b"pasp", &[2u32.to_be_bytes(), 1u32.to_be_bytes()].concat());
    let wide = video_track(1, visual_entry(b"jpeg", 64, 48, &[pasp]), &frames);
    let input = written(dir.path(), "wide.mov", &Mp4File::new(vec![wide]).bytes());
    let job = self::job(input, &[1]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let entry = entry_of(&job, 1);
    assert_eq!(number_in(&entry, id::VIDEO, id::DISPLAY_WIDTH), Some(128));
    assert_eq!(number_in(&entry, id::VIDEO, id::DISPLAY_HEIGHT), Some(48));
}

/// ProRes 422 Proxy (`apco`). The frame of a sample leaves out the size and
/// `icpf` ahead of it, as the Matroska codec mapping of `V_PRORES` asks.
/// The CodecPrivate is the entry's type.
///
/// The fixture holds three frames of 634 bytes from bytes 36, 670 and 1304,
/// each 512 ticks of 12288, under an edit that starts the media at its
/// start
#[test]
fn prores_frames_go_out_without_their_atom_header() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path(), "prores.mov");
    let job = job(input.clone(), &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let samples = samples_of(&input, &[(36, 634), (670, 634), (1304, 634)]);
    let without_header: Vec<Vec<u8>> = (samples.iter()).map(|frame| frame[8..].to_vec()).collect();
    assert_eq!(frames_of(&job, 1), without_header);
    // 512 ticks of 12288 are 41 2/3 ms, on the millisecond nearest
    assert_eq!(times_of(&job, 1), [0, 42, 83]);
    let entry = entry_of(&job, 1);
    assert_eq!(text(&entry, id::CODEC_ID).as_deref(), Some("V_PRORES"));
    assert_eq!(entry.codec_private(), Some(&b"apco"[..]));
    assert_eq!(number(&entry, id::DEFAULT_DURATION), Some(41_666_667));
}

/// DNxHR LB (`AVdh`) goes out as `V_QUICKTIME`, with its frames as the file
/// holds them.
///
/// The fixture holds three frames of 8192 bytes from bytes 36, 8228 and
/// 16420, each 512 ticks of 12288
#[test]
fn dnxhr_frames_go_out_as_the_file_holds_them() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path(), "dnxhr.mov");
    let job = job(input.clone(), &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let samples = samples_of(&input, &[(36, 8192), (8228, 8192), (16420, 8192)]);
    assert_eq!(frames_of(&job, 1), samples);
    assert_eq!(times_of(&job, 1), [0, 42, 83]);
    let entry = entry_of(&job, 1);
    assert_eq!(text(&entry, id::CODEC_ID).as_deref(), Some("V_QUICKTIME"));
}

/// H.263 and AMR, as a `.3gp` file has them. H.263 goes out under Video
/// for Windows and AMR under the ACM. Each frame goes out as the file
/// holds it.
///
/// The fixture's H.263 has six frames of 512 ticks of 12288, the first and
/// the fourth sync samples, under an edit from 0. Its AMR has thirteen
/// samples of 32 bytes of 160 ticks of 8000, under an edit from 50 ticks.
/// So the AMR's first sample starts at -6.25 ms, and the move puts it at 0
/// and the H.263 at 6.25 ms. The picture's DefaultDuration is its `stts`
/// delta, and the sound's one frame length. Their samples lie at the
/// offsets the fixture's tables give
#[test]
fn h263_and_amr_of_a_3gp_file_go_out_as_the_file_holds_them() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path(), "h263-amr.3gp");
    let job = job(input.clone(), &[1, 2]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    // 6 1/4 ms and frames of 41 2/3 ms, on the millisecond nearest
    assert_eq!(times_of(&job, 1), [6, 48, 90, 131, 173, 215]);
    let keys: Vec<bool> = of_track(&job, 1).iter().map(|b| b.keyframe).collect();
    assert_eq!(keys, [true, false, false, true, false, false]);
    let pictures = [
        (76, 5575),
        (5715, 2940),
        (8719, 2897),
        (11680, 5580),
        (17324, 3003),
        (20391, 3056),
    ];
    assert_eq!(frames_of(&job, 1), samples_of(&input, &pictures));
    let every_20_ms: Vec<u128> = (0..13).map(|n| 20 * n).collect();
    assert_eq!(times_of(&job, 2), every_20_ms);
    let sound = [
        44, 5651, 5683, 8655, 8687, 11616, 11648, 17260, 17292, 20327, 20359, 23447, 23479,
    ];
    let sound: Vec<(usize, usize)> = sound.into_iter().map(|offset| (offset, 32)).collect();
    assert_eq!(frames_of(&job, 2), samples_of(&input, &sound));

    let entries = [entry_of(&job, 1), entry_of(&job, 2)];
    let codec_ids = entries.each_ref().map(|e| text(e, id::CODEC_ID));
    assert_eq!(
        codec_ids,
        [Some("V_MS/VFW/FOURCC".into()), Some("A_MS/ACM".into())]
    );
    let lasts = entries.each_ref().map(TrackEntry::default_duration);
    assert_eq!(
        lasts,
        [
            Some(Duration::from_nanos(41_666_667)),
            Some(Duration::from_millis(20))
        ]
    );
}

/// A track of A-law or of mu-law sound of one byte a sample at 8 kHz, in
/// chunks of `chunk_sizes` samples of the byte of their number
fn companded(track_id: u32, fourcc: &[u8; 4], chunk_sizes: &[u32]) -> Mp4Track {
    let mut track = a_law(track_id, chunk_sizes.iter().sum());
    track.entries = vec![sound_entry(fourcc, 0, 1, 16, 8000, &[])];
    track.chunk_sizes = chunk_sizes.to_vec();

    track
}

/// A-law and mu-law go out byte for byte, in blocks as the reader cuts a
/// chunk of any PCM: blocks of 40 ms, the last of a chunk shorter than
/// 80 ms, each at its count of samples from the track's start. 40 ms are
/// 320 samples at 8 kHz, and a chunk under 640 samples is one block. No
/// DefaultDuration is stated
#[test]
fn a_law_and_mu_law_go_out_in_the_blocks_of_the_readers_pcm() {
    let dir = tempfile::tempdir().unwrap();
    // 60, 20, 43 and 127 ms of samples
    let chunk_sizes = [480, 160, 344, 1016];
    for fourcc in [b"alaw", b"ulaw"] {
        let file = Mp4File::new(vec![companded(1, fourcc, &chunk_sizes)]);
        let input = written(dir.path(), "in.mov", &file.bytes());
        let job = job(input, &[1]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        // each block: its first sample and its samples
        let cut = [
            (0, 480),
            (480, 160),
            (640, 344),
            (984, 320),
            (1304, 320),
            (1624, 376),
        ];
        let blocks = of_track(&job, 1);
        let got: Vec<(u128, Vec<u8>)> =
            blocks.iter().map(|b| (b.millis, b.bytes.clone())).collect();
        let expected: Vec<(u128, Vec<u8>)> = (cut.iter())
            .map(|&(first, samples)| {
                let bytes = (first..first + samples).map(|n: u32| n as u8).collect();
                (u128::from(first) / 8, bytes)
            })
            .collect();
        assert_eq!(got, expected, "{fourcc:?}");
        assert!(blocks.iter().all(|block| block.keyframe));
        let entry = entry_of(&job, 1);
        assert_eq!(text(&entry, id::CODEC_ID).as_deref(), Some("A_MS/ACM"));
        assert_eq!(number(&entry, id::DEFAULT_DURATION), None);
    }
}

/// A-law under an edit list that keeps some of its chunks: the bytes of
/// the chunks the edit leaves out, ahead of the kept ones and after them,
/// are left out, as of any PCM.
///
/// Chunks of 480, 160, 344 and 1016 samples at 8 kHz, after an empty edit
/// of 10 ms, from the media's sample 700 for 30 ms. The edit keeps the
/// third chunk, which ends past sample 700 and starts before the edit's end
/// at sample 940, and no other. It is one block of 344 samples, the bytes
/// of samples 640 to 983
#[test]
fn a_law_under_an_edit_keeps_the_chunks_the_edit_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let mut track = a_law(1, 2000);
    track.chunk_sizes = vec![480, 160, 344, 1016];
    track.edits = Some(vec![Mp4Edit::new(10, -1), Mp4Edit::new(30, 700)]);
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let kept: Vec<u8> = (640..984).map(|n: u32| n as u8).collect();
    assert_eq!(times_of(&job, 1), [0]);
    assert_eq!(frames_of(&job, 1), [kept]);
}

/// An MJPEG track lies where the reader's clock of its edit list has it,
/// with the file's move, as mkvmerge times an MP4 track
/// (`r_qtmp4.cpp:2685-2788`). Beside it lies an AAC track, which starts at
/// 0 and anchors the move.
///
/// Eight MJPEG frames of 40 ms in a timescale of 1000, the first and the
/// fifth sync samples, each composition offset one frame:
///
/// - without an edit list, the frames lie at 40 to 320 ms;
/// - one media edit moves every frame back by its media time, and trims
///   nothing. One of 200 ms, a sync sample's time, puts the first frame at
///   -160 ms, so the move brings it to 0 and the AAC to 160 ms. One of
///   210 ms, between two frames, puts the AAC at 170 ms;
/// - an empty edit of 100 ms ahead of the media from 40 ms puts the frame
///   the media shows at 40 ms at 100 ms, and each later one 40 ms on;
/// - an empty edit of 100 ms ahead of 120 ms of the media from 210 ms keeps
///   the frames from the sync sample before 210 ms, the fifth at 200 ms, to
///   the last shown before 330 ms, the eighth at 320 ms. Each lies 110 ms
///   earlier than in the media
#[test]
fn an_mjpeg_track_lies_where_the_clock_of_its_edit_list_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let frames = mjpeg_frames(dir.path());
    let times = |edits: Option<Vec<Mp4Edit>>| -> (Vec<u128>, Vec<u128>, Vec<Vec<u8>>) {
        let mut video = video_track(1, visual_entry(b"jpeg", 64, 48, &[]), &frames);
        video.edits = edits;
        let file = Mp4File::new(vec![video, aac(2, 3)]);
        let input = written(dir.path(), "in.mov", &file.bytes());
        let job = job(input, &[1, 2]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        (times_of(&job, 1), times_of(&job, 2), frames_of(&job, 1))
    };
    let every_frame: Vec<Vec<u8>> = frames.iter().map(|frame| frame.bytes.clone()).collect();

    let (video, audio, bytes) = times(None);
    assert_eq!(video, [40, 80, 120, 160, 200, 240, 280, 320]);
    assert_eq!(audio, [0, 21, 43]);
    assert_eq!(bytes, every_frame);

    let (video, audio, bytes) = times(Some(vec![Mp4Edit::new(320, 200)]));
    assert_eq!(video, [0, 40, 80, 120, 160, 200, 240, 280]);
    assert_eq!(audio, [160, 181, 203]);
    assert_eq!(bytes, every_frame);

    let (video, audio, _) = times(Some(vec![Mp4Edit::new(320, 210)]));
    assert_eq!(video, [0, 40, 80, 120, 160, 200, 240, 280]);
    assert_eq!(audio, [170, 191, 213]);

    let delayed = vec![Mp4Edit::new(100, -1), Mp4Edit::new(320, 40)];
    let (video, audio, _) = times(Some(delayed));
    assert_eq!(video, [100, 140, 180, 220, 260, 300, 340, 380]);
    assert_eq!(audio, [0, 21, 43]);

    let cut = vec![Mp4Edit::new(100, -1), Mp4Edit::new(120, 210)];
    let (video, audio, bytes) = times(Some(cut));
    assert_eq!(video, [90, 130, 170, 210]);
    assert_eq!(audio, [0, 21, 43]);
    assert_eq!(bytes, every_frame[4..]);
}

/// A fragmented file's MJPEG track lies at its samples' decode times plus
/// their composition offsets, which `trun` of version 1 states signed, as
/// the reader reads them and as mkvmerge presents them. The frames go out
/// in the order they are decoded in.
///
/// One fragment of four MJPEG frames of 40 ms from 0, with composition
/// offsets of 0, 40, -40 and 0 ms, shows them at 0, 80, 40 and 120 ms
#[test]
fn a_fragmented_files_mjpeg_lies_at_its_signed_composition_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let frames = mjpeg_frames(dir.path());
    let mut video = video_track(1, visual_entry(b"jpeg", 64, 48, &[]), &[]);
    video.samples.clear();
    let mut file = Mp4File::new(vec![video, aac(2, 0)]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1, 2])];
    let offsets = [0, 40, -40, 0];
    let samples = (frames.iter().zip(offsets)).map(|(frame, offset)| Mp4Sample {
        composition_offset: offset,
        sync: frame.keyframe,
        ..Mp4Sample::new(&frame.bytes, 40)
    });
    let runs = vec![
        Mp4Run {
            track_id: 1,
            decode_time: Some(0),
            samples: samples.collect(),
        },
        Mp4Run {
            track_id: 2,
            decode_time: Some(0),
            samples: aac(2, 3).samples,
        },
    ];
    let fragmented = with_fragments(&file.bytes(), &[runs]);
    let job = job(written(dir.path(), "in.mp4", &fragmented), &[1, 2]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(times_of(&job, 1), [0, 80, 40, 120]);
    assert_eq!(times_of(&job, 2), [0, 21, 43]);
    let first_four: Vec<Vec<u8>> = frames[..4]
        .iter()
        .map(|frame| frame.bytes.clone())
        .collect();
    assert_eq!(frames_of(&job, 1), first_four);
}

/// A sync moves an A-law track as it moves any track the reader reads,
/// near and far. A job may keep the A-law alone, or take its file as an
/// extra. 960 samples at 8 kHz are three blocks of 40 ms
#[test]
fn an_a_law_track_takes_a_sync_alone_and_as_an_extra() {
    let dir = tempfile::tempdir().unwrap();
    let hevc = |frames: u8| {
        let entry = visual_entry(
            b"hvc1",
            64,
            48,
            &[mp4_box(b"hvcC", &crate::testing::hvcc(&[]))],
        );
        let samples = (0..frames).map(|n| Mp4Sample {
            sync: n == 0,
            ..Mp4Sample::new(format!("h{n}").as_bytes(), 40)
        });
        Mp4Track::new(1, b"vide", entry, 1000, samples.collect())
    };
    let file = Mp4File::new(vec![hevc(3), a_law(2, 960)]);
    let input = written(dir.path(), "in.mp4", &file.bytes());

    let mut synced = job(input.clone(), &[1, 2]);
    synced.tracks[1].sync = Some(TrackSync {
        shift_ms: 100,
        stretch: None,
    });
    assert_eq!(run(&synced).unwrap(), Vec::<String>::new());
    assert_eq!(times_of(&synced, 2), [100, 140, 180]);
    assert_eq!(times_of(&synced, 1), [0, 40, 80]);

    // a minute later, through a read of its own
    synced.tracks[1].sync = Some(TrackSync {
        shift_ms: 60_000,
        stretch: None,
    });
    synced.tracks[1].alone = true;
    assert_eq!(run(&synced).unwrap(), Vec::<String>::new());
    assert_eq!(times_of(&synced, 2), [60_000, 60_040, 60_080]);

    let alone = job(input.clone(), &[2]);
    assert_eq!(run(&alone).unwrap(), Vec::<String>::new());
    assert_eq!(times_of(&alone, 1), [0, 40, 80]);

    // the file as an extra of an MP4 input, whose HEVC the output keeps
    let other = written(
        dir.path(),
        "other.mp4",
        &Mp4File::new(vec![hevc(2)]).bytes(),
    );
    let mut with_extra = job(input.clone(), &[2]);
    with_extra.sources = vec![Source::Mp4(other), Source::Mp4(input)];
    with_extra.tracks = vec![kept_of(0, 1, 1001), kept_of(1, 2, 1002)];
    assert_eq!(run(&with_extra).unwrap(), Vec::<String>::new());
    assert_eq!(times_of(&with_extra, 1), [0, 40]);
    assert_eq!(times_of(&with_extra, 2), [0, 40, 80]);
}

/// An `ilst` with the encoder delay `iTunSMPB` states in hex: `delay`
/// samples
pub(super) fn encoder_delay(delay: u32) -> Vec<u8> {
    let text = format!(" 00000000 {delay:08X} 00000000 0000000000000000");
    let part = |kind: &[u8; 4], body: &str| mp4_box(kind, &[&[0; 4], body.as_bytes()].concat());
    let data = [&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();
    let item = mp4_box(
        b"----",
        &[
            part(b"mean", "com.apple.iTunes"),
            part(b"name", "iTunSMPB"),
            mp4_box(b"data", &data),
        ]
        .concat(),
    );
    let meta = mp4_full_box(b"meta", 0, 0, &mp4_box(b"ilst", &item));

    mp4_box(b"udta", &meta)
}

/// mkvmerge moves the first kept audio track of an MP4 earlier by the
/// encoder delay of `iTunSMPB` (`r_qtmp4.cpp:409-415`), and the reader
/// moves A-law and AMR so as it moves any first audio track. A block the
/// delay puts before 0 is left out.
///
/// A delay of 400 samples is 50 ms at 8 kHz. It puts A-law's blocks of
/// 40 ms at -50, -10 and 30 ms, and keeps the last. It puts AMR's six
/// frames of 20 ms at -50 to 50 ms, and keeps the last three. The AAC
/// beside it, as the second audio track, stays at 0
#[test]
fn a_first_audio_track_of_a_law_or_amr_is_moved_by_the_encoder_delay() {
    let dir = tempfile::tempdir().unwrap();
    let amr = {
        let entry = sound_entry(b"samr", 0, 1, 16, 8000, &[mp4_box(b"damr", &[0; 9])]);
        let samples = (0..6).map(|n| Mp4Sample::new(&[n; 32], 160));
        Mp4Track::new(1, b"soun", entry, 8000, samples.collect())
    };
    for (first, kept) in [(a_law(1, 960), vec![30]), (amr, vec![10, 30, 50])] {
        let mut file = Mp4File::new(vec![first, aac(2, 3)]);
        file.movie_boxes = vec![encoder_delay(400)];
        let input = written(dir.path(), "in.mp4", &file.bytes());
        let job = job(input, &[1, 2]);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        assert_eq!(times_of(&job, 1), kept);
        assert_eq!(times_of(&job, 2), [0, 21, 43]);
    }
}
