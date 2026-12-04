//! The shapes of MP4 file whose tracks of MJPEG, ProRes, A-law, mu-law and
//! QuickTime text ffmpeg reads another way than the MP4 reader: QuickTime's
//! count of PCM in samples of one byte, samples of PCM that differ in size,
//! line ends and encodings of text, a fragment's second run, an empty
//! sample, a first sample that is no sync sample, and a file cut short.
//! Each comes out by the reader's rule for every track. So do the fields
//! of MJPEG and the header of a ProRes frame

use std::fs::File;
use std::path::Path;

use muxkit::{MatroskaFile, TrackEntry, id};

use super::mp4_codecs_tests::{
    Frame, a_law, blocks, encoded_frames, entry_of, frames_of, job, mjpeg_frames, number_in,
    of_track, times_of, video_track, written,
};
use super::tests::run;
use super::{Mux, MuxError};
use crate::testing::{
    self, Mp4File, Mp4Run, Mp4Sample, Mp4Track, ffmpeg_to_file, mp4_box, mp4_full_box, mp4_mvex,
    run_tool, sample_entry, sound_entry, visual_entry, with_fragments,
};

/// The bytes of the blocks of the output's track `number`, one after the
/// other
fn bytes_of(job: &Mux, number: u64) -> Vec<u8> {
    of_track(job, number)
        .into_iter()
        .flat_map(|b| b.bytes)
        .collect()
}

/// QuickTime's sound entry may count PCM in samples of one byte whatever
/// its frames hold, which `stsz` states as a size of 1. The reader takes
/// the frame from the entry, as it does for any PCM. Stereo mu-law at
/// 8 kHz holds frames of two bytes.
///
/// Chunks of 400 and 300 frames, 50 and 37 1/2 ms, are a block each, at 0
/// and 50 ms. Every byte of every frame goes out, in order
#[test]
fn stereo_mu_law_counted_in_samples_of_one_byte_goes_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    let entry = sound_entry(b"ulaw", 0, 2, 16, 8000, &[]);
    let frames = (0..700u32).map(|n| Mp4Sample::new(&[n as u8, (n >> 8) as u8 | 0x80], 1));
    let mut track = Mp4Track::new(1, b"soun", entry, 8000, frames.collect());
    track.chunk_sizes = vec![400, 300];
    let stsz = [1u32.to_be_bytes(), 700u32.to_be_bytes()];
    track.table_boxes = vec![mp4_full_box(b"stsz", 0, 0, stsz.as_flattened())];
    let source: Vec<u8> = (track.samples.iter())
        .flat_map(|s| s.bytes.clone())
        .collect();
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(times_of(&job, 1), [0, 50]);
    let sizes: Vec<usize> = of_track(&job, 1).iter().map(|b| b.bytes.len()).collect();
    assert_eq!(sizes, [800, 600]);
    assert_eq!(bytes_of(&job, 1), source);
}

/// A-law in samples of 40 ms whose last sample is shorter: each sample of
/// the listed sizes is a block, at its time from `stts`. 320 bytes are
/// 40 ms at 8 kHz, and the last of 160 lasts 20 ms
#[test]
fn a_law_whose_last_sample_is_shorter_goes_out_a_block_a_sample() {
    let dir = tempfile::tempdir().unwrap();
    let entry = sound_entry(b"alaw", 0, 1, 16, 8000, &[]);
    let sizes = [320u32, 320, 320, 160];
    let samples =
        (sizes.iter().zip(0u8..)).map(|(size, n)| Mp4Sample::new(&vec![n; *size as usize], *size));
    let track = Mp4Track::new(1, b"soun", entry, 8000, samples.collect());
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let blocks: Vec<(u128, Vec<u8>)> = (of_track(&job, 1).into_iter())
        .map(|b| (b.millis, b.bytes))
        .collect();
    let expected: Vec<(u128, Vec<u8>)> = (sizes.iter().zip(0u8..).zip([0, 40, 80, 120]))
        .map(|((size, n), millis)| (millis, vec![n; *size as usize]))
        .collect();
    assert_eq!(blocks, expected);
}

