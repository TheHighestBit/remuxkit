//! What the mux step makes of an MP4 source: its tracks merged by their
//! times, each timed by its edit list and moved as mkvmerge moves a file's
//! tracks, the encoder delay, and what an MP4 input gives the output's
//! head. What the MP4 reader makes of the boxes is its own tests'

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;

use mp4ameta::{Img, ImgFmt, Tag};
use muxkit::ebml::{children, read_uint};
use muxkit::{DocType, id};

use super::tests::{chapter_row, comments, film, output, run};
use super::{Mux, MuxError, MuxedChapters, MuxedTrack, Source, mux};
use crate::spec::{Edit, TrackSync};
use crate::testing::{
    self, Mp4Edit, Mp4File, Mp4Run, Mp4Sample, Mp4Track, dops, esds, hvcc, mp4_box, mp4_full_box,
    mp4_mvex, sound_entry, timed_text_entry, timed_text_sample, visual_entry, with_fragments,
};

/// The AudioSpecificConfig of AAC-LC in stereo at 48 kHz
const AAC_LC_48K_STEREO: [u8; 2] = [0x11, 0x90];

const TITLE: [u8; 4] = [0xA9, b'n', b'a', b'm'];
const COMMENT: [u8; 4] = [0xA9, b'c', b'm', b't'];
const ENCODER: [u8; 4] = [0xA9, b't', b'o', b'o'];

/// A video track keyed `track_id` of `frames` frames of 40 ms, named by
/// their place: `v0`, `v1` and so on. The first is a keyframe
fn video(track_id: u32, frames: u8) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);
    let samples = (0..frames).map(|n| {
        let mut sample = Mp4Sample::new(format!("v{n}").as_bytes(), 40);
        sample.sync = n == 0;
        sample
    });

    Mp4Track::new(track_id, b"vide", entry, 1000, samples.collect())
}

/// An AAC track keyed `track_id` of `frames` frames of 1024 samples at
/// 48 kHz, 21 1/3 ms each, named `a0`, `a1` and so on with `prefix` in
/// place of the `a`
fn audio(track_id: u32, frames: u8, prefix: char) -> Mp4Track {
    audio_lasting(track_id, prefix, &vec![1024; frames.into()])
}

/// `audio` with a frame for each of `durations`, which it lasts in samples
/// at 48 kHz
fn audio_lasting(track_id: u32, prefix: char, durations: &[u32]) -> Mp4Track {
    let entry = sound_entry(
        b"mp4a",
        0,
        2,
        16,
        48000,
        &[esds(0x40, Some(&AAC_LC_48K_STEREO))],
    );
    let samples = (durations.iter().enumerate())
        .map(|(n, lasts)| Mp4Sample::new(format!("{prefix}{n}").as_bytes(), *lasts));

    Mp4Track::new(track_id, b"soun", entry, 48000, samples.collect())
}

/// A kept track of the MP4 source at `source`: its track_ID, and the UID
/// the plan draws for it, as it draws one for a track of a file without
/// UIDs
fn kept_of(source: usize, track_id: u64, uid: u64) -> MuxedTrack {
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

/// The mux of `file`, written as `in.mp4` in `dir`, into `out.mkv`: its
/// tracks `tracks`, by their track_IDs, under the UIDs 1001 and up
fn job(dir: &Path, file: &[u8], tracks: &[u64]) -> Mux {
    let input = dir.join("in.mp4");
    std::fs::write(&input, file).unwrap();
    let kept = tracks.iter().zip(1001..);

    Mux {
        sources: vec![Source::Mp4(input)],
        output: dir.join("out.mkv"),
        webm: false,
        tracks: kept.map(|(id, uid)| kept_of(0, *id, uid)).collect(),
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// Each packet of the output in the file's order: its track's number
/// there, its time in microseconds and its frame as text
fn packets(job: &Mux) -> Vec<(u64, u128, String)> {
    let mut reader = output(job);
    let mut packets = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        let frame = packet.frames.iter().next().unwrap();
        let frame = String::from_utf8_lossy(frame).into_owned();
        packets.push((number, packet.time.as_micros(), frame));
    }

    packets
}

fn packet(number: u64, micros: u128, frame: &str) -> (u64, u128, String) {
    (number, micros, frame.to_owned())
}

/// The value of the child `id` of each entry of the output, as a number
fn of_entries(job: &Mux, id: u32) -> Vec<Option<u64>> {
    let reader = output(job);
    let entries = reader.tracks().iter();

    entries
        .map(|entry| entry.child(id).and_then(|data| read_uint(data).ok()))
        .collect()
}

/// An MP4 file holds each track's samples in chunks, and its tables say
/// when each sample plays. The output has the tracks' blocks in the order
/// of their times, as mkvmerge writes them, each frame's bytes as the file
/// holds them, under the entries the reader makes and the UIDs of the
/// plan. A file with a video track counts in milliseconds
/// (`src/merge/output_control.cpp:468-475`)
#[test]
fn the_tracks_of_an_mp4_go_out_in_the_order_of_their_times() {
    let dir = tempfile::tempdir().unwrap();
    let file = Mp4File::new(vec![video(1, 3), audio(2, 5, 'a')]);
    let job = job(dir.path(), &file.bytes(), &[1, 2]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    // 21 1/3 ms a frame of audio, on the millisecond nearest
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, "v0"),
            packet(2, 0, "a0"),
            packet(2, 21_000, "a1"),
            packet(1, 40_000, "v1"),
            packet(2, 43_000, "a2"),
            packet(2, 64_000, "a3"),
            packet(1, 80_000, "v2"),
            packet(2, 85_000, "a4"),
        ]
    );
    let written = output(&job);
    assert_eq!(written.doc_type(), DocType::Matroska);
    assert_eq!(written.info().timestamp_scale, 1_000_000);
    let codecs: Vec<String> = (written.tracks().iter())
        .map(|entry| String::from_utf8_lossy(entry.child(id::CODEC_ID).unwrap()).into_owned())
        .collect();
    assert_eq!(codecs, ["V_MPEGH/ISO/HEVC", "A_AAC"]);
    assert_eq!(of_entries(&job, id::TRACK_UID), [Some(1001), Some(1002)]);
    // neither codec has samples that its decoder leaves out
    assert_eq!(of_entries(&job, id::CODEC_DELAY), [None, None]);
    // a frame of each track lasts what its entry says: 40 ms of video, and
    // 1024 samples of audio at 48 kHz, in whole nanoseconds, as mkvmerge
    // gives audio of one frame length a DefaultDuration
    assert_eq!(
        of_entries(&job, id::DEFAULT_DURATION),
        [Some(40_000_000), Some(21_333_333)]
    );
    // the video's first frame alone is a keyframe, and every audio frame.
    // No block states how long it lasts: each lasts its track's
    // DefaultDuration
    let mut reader = output(&job);
    let mut keys = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        keys.push((number, packet.keyframe));
        assert!(!packet.keep_duration, "{number} at {:?}", packet.time);
    }
    let of_video: Vec<bool> = (keys.iter().filter(|(n, _)| *n == 1))
        .map(|(_, key)| *key)
        .collect();
    assert_eq!(of_video, [true, false, false]);
    assert!(keys.iter().filter(|(n, _)| *n == 2).all(|(_, key)| *key));

    // the audio alone, in the plan's order of two of its own
    let mut audio_alone = job.clone();
    audio_alone.tracks = vec![kept_of(0, 2, 1002)];
    assert_eq!(run(&audio_alone).unwrap(), Vec::<String>::new());
    assert_eq!(packets(&audio_alone).len(), 5);
}