/// The bytes of a frame of A-law come from the fields of a QuickTime sound
/// entry's version where `stsz` counts samples of one byte, as mkvmerge
/// reads them (`r_qtmp4.cpp:2843-2849`). Version 1 states the bytes of a
/// frame over the samples of a packet. Version 2 states the channels in a
/// field of its own. Its field of version 0 holds a placeholder of 3.
///
/// A version 1 entry of one channel whose fields state 2 bytes a frame,
/// and a version 2 entry of two channels, each of 700 frames in chunks of
/// 400 and 300 at 8 kHz: blocks of 800 and 600 bytes at 0 and 50 ms
#[test]
fn a_law_takes_its_frame_from_the_fields_of_its_sound_entrys_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut version_1 = sound_entry(b"alaw", 1, 1, 8, 8000, &[]);
    // the bytes of a frame, after the samples and the bytes of a packet
    version_1[44..48].copy_from_slice(&2u32.to_be_bytes());
    let version_2 = sound_entry(b"alaw", 2, 2, 8, 8000, &[]);
    for entry in [version_1, version_2] {
        let frames = (0..700u32).map(|n| Mp4Sample::new(&[n as u8, (n >> 8) as u8], 1));
        let mut track = Mp4Track::new(1, b"soun", entry, 8000, frames.collect());
        track.chunk_sizes = vec![400, 300];
        let stsz = [1u32.to_be_bytes(), 700u32.to_be_bytes()];
        track.table_boxes = vec![mp4_full_box(b"stsz", 0, 0, stsz.as_flattened())];
        let source: Vec<u8> = (track.samples.iter())
            .flat_map(|s| s.bytes.clone())
            .collect();
        let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
        let job = job(input, &[1]);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        assert_eq!(times_of(&job, 1), [0, 50]);
        let sizes: Vec<usize> = of_track(&job, 1).iter().map(|b| b.bytes.len()).collect();
        assert_eq!(sizes, [800, 600]);
        assert_eq!(bytes_of(&job, 1), source);
    }
}

/// A-law in a fragmented file, in two runs of four samples of 80 ms in
/// all. The second run's samples differ in size. Every byte goes out in
/// order, from 0.
///
/// The reader packs the PCM of a fragmented file whose samples differ in
/// size by chunks, and a fragment's run is a chunk. A chunk is cut into
/// blocks of 40 ms between two frames. A chunk shorter than 80 ms is one
/// block. So each run is two blocks of 320 bytes, at 0, 40, 80 and 120 ms
#[test]
fn a_law_of_a_fragmented_file_goes_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut empty = a_law(1, 0);
    empty.chunk_sizes = vec![1];
    let mut file = Mp4File::new(vec![empty]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1])];
    // a byte a sample at 8 kHz
    let sizes = [[160; 4], [160, 80, 240, 160]];
    let run_of = |run: usize, decode_time| Mp4Run {
        track_id: 1,
        decode_time: Some(decode_time),
        samples: (4 * run as u8..)
            .zip(sizes[run])
            .map(|(n, size)| Mp4Sample::new(&vec![n; size], size as u32))
            .collect(),
    };
    let fragmented = with_fragments(&file.bytes(), &[vec![run_of(0, 0)], vec![run_of(1, 640)]]);
    let job = job(written(dir.path(), "in.mov", &fragmented), &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let source: Vec<u8> = (0u8..)
        .zip(sizes.as_flattened())
        .flat_map(|(n, size)| vec![n; *size])
        .collect();
    assert_eq!(bytes_of(&job, 1), source);
    assert_eq!(times_of(&job, 1), [0, 40, 80, 120]);
    let sizes: Vec<usize> = of_track(&job, 1).iter().map(|b| b.bytes.len()).collect();
    assert_eq!(sizes, [320; 4]);
}

/// A QuickTime `text` track of a sample a cue, each of `samples` its bytes
/// and its length in ms
fn quicktime_text(samples: &[(Vec<u8>, u32)]) -> Mp4Track {
    let samples = (samples.iter()).map(|(bytes, lasts)| Mp4Sample::new(bytes, *lasts));
    let entry = sample_entry(b"text", &[0; 51], &[]);

    Mp4Track::new(1, b"text", entry, 1000, samples.collect())
}

/// A text sample of `text`: its length in 16 bits, then its bytes
fn text_sample(text: &[u8]) -> Vec<u8> {
    [&(text.len() as u16).to_be_bytes()[..], text].concat()
}

/// QuickTime text goes out as its UTF-8, byte for byte, but that each line
/// break ends its line with CR LF, as the timed text of `tx3g` goes out. A
/// lone CR breaks a line too. A backslash, the blanks ahead of a line and
/// a tab stay. A text behind a UTF-16 byte-order mark is turned to UTF-8.
/// A sample of no bytes and one of a text of no length make no cue, and
/// the next cue lies at its own time. A cue of no length lies at its time,
/// and lasts 0
#[test]
fn quicktime_text_keeps_its_characters_and_ends_its_lines_with_cr_lf() {
    let dir = tempfile::tempdir().unwrap();
    let utf16: Vec<u8> = [0xFE, 0xFF, 0, b'c', 0, b'a', 0, b'f', 0, 0xE9].to_vec();
    let samples = [
        (text_sample(b"one\r\ntwo\rthree\nfour"), 500),
        (Vec::new(), 100),
        (text_sample(b"C:\\new\\Nodes"), 400),
        (text_sample(b""), 100),
        (text_sample(b"  two ahead\tand a tab"), 400),
        (text_sample(&utf16), 300),
        (text_sample(b"no length"), 0),
        (text_sample(b"last"), 200),
    ];
    let input = written(
        dir.path(),
        "in.mov",
        &Mp4File::new(vec![quicktime_text(&samples)]).bytes(),
    );
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let cues: Vec<(u128, String)> = (blocks(&job).into_iter())
        .map(|b| (b.millis, String::from_utf8(b.bytes).unwrap()))
        .collect();
    let cue = |millis: u128, text: &str| (millis, text.to_owned());
    assert_eq!(
        cues,
        [
            cue(0, "one\r\ntwo\r\nthree\r\nfour"),
            cue(600, "C:\\new\\Nodes"),
            cue(1100, "  two ahead\tand a tab"),
            cue(1500, "café"),
            cue(1800, "no length"),
            cue(1800, "last"),
        ]
    );
    let lasts: Vec<Option<u128>> = blocks(&job).iter().map(|b| b.lasts).collect();
    assert_eq!(lasts[..4], [Some(500), Some(400), Some(400), Some(300)]);
    assert_eq!(lasts[4..], [Some(0), Some(200)]);
}

/// A QuickTime text in bytes that are no UTF-8, and no UTF-16 behind a
/// byte-order mark, fails the job by the track's name. QuickTime's own
/// default is the Macintosh script of the track's language, which
/// remuxkit does not read. A text that holds U+0000 fails the job by the
/// track's name too. UTF-16 without a byte-order mark holds U+0000. UTF-16
/// behind a byte-order mark that does not decode fails the job by the
/// track's name too
#[test]
fn quicktime_text_of_another_encoding_fails_the_job_by_the_tracks_name() {
    let dir = tempfile::tempdir().unwrap();
    let unread = [
        // "café" in Mac OS Roman
        &b"caf\x8E"[..],
        // "hi" in UTF-16 without a mark
        &[0, b'h', 0, b'i'],
        b"one\0two",
        // an odd count of bytes behind the mark
        &[0xFE, 0xFF, 0, b'h', 0],
    ];
    for text in unread {
        let samples = [(text_sample(b"plain"), 500), (text_sample(text), 500)];
        let input = written(
            dir.path(),
            "in.mov",
            &Mp4File::new(vec![quicktime_text(&samples)]).bytes(),
        );

        let failed = run(&job(input, &[1]));
        let named = |why: &str| why.starts_with("track 0 ");
        assert!(
            matches!(&failed, Err(MuxError::Failed(why)) if named(why)),
            "{text:?}: {failed:?}"
        );
    }
}