/// A track plays where its edit list puts it: an empty edit starts it
/// late. The tracks a job keeps of a file are then moved together, so that
/// the earliest of them starts at 0, as mkvmerge moves the tracks it reads
/// (`r_qtmp4.cpp:363-406`). A track the job drops takes no part
#[test]
fn the_kept_tracks_of_an_mp4_are_moved_so_that_the_earliest_starts_at_0() {
    let dir = tempfile::tempdir().unwrap();
    // the video 100 ms into the film, the audio 600 ms
    let mut late_video = video(1, 2);
    late_video.edits = Some(vec![Mp4Edit::new(100, -1), Mp4Edit::new(80, 0)]);
    let mut later_audio = audio(2, 2, 'a');
    later_audio.edits = Some(vec![Mp4Edit::new(600, -1), Mp4Edit::new(43, 0)]);
    let file = Mp4File::new(vec![late_video, later_audio]).bytes();

    let both = job(dir.path(), &file, &[1, 2]);
    assert_eq!(run(&both).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&both),
        [
            packet(1, 0, "v0"),
            packet(1, 40_000, "v1"),
            packet(2, 500_000, "a0"),
            packet(2, 521_000, "a1"),
        ]
    );

    let audio_alone = job(dir.path(), &file, &[2]);
    assert_eq!(run(&audio_alone).unwrap(), Vec::<String>::new());
    let times: Vec<u128> = (packets(&audio_alone).iter())
        .map(|(_, micros, _)| *micros / 1000)
        .collect();
    assert_eq!(times, [0, 21]);
}

/// A `meta` of an `ilst` of `items`
fn meta(items: &[Vec<u8>]) -> Vec<u8> {
    mp4_full_box(b"meta", 0, 0, &mp4_box(b"ilst", &items.concat()))
}