/// A UTF-8 byte-order mark ahead of a QuickTime text is left out of its
/// cue
#[test]
fn quicktime_texts_utf8_byte_order_mark_is_left_out_of_its_cue() {
    let dir = tempfile::tempdir().unwrap();
    let samples = [(text_sample(b"\xEF\xBB\xBFhello"), 500)];
    let input = written(
        dir.path(),
        "in.mov",
        &Mp4File::new(vec![quicktime_text(&samples)]).bytes(),
    );
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(frames_of(&job, 1), [b"hello".to_vec()]);
}

/// A fragment whose track has a second `trun` without a data offset. The
/// run's bytes follow the first run's (ISO/IEC 14496-12, 8.8.8). Every
/// packet is its sample, in order, at 40 ms a sample
#[test]
fn a_fragments_second_run_without_a_data_offset_follows_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut video = Mp4Track::new(
        1,
        b"vide",
        visual_entry(b"jpeg", 64, 48, &[]),
        1000,
        Vec::new(),
    );
    video.chunk_sizes = vec![1];
    let mut file = Mp4File::new(vec![video]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1])];
    let frames: Vec<Vec<u8>> = (0..6u8).map(|n| vec![n; 10 + usize::from(n)]).collect();
    // the default base is the `moof`. Each run states its samples'
    // durations and sizes, and the first also its data offset
    let tfhd = mp4_full_box(b"tfhd", 0, 0x2_0000, &1u32.to_be_bytes());
    let tfdt = mp4_full_box(b"tfdt", 1, 0, &0u64.to_be_bytes());
    let fields = |frames: &[Vec<u8>]| -> Vec<u8> {
        let each = frames.iter().flat_map(|frame| [40u32, frame.len() as u32]);
        each.flat_map(u32::to_be_bytes).collect()
    };
    let trun = |offset: Option<u32>, frames: &[Vec<u8>]| {
        let mut body = (frames.len() as u32).to_be_bytes().to_vec();
        if let Some(offset) = offset {
            body.extend(offset.to_be_bytes());
        }
        let flags = 0x100 | 0x200 | u32::from(offset.is_some());
        mp4_full_box(b"trun", 0, flags, &[body, fields(frames)].concat())
    };
    let moof = |offset: u32| {
        let traf = mp4_box(
            b"traf",
            &[
                tfhd.clone(),
                tfdt.clone(),
                trun(Some(offset), &frames[..3]),
                trun(None, &frames[3..]),
            ]
            .concat(),
        );
        let mfhd = mp4_full_box(b"mfhd", 0, 0, &1u32.to_be_bytes());
        mp4_box(b"moof", &[mfhd, traf].concat())
    };
    let moof_length = moof(0).len() as u32;
    let fragment = [moof(moof_length + 8), mp4_box(b"mdat", &frames.concat())].concat();
    let input = written(dir.path(), "in.mov", &[file.bytes(), fragment].concat());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let given: Vec<Vec<u8>> = of_track(&job, 1).into_iter().map(|b| b.bytes).collect();
    assert_eq!(given, frames);
    assert_eq!(times_of(&job, 1), [0, 40, 80, 120, 160, 200]);
}

/// An empty sample in a picture track makes no block. The frames after it
/// keep their times. Four frames shown at 40 to 160 ms, the third empty,
/// are moved 40 ms earlier, so that the first starts at 0
#[test]
fn an_empty_sample_of_a_picture_makes_no_block() {
    let dir = tempfile::tempdir().unwrap();
    let mut frames = mjpeg_frames(dir.path());
    frames.truncate(4);
    for (shown, frame) in (0..).zip(frames.iter_mut()) {
        frame.shown = shown;
    }
    frames[2].bytes.clear();
    let track = video_track(1, visual_entry(b"jpeg", 64, 48, &[]), &frames);
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let given: Vec<Vec<u8>> = of_track(&job, 1).into_iter().map(|b| b.bytes).collect();
    let held: Vec<Vec<u8>> = [0, 1, 3].map(|n| frames[n].bytes.clone()).to_vec();
    assert_eq!(given, held);
    assert_eq!(times_of(&job, 1), [0, 40, 120]);
}