/// An item of an `ilst`: a `data` of a type, a locale and `text`
fn item(kind: &[u8; 4], text: &str) -> Vec<u8> {
    let data = [&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();

    mp4_box(kind, &mp4_box(b"data", &data))
}

/// The `----` item of `iTunSMPB` that states an encoder delay of `samples`
fn encoder_delay(samples: u32) -> Vec<u8> {
    let part = |kind: &[u8; 4], text: &str| mp4_box(kind, &[&[0; 4], text.as_bytes()].concat());
    let text = format!(" 00000000 {samples:08X} 00000000 0000000000000000");
    let data = [&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();
    let parts = [
        part(b"mean", "com.apple.iTunes"),
        part(b"name", "iTunSMPB"),
        mp4_box(b"data", &data),
    ];

    mp4_box(b"----", &parts.concat())
}

/// mkvmerge moves the first audio track it reads of an MP4 earlier by the
/// encoder delay of `iTunSMPB`, in samples of the track's rate, and leaves
/// out what then lies before 0 (`r_qtmp4.cpp:409-415`). 2112 samples at
/// 48 kHz are 44 ms: the first three frames of 21 1/3 ms go, and the fourth
/// plays at 20 ms. A second audio track keeps its times.
///
/// A track whose edit list starts the media past its start leaves the
/// encoder's samples out itself, and takes no second move: the plan's
/// question 10
#[test]
fn the_encoder_delay_moves_the_first_audio_track_earlier() {
    let dir = tempfile::tempdir().unwrap();
    let delayed = |first: Mp4Track| {
        let mut file = Mp4File::new(vec![video(1, 3), first, audio(3, 6, 'b')]);
        file.movie_boxes = vec![mp4_box(b"udta", &meta(&[encoder_delay(2112)]))];
        file.bytes()
    };
    let of_track = |job: &Mux, number: u64| -> Vec<(u128, String)> {
        let of_track = packets(job).into_iter().filter(|(n, ..)| *n == number);
        of_track.map(|(_, micros, frame)| (micros, frame)).collect()
    };
    let at = |micros: u128, frame: &str| (micros, frame.to_owned());

    let job = job(dir.path(), &delayed(audio(2, 6, 'a')), &[1, 2, 3]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        of_track(&job, 2),
        [at(20_000, "a3"), at(41_000, "a4"), at(63_000, "a5")]
    );
    assert_eq!(
        of_track(&job, 3)[..3],
        [at(0, "b0"), at(21_000, "b1"), at(43_000, "b2")]
    );
    assert_eq!(of_track(&job, 3).len(), 6);
    assert_eq!(of_track(&job, 1).len(), 3);

    // the first audio track that is kept, where the file's first is dropped
    let mut second_alone = job.clone();
    second_alone.tracks = vec![kept_of(0, 1, 1001), kept_of(0, 3, 1003)];
    assert_eq!(run(&second_alone).unwrap(), Vec::<String>::new());
    assert_eq!(
        of_track(&second_alone, 2),
        [at(20_000, "b3"), at(41_000, "b4"), at(63_000, "b5")]
    );

    // mkvmerge moves the first audio track it reads of the file, in the
    // file's order, whatever place the job gives it in the output
    // [measured: v100, `--track-order 0:2,0:1` on a file of two AAC tracks]
    let mut second_first = job.clone();
    second_first.tracks = vec![
        kept_of(0, 3, 1003),
        kept_of(0, 2, 1002),
        kept_of(0, 1, 1001),
    ];
    assert_eq!(run(&second_first).unwrap(), Vec::<String>::new());
    assert_eq!(of_track(&second_first, 1)[0], at(0, "b0"));
    assert_eq!(of_track(&second_first, 2)[0], at(20_000, "a3"));

    // an edit that starts the media 2112 samples in: the frames ahead of
    // it play before the video, and the move puts the audio's first at 0
    let mut skipping = audio(2, 6, 'a');
    skipping.edits = Some(vec![Mp4Edit::new(100, 2112)]);
    let job = self::job(dir.path(), &delayed(skipping), &[1, 2]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let frames: Vec<String> = (of_track(&job, 2).into_iter())
        .map(|(_, frame)| frame)
        .collect();
    assert_eq!(frames, ["a0", "a1", "a2", "a3", "a4", "a5"]);

    // the same edit behind an empty one: the track as it is without a
    // delay in the file
    let late = |movie_boxes: Vec<Vec<u8>>| {
        let mut skipping = audio(2, 6, 'a');
        skipping.edits = Some(vec![Mp4Edit::new(100, -1), Mp4Edit::new(1000, 2112)]);
        let mut file = Mp4File::new(vec![video(1, 6), skipping]);
        file.movie_boxes = movie_boxes;
        let job = self::job(dir.path(), &file.bytes(), &[1, 2]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        of_track(&job, 2)
    };
    let without = late(Vec::new());
    assert!(!without.is_empty());
    let with = late(vec![mp4_box(b"udta", &meta(&[encoder_delay(2112)]))]);
    assert_eq!(with, without);
}

/// The value of the child `id` of the Audio master of the output's entry
/// at `place`, a float of 8 bytes
fn audio_float(job: &Mux, place: usize, id: u32) -> Option<f64> {
    let reader = output(job);
    let audio = children(reader.tracks()[place].child(id::AUDIO)?).unwrap();
    let field = audio.iter().find(|field| field.header.id == id)?;

    Some(f64::from_be_bytes(field.data.try_into().unwrap()))
}

/// mkvmerge counts the encoder delay at the rate of the track's
/// AudioSpecificConfig (`r_qtmp4.cpp:413, 3212`). With SBR that is the
/// core's rate, half of the rate the track's `mdhd` counts in. 2112
/// samples at 24 kHz are 88 ms: three frames of 42 2/3 ms go, and the
/// fourth plays at 40 ms. The entry states the core's rate, and the rate
/// SBR puts out beside it (`src/output/p_aac.cpp:70-79`)
#[test]
fn the_encoder_delay_of_sbr_counts_at_the_rate_of_the_core() {
    let dir = tempfile::tempdir().unwrap();
    // object type 5, 24 kHz, 2 channels, SBR to 48 kHz, over AAC-LC
    let config = [0x2B, 0x11, 0x88, 0x00];
    let entry = sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&config))]);
    let samples = (0..6).map(|n| Mp4Sample::new(format!("a{n}").as_bytes(), 2048));
    let sbr = Mp4Track::new(2, b"soun", entry, 48000, samples.collect());
    let mut file = Mp4File::new(vec![video(1, 3), sbr]);
    file.movie_boxes = vec![mp4_box(b"udta", &meta(&[encoder_delay(2112)]))];

    let job = job(dir.path(), &file.bytes(), &[1, 2]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let of_audio: Vec<(u128, String)> = (packets(&job).into_iter())
        .filter(|(number, ..)| *number == 2)
        .map(|(_, micros, frame)| (micros, frame))
        .collect();
    let at = |micros: u128, frame: &str| (micros, frame.to_owned());
    assert_eq!(
        of_audio,
        [at(40_000, "a3"), at(83_000, "a4"), at(125_000, "a5")]
    );
    assert_eq!(audio_float(&job, 1, id::SAMPLING_FREQUENCY), Some(24000.0));
    assert_eq!(
        audio_float(&job, 1, id::OUTPUT_SAMPLING_FREQUENCY),
        Some(48000.0)
    );
}

/// A DefaultDuration says how long each frame of a track lasts (RFC 9559,
/// 5.1.4.1.13). A track whose frames differ in length states none, and nor
/// does a track of one frame. A last frame that is shorter is what an
/// encoder leaves at a track's end
#[test]
fn a_track_whose_frames_differ_in_length_states_no_default_duration() {
    let dir = tempfile::tempdir().unwrap();
    let default_of = |durations: &[u32]| {
        let file = Mp4File::new(vec![audio_lasting(1, 'a', durations)]);
        let job = job(dir.path(), &file.bytes(), &[1]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        of_entries(&job, id::DEFAULT_DURATION)[0]
    };

    assert_eq!(default_of(&[1024, 1024, 1024, 500]), Some(21_333_333));
    assert_eq!(default_of(&[1024, 960, 1024, 960]), None);
    assert_eq!(default_of(&[500, 1024, 1024, 1024]), None);
    assert_eq!(default_of(&[1024]), None);
}

/// An MP4 file may hold PCM in chunks of any length. A chunk goes out in
/// blocks of 40 ms, as mkvmerge writes PCM (`src/output/p_pcm.cpp:41-42`),
/// each cut between two samples, with the bytes and the time of its place
/// in the chunk. The last block of a chunk takes what is left, which is
/// less than two blocks. A chunk shorter than two blocks is one
#[test]
fn a_chunk_of_pcm_goes_out_in_blocks_of_40_ms() {
    let dir = tempfile::tempdir().unwrap();
    // 16 bits in mono at 1000 samples a second: a sample a millisecond,
    // each of two bytes that hold its number
    let entry = sound_entry(b"sowt", 0, 1, 16, 1000, &[]);
    let samples = (0..320u16).map(|n| Mp4Sample::new(&[n as u8; 2], 1));
    let mut pcm = Mp4Track::new(2, b"soun", entry, 1000, samples.collect());
    pcm.constant_size = true;
    pcm.chunk_sizes = vec![250, 70];
    let file = Mp4File::new(vec![video(1, 2), pcm]);

    let job = job(dir.path(), &file.bytes(), &[1, 2]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let mut reader = output(&job);
    let mut blocks = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        if number == 2 {
            let frame = packet.frames.only().unwrap();
            let mut samples = frame.as_chunks::<2>().0.iter().zip(0u8..);
            assert!(samples.all(|(sample, n)| *sample == [frame[0].wrapping_add(n); 2]));
            blocks.push((packet.time.as_millis(), frame.len(), frame[0]));
        }
    }
    assert_eq!(
        blocks,
        [
            (0, 80, 0),
            (40, 80, 40),
            (80, 80, 80),
            (120, 80, 120),
            (160, 80, 160),
            (200, 100, 200),
            (250, 140, 250),
        ]
    );
    assert_eq!(of_entries(&job, id::DEFAULT_DURATION)[1], None);
}

/// A picture that `tkhd` turns stays turned. mkvmerge writes a turn as the
/// ProjectionPoseRoll of the entry's Projection and a flip as its
/// ProjectionPoseYaw, each a float of 4 bytes, and leaves out the one that
/// is 0 [measured: v100 on files that ffmpeg turned and flipped, whose
/// `tkhd` matrices these are]
#[test]
fn a_turned_picture_stays_turned() {
    const ONE: i32 = 0x1_0000;
    const W: i32 = 0x4000_0000;
    let dir = tempfile::tempdir().unwrap();
    let poses_of = |matrix: [i32; 9]| -> Option<Vec<(u32, f32)>> {
        let mut film = video(1, 2);
        film.matrix = matrix;
        let job = job(dir.path(), &Mp4File::new(vec![film]).bytes(), &[1]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        let written = output(&job);
        let video = children(written.tracks()[0].child(id::VIDEO).unwrap()).unwrap();
        let projection = video.iter().find(|f| f.header.id == id::PROJECTION)?;
        let poses = children(projection.data).unwrap();
        let degrees = |data: &[u8]| f32::from_be_bytes(data.try_into().unwrap());
        Some(
            (poses.iter())
                .map(|pose| (pose.header.id, degrees(pose.data)))
                .collect(),
        )
    };
    let roll = |degrees: f32| (id::PROJECTION_POSE_ROLL, degrees);
    let yaw = (id::PROJECTION_POSE_YAW, 180.0);

    // a, b, u, c, d, v, x, y, w
    let quarter = [0, -ONE, 0, ONE, 0, 0, 0, 0, W];
    assert_eq!(poses_of(quarter), Some(vec![roll(90.0)]));
    let half = [-ONE, 0, 0, 0, -ONE, 0, 0, 0, W];
    assert_eq!(poses_of(half), Some(vec![roll(180.0)]));
    let flipped = [-ONE, 0, 0, 0, ONE, 0, 0, 0, W];
    assert_eq!(poses_of(flipped), Some(vec![yaw]));
    let flipped_quarter = [0, -ONE, 0, -ONE, 0, 0, 0, 0, W];
    assert_eq!(poses_of(flipped_quarter), Some(vec![yaw, roll(-90.0)]));
    let upright = [ONE, 0, 0, 0, ONE, 0, 0, 0, W];
    assert_eq!(poses_of(upright), None);
}

/// An Opus decoder leaves out the samples its OpusHead counts as pre-skip.
/// The entry states them as its CodecDelay, which "MUST be subtracted from
/// each frame timestamp in order to get the timestamp that will be
/// actually played" (RFC 9559, 5.1.4.1.25), and 80 ms of SeekPreRoll, as
/// mkvmerge writes both (`src/output/p_opus.cpp:40-41`). 312 samples at
/// 48 kHz are 6.5 ms. A `.webm` output states them too
#[test]
fn an_opus_track_states_its_codec_delay_and_its_seek_pre_roll() {
    let dir = tempfile::tempdir().unwrap();
    let entry = sound_entry(b"Opus", 0, 2, 16, 48000, &[dops(2, 312, 48000)]);
    let samples = (0..4u8).map(|n| Mp4Sample::new(&[n; 8], 960)).collect();
    let track = Mp4Track::new(1, b"soun", entry, 48000, samples);
    let mut job = job(dir.path(), &Mp4File::new(vec![track]).bytes(), &[1]);

    for webm in [false, true] {
        job.webm = webm;
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        assert_eq!(of_entries(&job, id::CODEC_DELAY), [Some(6_500_000)]);
        assert_eq!(of_entries(&job, id::SEEK_PRE_ROLL), [Some(80_000_000)]);
    }
}

/// Language holds a code of ISO 639-2 in its bibliographic form, and
/// LanguageBCP47 "the language of the track, in the form defined in
/// [RFC5646]" (RFC 9559, 5.1.4.1.19 and 5.1.4.1.20). An `mdhd` holds three
/// letters of ISO 639-2, which may be the terminologic form. A track
/// whose `mdhd` names no language is of an undetermined one
#[test]
fn an_entrys_language_is_in_each_elements_own_form() {
    let dir = tempfile::tempdir().unwrap();
    // three letters, each less 0x60, in 5 bits each
    let packed = |code: &[u8; 3]| {
        let letters = code.iter().map(|letter| u16::from(letter - 0x60));
        letters.fold(0, |packed, letter| packed << 5 | letter)
    };
    let forms_of = |language: u16| {
        let mut track = audio(1, 2, 'a');
        track.language = language;
        let job = job(dir.path(), &Mp4File::new(vec![track]).bytes(), &[1]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        let written = output(&job);
        let text = |id: u32| {
            let value = written.tracks()[0].child(id).unwrap();
            String::from_utf8_lossy(value).into_owned()
        };
        (text(id::LANGUAGE), text(id::LANGUAGE_BCP47))
    };
    let forms = |legacy: &str, tag: &str| (legacy.to_owned(), tag.to_owned());

    assert_eq!(forms_of(packed(b"eng")), forms("eng", "en"));
    assert_eq!(forms_of(packed(b"deu")), forms("ger", "de"));
    assert_eq!(forms_of(packed(b"ger")), forms("ger", "de"));
    // Macintosh's code for English, which is no ISO 639-2 code
    assert_eq!(forms_of(0), forms("und", "und"));
}

/// The name, the start in milliseconds and the UID of each chapter of the
/// output
fn chapters(job: &Mux) -> Vec<(String, u64, u64)> {
    let reader = output(job);
    let Some(chapters) = reader.chapters() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for edition in children(chapters.data()).unwrap() {
        for atom in children(edition.data).unwrap() {
            let fields = children(atom.data).unwrap();
            let of = |id: u32| fields.iter().find(|field| field.header.id == id);
            let uint = |id: u32| read_uint(of(id).unwrap().data).unwrap();
            let display = children(of(id::CHAPTER_DISPLAY).unwrap().data).unwrap();
            let name = display.iter().find(|f| f.header.id == id::CHAP_STRING);
            let name = String::from_utf8_lossy(name.unwrap().data).into_owned();
            found.push((
                name,
                uint(id::CHAPTER_TIME_START) / 1_000_000,
                uint(id::CHAPTER_UID),
            ));
        }
    }

    found
}

/// A Tag of the output: its TargetTypeValue, its TargetType, and the name
/// and the value of each of its SimpleTags
#[derive(Debug, PartialEq)]
struct FileTag {
    level: Option<u64>,
    kind: String,
    simple: Vec<(String, String)>,
}

/// Each Tag of the output that names no track
fn file_tags(job: &Mux) -> Vec<FileTag> {
    let reader = output(job);
    let Some(tags) = reader.tags() else {
        return Vec::new();
    };
    let text = |data: &[u8]| String::from_utf8_lossy(data).into_owned();
    let mut found = Vec::new();
    for tag in children(tags.data()).unwrap() {
        let fields = children(tag.data).unwrap();
        let targets = fields.iter().find(|f| f.header.id == id::TARGETS);
        let targets = targets.map_or(Vec::new(), |targets| children(targets.data).unwrap());
        let target = |id: u32| targets.iter().find(|f| f.header.id == id);
        if target(id::TAG_TRACK_UID).is_some() {
            continue;
        }

        let simple = fields.iter().filter(|f| f.header.id == id::SIMPLE_TAG);
        let simple = simple.map(|simple| {
            let parts = children(simple.data).unwrap();
            let part = |id: u32| parts.iter().find(|f| f.header.id == id).unwrap().data;
            (text(part(id::TAG_NAME)), text(part(id::TAG_STRING)))
        });
        found.push(FileTag {
            level: target(id::TARGET_TYPE_VALUE).map(|level| read_uint(level.data).unwrap()),
            kind: target(id::TARGET_TYPE).map_or(String::new(), |kind| text(kind.data)),
            simple: simple.collect(),
        });
    }

    found
}

/// mkvmerge writes the `©cmt` and the `©too` of an MP4 file's `ilst` as
/// the COMMENT and the ENCODER of one Tag of the whole film, at level 50,
/// `MOVIE` (`r_qtmp4.cpp:2180-2196`). One that holds no text is left out,
/// and a file with neither has no such Tag
#[test]
fn the_comment_and_the_encoder_of_an_mp4_are_tags_of_the_film() {
    let dir = tempfile::tempdir().unwrap();
    let tags_with = |items: &[Vec<u8>]| {
        let mut file = Mp4File::new(vec![video(1, 2)]);
        file.movie_boxes = vec![mp4_box(b"udta", &meta(items))];
        let job = job(dir.path(), &file.bytes(), &[1]);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        file_tags(&job)
    };
    let of_film = |simple: &[(&str, &str)]| {
        let simple = simple
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()));
        vec![FileTag {
            level: Some(50),
            kind: "MOVIE".to_owned(),
            simple: simple.collect(),
        }]
    };

    let both = [
        item(&COMMENT, "from a disc"),
        item(&ENCODER, "an encoder 1.0"),
    ];
    let expected = [("COMMENT", "from a disc"), ("ENCODER", "an encoder 1.0")];
    assert_eq!(tags_with(&both), of_film(&expected));
    let blank_comment = [item(&COMMENT, "  "), item(&ENCODER, "an encoder 1.0")];
    assert_eq!(tags_with(&blank_comment), of_film(&expected[1..]));
    assert_eq!(tags_with(&[item(&TITLE, "A film")]), []);
}

/// The ChapLanguage and the ChapLanguageBCP47 of each chapter's name in the
/// output
fn chapter_languages(job: &Mux) -> Vec<(String, String)> {
    let reader = output(job);
    let chapters = reader.chapters().unwrap();
    let text = |data: &[u8]| String::from_utf8_lossy(data).into_owned();
    let mut found = Vec::new();
    for edition in children(chapters.data()).unwrap() {
        for atom in children(edition.data).unwrap() {
            let fields = children(atom.data).unwrap();
            let displays = fields.iter().filter(|f| f.header.id == id::CHAPTER_DISPLAY);
            for display in displays {
                let parts = children(display.data).unwrap();
                let part = |id: u32| parts.iter().find(|f| f.header.id == id).unwrap().data;
                found.push((
                    text(part(id::CHAP_LANGUAGE)),
                    text(part(id::CHAP_LANGUAGE_BCP47)),
                ));
            }
        }
    }

    found
}

/// An MP4 input gives the output what mkvmerge takes of it for the whole
/// file: its title from `©nam`, its chapters, and a tag of the file with
/// the comment of `©cmt` (`r_qtmp4.cpp:974-978, 1007-1037, 2180-2196`). A
/// chapter has a UID of its own, which is not 0 (RFC 9559, 5.1.7.1.4.1).
/// Nothing in an MP4 file says what language its chapters are named in,
/// so each name is of an undetermined one, in both forms.
/// A track has its name from the `trak`'s `udta/name`, and is disabled
/// where `tkhd` does not mark it enabled (`r_qtmp4.cpp:984-999, 1674`)
#[test]
fn an_mp4_input_gives_the_output_its_title_its_chapters_and_its_comment() {
    let dir = tempfile::tempdir().unwrap();
    let mut list = vec![0, 0, 0, 0, 2];
    for (ticks, name) in [(0u64, "Opening"), (20_000_000, "The film")] {
        list.extend(ticks.to_be_bytes());
        list.push(name.len() as u8);
        list.extend_from_slice(name.as_bytes());
    }
    let items = [item(&TITLE, "A film"), item(&COMMENT, "from a disc")];
    let udta = [mp4_full_box(b"chpl", 1, 0, &list), meta(&items)].concat();
    let mut named = audio(2, 2, 'a');
    named.name = Some(b" Commentary ".to_vec());
    // in the movie and in the preview, and not enabled
    named.flags = 0x6;
    let mut file = Mp4File::new(vec![video(1, 2), named]);
    file.movie_boxes = vec![mp4_box(b"udta", &udta)];

    let mut job = job(dir.path(), &file.bytes(), &[1, 2]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let written = output(&job);
    assert_eq!(written.info().title.as_deref(), Some("A film"));
    let listed = chapters(&job);
    let named: Vec<(&str, u64)> = (listed.iter())
        .map(|(name, millis, _)| (name.as_str(), *millis))
        .collect();
    assert_eq!(named, [("Opening", 0), ("The film", 2000)]);
    assert!(listed[0].2 != 0 && listed[1].2 != 0 && listed[0].2 != listed[1].2);
    let languages = chapter_languages(&job);
    assert_eq!(languages, vec![("und".to_owned(), "und".to_owned()); 2]);
    assert_eq!(comments(&job), ["from a disc"]);
    let names: Vec<Option<String>> = (written.tracks().iter())
        .map(|entry| {
            let name = entry.child(id::NAME)?;
            Some(String::from_utf8_lossy(name).into_owned())
        })
        .collect();
    assert_eq!(names, [None, Some("Commentary".to_owned())]);
    assert_eq!(of_entries(&job, id::FLAG_ENABLED), [None, Some(0)]);

    // the plan's edits stand over the file's own
    job.title = Edit::Set("Another".to_owned());
    job.chapters = MuxedChapters::Drop;
    job.tracks[1].entry.name = Edit::Clear;
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let written = output(&job);
    assert_eq!(written.info().title.as_deref(), Some("Another"));
    assert_eq!(chapters(&job), []);
    assert!(written.tracks()[1].child(id::NAME).is_none());

    // a list is written in place of the file's chapters. They have no UID
    // for a row to name
    job.chapters = MuxedChapters::List(vec![
        chapter_row(None, 2500, "Late"),
        chapter_row(None, 0, "Opening"),
    ]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let listed = chapters(&job);
    let named: Vec<(&str, u64)> = (listed.iter())
        .map(|(name, millis, _)| (name.as_str(), *millis))
        .collect();
    assert_eq!(named, [("Opening", 0), ("Late", 2500)]);
    let languages = chapter_languages(&job);
    assert_eq!(languages, vec![("und".to_owned(), "und".to_owned()); 2]);
}

/// The covers of an MP4 input are its attachments, each by its place among
/// them from 1, under the name mkvmerge gives a cover of its format. The
/// job keeps the ones it names
#[test]
fn a_kept_cover_of_an_mp4_input_is_attached() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &Mp4File::new(vec![video(1, 2)]).bytes(), &[1]);
    let mut tag = Tag::read_from_path(job.input()).unwrap();
    tag.add_artwork(Img::new(ImgFmt::Png, b"a png".to_vec()));
    tag.add_artwork(Img::new(ImgFmt::Jpeg, b"a jpeg".to_vec()));
    tag.write_to_path(job.input()).unwrap();

    job.kept_attachments = vec![2];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let mut reader = output(&job);
    let files = reader.attachments().to_vec();
    let named: Vec<(Option<&str>, Option<&str>)> = (files.iter())
        .map(|file| (file.name.as_deref(), file.media_type.as_deref()))
        .collect();
    assert_eq!(named, [(Some("cover.jpg"), Some("image/jpeg"))]);
    let mut data = Vec::new();
    reader.copy_attachment(&files[0], &mut data).unwrap();
    assert_eq!(data, b"a jpeg");
    assert_eq!(packets(&job).len(), 2);

    job.kept_attachments = Vec::new();
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(output(&job).attachments().len(), 0);
}

/// A `tx3g` sample holds a cue's text and its style. The output's block
/// holds the text as SRT marks it, and says how long the cue shows, as a
/// subtitle's block has to. A sample of no text ends the cue before it and
/// is no block. A shift moves the track among the others
#[test]
fn the_cues_of_a_timed_text_track_keep_their_times_and_say_how_long_they_show() {
    let dir = tempfile::tempdir().unwrap();
    let cues = [
        (timed_text_sample("", &[]), 500),
        (timed_text_sample("One", &[(0, 3)]), 400),
        (timed_text_sample("", &[]), 100),
        (timed_text_sample("Two", &[]), 500),
    ];
    let samples = cues.iter().map(|(cue, lasts)| Mp4Sample::new(cue, *lasts));
    let text = Mp4Track::new(2, b"sbtl", timed_text_entry(), 1000, samples.collect());
    let file = Mp4File::new(vec![video(1, 2), text]).bytes();
    let cues_of = |job: &Mux| -> Vec<(u128, Option<u128>, String)> {
        let mut reader = output(job);
        let mut cues = Vec::new();
        while let Some((number, packet)) = reader.next_packet().unwrap() {
            if number == 2 {
                let text = String::from_utf8_lossy(packet.frames.only().unwrap()).into_owned();
                let lasts = packet.duration.map(|lasts| lasts.as_millis());
                cues.push((packet.time.as_millis(), lasts, text));
            }
        }
        cues
    };
    let cue = |at: u128, lasts: u128, text: &str| (at, Some(lasts), text.to_owned());

    let mut job = job(dir.path(), &file, &[1, 2]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        cues_of(&job),
        [cue(500, 400, "<i>One</i>"), cue(1000, 500, "Two")]
    );

    job.tracks[1].sync = Some(TrackSync {
        shift_ms: -300,
        stretch: None,
    });
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        cues_of(&job),
        [cue(200, 400, "<i>One</i>"), cue(700, 500, "Two")]
    );
}

/// An MP4 extra gives its kept tracks, placed by their times among the
/// input's, and nothing else: its title and its chapters stay behind. The
/// output counts in the ticks of its Matroska input. An MP4 input takes
/// the tracks of a Matroska extra the same way
#[test]
fn an_mp4_and_a_matroska_file_give_one_output_their_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let mut dub = Mp4File::new(vec![audio(1, 3, 'd')]);
    // one chapter at 0, named `Dubbed`
    let list = [&[0, 0, 0, 0, 1][..], &[0; 8], &[6], b"Dubbed"].concat();
    let udta = [
        mp4_full_box(b"chpl", 1, 0, &list),
        meta(&[item(&TITLE, "A dub")]),
    ];
    dub.movie_boxes = vec![mp4_box(b"udta", &udta.concat())];
    let extra = dir.path().join("dub.m4a");
    std::fs::write(&extra, dub.bytes()).unwrap();

    // the film of the Matroska tests: video at 0 and 40, audio at 0
    let mut job = super::tests::job(dir.path(), &film(Vec::new()));
    job.sources.push(Source::Mp4(extra.clone()));
    job.tracks = vec![
        super::tests::kept(1, 101),
        MuxedTrack {
            label: "A0".to_owned(),
            ..kept_of(1, 1, 1001)
        },
    ];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let placed: Vec<(u64, u128)> = (packets(&job).iter())
        .map(|(number, micros, _)| (*number, *micros / 1000))
        .collect();
    assert_eq!(placed, [(1, 0), (2, 0), (2, 21), (1, 40), (2, 43)]);
    assert_eq!(output(&job).info().title.as_deref(), Some("A film"));
    // the film's one chapter, which has no name
    let written = output(&job);
    let atoms = children(written.chapters().unwrap().data()).unwrap();
    let atoms = children(atoms[0].data).unwrap();
    assert_eq!(atoms.len(), 1);
    let named = children(atoms[0].data).unwrap();
    assert!(
        named
            .iter()
            .all(|field| field.header.id != id::CHAPTER_DISPLAY)
    );

    // the MP4 as the input, and the Matroska film's video as the extra's
    let matroska = dir.path().join("in.mkv");
    let mut job = self::job(dir.path(), &dub.bytes(), &[1]);
    job.sources.push(Source::Matroska(matroska));
    job.tracks.push(MuxedTrack {
        source: 1,
        label: "A0".to_owned(),
        ..super::tests::kept(1, 101)
    });
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let placed: Vec<(u64, u128)> = (packets(&job).iter())
        .map(|(number, micros, _)| (*number, *micros / 1000))
        .collect();
    assert_eq!(placed, [(1, 0), (2, 0), (1, 21), (2, 40), (1, 43)]);
    assert_eq!(output(&job).info().title.as_deref(), Some("A dub"));
    let names: Vec<String> = (chapters(&job).into_iter())
        .map(|(name, ..)| name)
        .collect();
    assert_eq!(names, ["Dubbed"]);

    // the input gives the output its title and its chapters whether a
    // track of it is kept or not, as a Matroska input does
    job.tracks.remove(0);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(output(&job).info().title.as_deref(), Some("A dub"));
    assert_eq!(chapters(&job).len(), 1);
}

/// A file that ends inside a sample ends that track there, with one
/// warning, and the output holds every whole sample ahead of it, as it
/// holds every whole block of a Matroska file that is cut short. A track
/// the file no longer has fails the mux by the job's label for it
#[test]
fn a_cut_short_mp4_ends_its_tracks_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let mut file = Mp4File::new(vec![video(1, 3), audio(2, 3, 'a')]);
    file.moov_first = true;
    let whole = file.bytes();
    // inside the last sample of the file, which is the audio's
    let cut = &whole[..whole.len() - 1];

    let job = job(dir.path(), cut, &[1, 2]);
    assert_eq!(
        run(&job).unwrap(),
        ["the source ends inside a sample. Its tracks end there"]
    );
    let frames: Vec<String> = (packets(&job).into_iter())
        .map(|(_, _, frame)| frame)
        .collect();
    assert_eq!(frames, ["v0", "a0", "a1", "v1", "v2"]);

    let gone = self::job(dir.path(), &whole, &[1, 7]);
    let Err(MuxError::Failed(why)) = run(&gone) else {
        panic!("the file has no track 7");
    };
    assert_eq!(why, "the source no longer has track 6");
}

/// A file of `video(1, 0)` and `audio(2, 0, 'a')`, neither with a sample
/// of its own, followed by `fragments`
fn fragmented(fragments: &[Vec<Mp4Run>]) -> Vec<u8> {
    let mut file = Mp4File::new(vec![video(1, 0), audio(2, 0, 'a')]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1, 2])];

    with_fragments(&file.bytes(), fragments)
}