/// A picture whose first sample is no sync sample goes out whole, from
/// its first sample. Its keyframes are the sync samples `stss` names
#[test]
fn a_picture_whose_first_sample_is_no_sync_sample_goes_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (_, encoded) = encoded_frames(dir.path(), "mjpeg", 6, &[]);
    let frames: Vec<Frame> = (0..)
        .zip(encoded)
        .map(|(n, frame)| Frame {
            shown: n,
            keyframe: n == 2 || n == 4,
            ..frame
        })
        .collect();
    let track = video_track(1, visual_entry(b"jpeg", 64, 48, &[]), &frames);
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let given = of_track(&job, 1);
    let bytes: Vec<Vec<u8>> = given.iter().map(|b| b.bytes.clone()).collect();
    let encoded: Vec<Vec<u8>> = frames.iter().map(|frame| frame.bytes.clone()).collect();
    assert_eq!(bytes, encoded);
    let keys: Vec<bool> = given.iter().map(|b| b.keyframe).collect();
    assert_eq!(keys, [false, false, true, false, true, false]);
}

/// A file cut inside its `mdat` keeps each track up to the cut, with the
/// reader's warning. Four MJPEG frames of 10 bytes after the `moov`: a cut
/// inside the third keeps two
#[test]
fn a_file_cut_inside_its_mdat_keeps_the_samples_ahead_of_the_cut() {
    let dir = tempfile::tempdir().unwrap();
    let samples = (0..4u8).map(|n| Mp4Sample::new(&[n; 10], 40));
    let video = Mp4Track::new(
        1,
        b"vide",
        visual_entry(b"jpeg", 64, 48, &[]),
        1000,
        samples.collect(),
    );
    let mut file = Mp4File::new(vec![video]);
    file.moov_first = true;
    let whole = file.bytes();
    // the `mdat` ends the file. Its last two samples are 20 bytes
    let cut = &whole[..whole.len() - 15];
    let job = job(written(dir.path(), "in.mov", cut), &[1]);

    assert_eq!(
        run(&job).unwrap(),
        ["the source ends inside a sample. Its tracks end there"]
    );
    let given: Vec<Vec<u8>> = of_track(&job, 1).into_iter().map(|b| b.bytes).collect();
    assert_eq!(given, [vec![0; 10], vec![1; 10]]);
}

/// The IDs of FlagInterlaced and FieldOrder (RFC 9559, 5.1.4.1.28.1 and
/// 5.1.4.1.28.2)
const FLAG_INTERLACED: u32 = 0x9A;
const FIELD_ORDER: u32 = 0x9D;

/// The JPEGs the bundle's encoder writes of the first `count` pictures of
/// the lavfi `source`
fn jpegs_of(dir: &Path, source: &str, count: usize) -> Vec<Vec<u8>> {
    let count = count.to_string();
    let source = ["-f", "lavfi", "-i", source];
    let encode = ["-frames:v", &count, "-c:v", "mjpeg", "-f", "matroska"];
    let path = ffmpeg_to_file(dir, "fields.mkv", &[&source[..], &encode].concat());
    let mut file = MatroskaFile::open(File::open(&path).unwrap()).unwrap();
    let mut jpegs = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        jpegs.push(packet.frames.iter().next().unwrap().to_vec());
    }

    jpegs
}

/// `pictures` MJPEG pictures of 64 by 48, each two JPEG fields of 64 by 24
/// that the bundle's encoder writes: a test picture, then a black one
fn pictures_of_two_fields(dir: &Path, pictures: usize) -> Vec<Frame> {
    let tests = jpegs_of(dir, "testsrc2=size=64x24:rate=25", pictures);
    let blacks = jpegs_of(dir, "color=c=black:size=64x24:rate=25", pictures);

    (0..)
        .zip(tests.iter().zip(&blacks))
        .map(|(shown, (test, black))| Frame {
            bytes: [&test[..], black].concat(),
            shown,
            keyframe: true,
        })
        .collect()
}

/// What the linked ffmpeg decodes of the picture of `file`, as an MD5
fn decoded_picture(file: &Path) -> String {
    let file = file.to_string_lossy();
    let args = ["-v", "error", "-i", &file, "-map", "0:v", "-f", "md5", "-"];
    let (md5, errors) = run_tool(&testing::ffmpeg(), &args);
    assert_eq!(errors, "", "{file}");

    md5
}

/// The FlagInterlaced and the FieldOrder of the Video master of `entry`
fn fields_stated(entry: &TrackEntry) -> (Option<u64>, Option<u64>) {
    (
        number_in(entry, id::VIDEO, FLAG_INTERLACED),
        number_in(entry, id::VIDEO, FIELD_ORDER),
    )
}

/// Runs with the linked ffmpeg. An MJPEG picture of two fields whose
/// order is in the `fiel` of its entry, of each of the four orders. The
/// output states FlagInterlaced 1 and the FieldOrder ffmpeg's copy of the
/// same file states. Its picture decodes as the source's does. ffmpeg's
/// MJPEG decoder puts the fields the other way where the order is bottom
/// first, so the decode of that order differs from the decode of top first
#[test]
fn an_mjpeg_picture_of_two_fields_keeps_the_order_of_its_fiel() {
    let dir = tempfile::tempdir().unwrap();
    let pictures = pictures_of_two_fields(dir.path(), 4);
    let mut decoded = Vec::new();
    for detail in [1, 6, 9, 14] {
        let fiel = mp4_box(b"fiel", &[2, detail]);
        let track = video_track(1, visual_entry(b"jpeg", 64, 48, &[fiel]), &pictures);
        let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
        let job = job(input.clone(), &[1]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let input_text = input.to_string_lossy();
        let copy = ["-i", &input_text, "-c", "copy", "-f", "matroska"];
        let by_ffmpeg = ffmpeg_to_file(dir.path(), "copy.mkv", &copy);
        let by_ffmpeg = MatroskaFile::open(File::open(&by_ffmpeg).unwrap()).unwrap();
        let ours = fields_stated(&entry_of(&job, 1));
        assert_eq!(ours, (Some(1), Some(detail.into())));
        assert_eq!(ours, fields_stated(&by_ffmpeg.tracks()[0]), "{detail}");

        let source = decoded_picture(&input);
        assert_eq!(decoded_picture(&job.output), source, "{detail}");
        decoded.push(source);
    }

    assert_ne!(decoded[1], decoded[0]);
}

/// A ProRes sample drops the size and `icpf` ahead of its frame where it
/// starts with them. A sample shorter than 8 bytes, and one of 8 bytes or
/// more without `icpf` in bytes 4 to 7, goes out whole, as mkvmerge writes
/// it (`p_prores.cpp:31`)
#[test]
fn a_prores_sample_drops_only_the_icpf_header_it_starts_with() {
    let dir = tempfile::tempdir().unwrap();
    let framed = [&16u32.to_be_bytes()[..], b"icpf", &[7; 8]].concat();
    let samples = [vec![1; 5], vec![2; 12], framed];
    let frames: Vec<Frame> = (0..)
        .zip(&samples)
        .map(|(shown, bytes)| Frame {
            bytes: bytes.clone(),
            shown,
            keyframe: true,
        })
        .collect();
    let track = video_track(1, visual_entry(b"apcn", 64, 48, &[]), &frames);
    let input = written(dir.path(), "in.mov", &Mp4File::new(vec![track]).bytes());
    let job = job(input, &[1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(frames_of(&job, 1), [vec![1; 5], vec![2; 12], vec![7; 8]]);
}