/// A run of `count` samples of track 1, the video, or of track 2, the
/// audio, named as `video` and `audio` name theirs from `first`. It states
/// `decode_time` as its fragment's `tfdt`
fn fragment_run(track_id: u32, first: u8, count: u8, decode_time: Option<u64>) -> Mp4Run {
    let numbers = first..first + count;
    let samples = numbers.map(|n| match track_id {
        1 => {
            let mut sample = Mp4Sample::new(format!("v{n}").as_bytes(), 40);
            sample.sync = n == first;
            sample
        }
        _ => Mp4Sample::new(format!("a{n}").as_bytes(), 1024),
    });

    Mp4Run {
        track_id,
        decode_time,
        samples: samples.collect(),
    }
}

/// A fragmented file holds its samples in fragments, each with a table of
/// its own. The output has every track's samples in the order of their
/// times, as it has a flat file's. A fragment decodes at the time it
/// states (ISO/IEC 14496-12, 8.8.12): tracks that start apart stay apart,
/// which mkvmerge does not keep, and the earliest starts at 0
#[test]
fn the_fragments_of_an_mp4_go_out_in_the_order_of_their_times() {
    let dir = tempfile::tempdir().unwrap();
    let file = fragmented(&[
        vec![fragment_run(1, 0, 2, None), fragment_run(2, 0, 2, None)],
        vec![fragment_run(1, 2, 1, None), fragment_run(2, 2, 2, None)],
    ]);
    let job = job(dir.path(), &file, &[1, 2]);
    assert_eq!(super::tests::run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, "v0"),
            packet(2, 0, "a0"),
            packet(2, 21_000, "a1"),
            packet(1, 40_000, "v1"),
            packet(2, 43_000, "a2"),
            packet(2, 64_000, "a3"),
            packet(1, 80_000, "v2"),
        ]
    );
    let mut reader = output(&job);
    let mut keys = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        keys.extend((number == 1).then_some(packet.keyframe));
    }
    assert_eq!(keys, [true, false, true]);

    // the video ten and a half seconds in, the audio ten, in ticks of
    // 1000 and of 48000 a second. A second fragment of video after a gap
    let apart = fragmented(&[
        vec![
            fragment_run(1, 0, 2, Some(10_500)),
            fragment_run(2, 0, 2, Some(480_000)),
        ],
        vec![fragment_run(1, 2, 1, Some(10_700))],
    ]);
    let job = self::job(dir.path(), &apart, &[1, 2]);
    assert_eq!(super::tests::run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(2, 0, "a0"),
            packet(2, 21_000, "a1"),
            packet(1, 500_000, "v0"),
            packet(1, 540_000, "v1"),
            packet(1, 700_000, "v2"),
        ]
    );
}

/// A recorder writes fragments so that a file it did not finish still
/// plays. A file that ends inside a `moof` gives the fragments before it,
/// with one warning
#[test]
fn an_mp4_that_ends_inside_a_fragment_gives_the_fragments_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = fragmented(&[vec![
        fragment_run(1, 0, 2, None),
        fragment_run(2, 0, 2, None),
    ]]);
    let both = fragmented(&[
        vec![fragment_run(1, 0, 2, None), fragment_run(2, 0, 2, None)],
        vec![fragment_run(1, 2, 2, None)],
    ]);
    // inside the second `moof`
    let cut = &both[..first.len() + 20];

    let job = job(dir.path(), cut, &[1, 2]);
    assert_eq!(
        super::tests::run(&job).unwrap(),
        ["the source ends inside a fragment. Its tracks end with the fragment before it"]
    );
    let frames: Vec<String> = (packets(&job).into_iter())
        .map(|(_, _, frame)| frame)
        .collect();
    assert_eq!(frames, ["v0", "a0", "a1", "v1"]);
}

/// A mux of an MP4 hears a cancel at its reads, and tells its progress as
/// its tracks are read, to the end
#[test]
fn a_mux_of_an_mp4_can_be_cancelled_and_tells_its_progress() {
    let dir = tempfile::tempdir().unwrap();
    let file = Mp4File::new(vec![video(1, 3), audio(2, 3, 'a')]);
    let job = job(dir.path(), &file.bytes(), &[1, 2]);

    let cancel = AtomicBool::new(false);
    let mut told = Vec::new();
    mux(
        &job,
        &testing::ffmpeg(),
        &mut |share| told.push(share),
        &cancel,
    )
    .unwrap();
    assert_eq!(told.last(), Some(&1.0));
    assert!(told.is_sorted(), "{told:?}");
    let under_way = told.iter().any(|share| *share > 0.0 && *share < 1.0);
    assert!(under_way, "{told:?}");

    cancel.store(true, Relaxed);
    let cancelled = mux(&job, &testing::ffmpeg(), &mut |_| {}, &cancel);
    assert!(
        matches!(cancelled, Err(MuxError::Cancelled)),
        "{cancelled:?}"
    );
}
