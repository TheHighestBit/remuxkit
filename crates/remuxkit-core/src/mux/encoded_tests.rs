//! A track that ffmpeg encodes as the mux feeds it. Each test builds its
//! job by hand. What the output holds of an encode is held against the
//! same ffmpeg's own encode of the same track, read from its file. The
//! tests of the merge's wait for an encode (`encoded_wait_tests`) and of
//! the read of an encode's stream (`encoded_read_tests`) share the
//! fixtures here

use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use muxkit::{EntryEdits, MatroskaFile, TrackEntry, id};

use super::encode::Encoding;
use super::tests::{self, compressed};
use super::{Mux, MuxError, MuxedTrack, Source, mux};
use crate::backends::ffmpeg::fed_encode::{EncodeRun, StepCoders};
use crate::backends::ffmpeg::{
    EncodeInput, EncodeOutput, EncodedTrack, HardwareDecoder, StepDecoder, encode_args,
};
use crate::dovi::{
    Carry, SplicedGpuStreamPatch, StreamFormat, block_times, extract_metadata, plain_carry,
    write_real_source,
};
use crate::gpu_stream::tests::P3_1000_PATCH;
use crate::job::{JobEvent, JobOutcome};
use crate::local;
use crate::probe::{MediaInfo, TrackKind};
use crate::spec::{
    AudioCodec, AudioEncode, Edit, Preset, TrackSync, VideoCodec, VideoEncode, VideoEncoder,
    X265Preset,
};
use crate::testing::{self, Element, cluster, ffmpeg_to_file, matroska, run_tool, simple_block};

/// The TrackUIDs the tests' outputs give their tracks
pub(super) const KEPT_UID: u64 = 0x5A11;
pub(super) const ENCODED_UID: u64 = 0xE4C0;

/// A source of `picture_secs` of a 64x64 test picture at 25 frames a
/// second, MPEG-4 Part 2 with a keyframe every 12 frames, and
/// `sound_secs` of a mono AC-3 tone at 44.1 kHz. The picture starts at
/// `picture_from` seconds. Track 1 is the picture and track 2 the sound
pub(super) fn picture_and_sound(
    dir: &Path,
    picture_secs: u32,
    sound_secs: u32,
    picture_from: u32,
) -> PathBuf {
    let picture = format!("testsrc=size=64x64:rate=25:duration={picture_secs}");
    let sound = format!("sine=frequency=440:sample_rate=44100:duration={sound_secs}");
    let from = picture_from.to_string();
    let args = [
        "-itsoffset",
        &from,
        "-f",
        "lavfi",
        "-i",
        &picture,
        "-f",
        "lavfi",
        "-i",
        &sound,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c:v",
        "mpeg4",
        "-q:v",
        "5",
        "-g",
        "12",
        "-c:a",
        "ac3",
        "-b:a",
        "192k",
        "-f",
        "matroska",
    ];

    ffmpeg_to_file(dir, "in.mkv", &args)
}

/// A source of two mono AC-3 tones of `secs` seconds at 44.1 kHz, as
/// tracks 1 and 2
pub(super) fn two_tones(dir: &Path, secs: u32) -> PathBuf {
    let tone = |hz: u32| format!("sine=frequency={hz}:sample_rate=44100:duration={secs}");
    let (low, high) = (tone(440), tone(880));
    let args = [
        "-f", "lavfi", "-i", &low, "-f", "lavfi", "-i", &high, "-map", "0", "-map", "1", "-c:a",
        "ac3", "-b:a", "192k", "-f", "matroska",
    ];

    ffmpeg_to_file(dir, "in.mkv", &args)
}

/// The run of an ffmpeg fed stream `id` of `probe`, a sound, that encodes
/// it to `codec` and writes it on its stdout
pub(super) fn sound_run(probe: &MediaInfo, id: u64, codec: AudioCodec) -> EncodeRun {
    let made = EncodedTrack::Audio {
        stream: 0,
        encode: AudioEncode {
            codec,
            bitrate_kbps: None,
            downmix: None,
        },
        source: probe.audio(id).unwrap(),
    };
    let args = encode_args(
        &EncodeInput::Feed,
        &[EncodeOutput::Stdout { tracks: vec![made] }],
    );

    EncodeRun {
        label: format!("audio #{id}"),
        kind: TrackKind::Audio,
        args,
        log_tracks: Vec::new(),
        rewrap: None,
        encoder: None,
        decoded: None,
    }
}

/// An x265 encode with the `ultrafast` preset
pub(super) fn ultrafast() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        quality: 30,
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    }
}

/// The run of an ffmpeg fed stream `id` of `probe`, a picture, that
/// encodes it by `encode` and writes it on its stdout
pub(super) fn picture_run(probe: &MediaInfo, id: u64, encode: VideoEncode) -> EncodeRun {
    let made = EncodedTrack::Video {
        stream: 0,
        encode,
        source: probe.video(id).unwrap(),
        written_hdr10: None,
        first_frame_shift_nanos: 0,
    };
    let (encoder, decoded) = (made.video_encoder(), made.decoded_stream());
    let args = encode_args(
        &EncodeInput::Feed,
        &[EncodeOutput::Stdout { tracks: vec![made] }],
    );

    EncodeRun {
        label: format!("video #{id}"),
        kind: TrackKind::Video,
        args,
        log_tracks: Vec::new(),
        rewrap: None,
        encoder,
        decoded,
    }
}

/// The encode of track `fed_number` of `fed_path`, the source at
/// `fed_source`, by `run`
pub(super) fn encoding(
    fed_source: usize,
    fed_number: u64,
    fed_path: &Path,
    run: EncodeRun,
) -> Source {
    Source::Encoded(Box::new(Encoding {
        fed_source,
        fed_number,
        fed_path: fed_path.to_owned(),
        derived: Vec::new(),
        carry: None,
        gpu_stream_patch: None,
        ivf_rate: None,
        shown_aspect: None,
        read_alone: None,
        run,
    }))
}

/// Track `number` of `source`, as the output keeps it, under `uid`
pub(super) fn track(source: usize, number: u64, label: &str, uid: u64) -> MuxedTrack {
    MuxedTrack {
        source,
        number,
        label: label.to_owned(),
        uid,
        named: None,
        entry: EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
        conversion: None,
    }
}

/// The job that writes `tracks` of `sources` into `out.mkv` of `dir`
pub(super) fn job(dir: &Path, sources: Vec<Source>, tracks: Vec<MuxedTrack>) -> Mux {
    Mux {
        sources,
        output: dir.join("out.mkv"),
        webm: false,
        tracks,
        title: Edit::Keep,
        keep_chapters: true,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

pub(super) fn run(job: &Mux) -> Result<Vec<String>, MuxError> {
    mux(
        job,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
}

/// ffmpeg's own encode by `run` of stream `stream` of `source` into `out`:
/// the run's arguments, with the file read in place of the feed and
/// written in place of stdout. ffmpeg logs at the level of a fed encode's,
/// which x265 writes into the stream
pub(super) fn own_encode(run: &EncodeRun, source: &Path, stream: usize, out: &Path) {
    let mut args: Vec<String> = (run.args.iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut mapped = false;
    for at in 0..args.len() {
        match args[at].as_str() {
            "pipe:0" => args[at] = source.to_string_lossy().into_owned(),
            "pipe:1" => args[at] = out.to_string_lossy().into_owned(),
            "0:0" if at > 0 && args[at - 1] == "-map" => {
                args[at] = format!("0:{stream}");
                mapped = true;
            }
            _ => {}
        }
    }
    assert!(mapped, "the run maps the fed track: {args:?}");
    let global = [
        "-nostdin",
        "-hide_banner",
        "-v",
        "level+info",
        "-nostats",
        "-y",
    ];
    let args: Vec<&str> = global
        .into_iter()
        .chain(args.iter().map(String::as_str))
        .collect();
    run_tool(&testing::ffmpeg(), &args);
}

/// Each packet of track `number` of the Matroska file `file`: its time,
/// its keyframe flag and its frames
pub(super) fn packets(file: &Path, number: u64) -> Vec<(Duration, bool, Vec<u8>)> {
    let mut read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let mut out = Vec::new();
    while let Some((track, packet)) = read.next_packet().unwrap() {
        if track == number {
            let frames = packet.frames.iter().collect::<Vec<_>>().concat();
            out.push((packet.time, packet.keyframe, frames));
        }
    }

    out
}

/// The entry of track `number` of the Matroska file `file`
pub(super) fn entry_of(file: &Path, number: u64) -> TrackEntry {
    let read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let mut entries = read.tracks().iter();

    entries
        .find(|entry| entry.number() == Some(number))
        .unwrap()
        .clone()
}

/// The track and the time of each block of `file`, in the file's order
pub(super) fn file_order(file: &Path) -> Vec<(u64, Duration)> {
    let mut read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let mut out = Vec::new();
    while let Some((track, packet)) = read.next_packet().unwrap() {
        out.push((track, packet.time));
    }

    out
}

/// The output of a FLAC encode of a sound holds the frames of ffmpeg's own
/// encode of the sound at their times, beside the kept tone. Its entry
/// states the encode's totals, as ffmpeg's own file does. The MD5 of the
/// samples is 0, which says that it is not known: ffmpeg writes it into a
/// file it seeks in, and on a pipe it cannot
#[test]
fn a_sound_encode_holds_what_ffmpeg_encodes_of_the_sound() {
    let dir = tempfile::tempdir().unwrap();
    let input = two_tones(dir.path(), 3);
    let probe = testing::probed(&input);
    let flac = sound_run(&probe, 1, AudioCodec::Flac);
    own_encode(&flac, &input, 1, &dir.path().join("own.mka"));
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 2, &input, flac),
        ],
        vec![track(0, 1, "0", KEPT_UID), track(1, 1, "1", ENCODED_UID)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let own = dir.path().join("own.mka");
    assert_eq!(packets(&job.output, 2), packets(&own, 1));
    assert_eq!(packets(&job.output, 1), packets(&input, 1));
    let encoded = entry_of(&job.output, 2);
    let mut totals = entry_of(&own, 1).codec_private().unwrap().to_vec();
    let md5_at = totals.len() - 16;
    totals[md5_at..].fill(0);
    assert_eq!(encoded.codec_private(), Some(&totals[..]));
    assert_eq!(
        encoded.child(id::TRACK_UID),
        Some(&ENCODED_UID.to_be_bytes()[6..])
    );
    // the merge puts the two tracks' blocks in the order of their times
    let order = file_order(&job.output);
    assert!(
        order.windows(2).all(|pair| pair[0].1 <= pair[1].1),
        "{order:?}"
    );
}

/// A sound encode that is only extracted is fed by the mux, as the copy
/// feeds it. ffmpeg writes the extraction, and nothing on its stdout. The
/// file is ffmpeg's own encode of the sound
#[test]
fn a_sound_encode_that_is_only_extracted_is_fed_by_the_mux() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = two_tones(dir.path(), 3);
    let probe = testing::probed(&input);
    let extraction = at("tone.flac");
    let made = EncodedTrack::Audio {
        stream: 0,
        encode: AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
            downmix: None,
        },
        source: probe.audio(1).unwrap(),
    };
    let only_extracted = EncodeOutput::Extraction {
        path: &extraction,
        track: made,
    };
    let flac = EncodeRun {
        args: encode_args(&EncodeInput::Feed, &[only_extracted]),
        ..sound_run(&probe, 1, AudioCodec::Flac)
    };
    let job = Mux {
        // the kept tone is more than this. The mux does not wait for an
        // encode it takes no packet of, and holds none of it
        most_held_bytes: 16 << 10,
        ..job(
            dir.path(),
            vec![
                Source::Matroska(input.clone()),
                encoding(0, 2, &input, flac.clone()),
            ],
            vec![track(0, 1, "0", KEPT_UID)],
        )
    };
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let fed = fs::read(&extraction).unwrap();

    assert_eq!(packets(&job.output, 1), packets(&input, 1));
    own_encode(&flac, &input, 1, &at("unused.mka"));
    assert_eq!(fed, fs::read(&extraction).unwrap());
}

/// A derived encode leaves its fed track in the output as it is, beside the
/// encode. The track's packets that are read ahead for the encode wait for
/// their turn
#[test]
fn a_derived_encode_keeps_its_fed_track_whole() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let mut derived = encoding(0, 1, &input, x265);
    if let Source::Encoded(encoding) = &mut derived {
        encoding.derived = vec![1];
    }
    let job = job(
        dir.path(),
        vec![Source::Matroska(input.clone()), derived],
        vec![
            track(0, 1, "0", KEPT_UID),
            track(0, 2, "1", KEPT_UID + 1),
            track(1, 1, "0.1", ENCODED_UID),
        ],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(packets(&job.output, 1), packets(&input, 1));
    assert_eq!(packets(&job.output, 2), packets(&input, 2));
    assert_eq!(packets(&job.output, 3).len(), packets(&input, 1).len());
}

/// x265's encode of a picture comes back later than the picture is fed,
/// and the sound waits for it. The output holds x265's frames of ffmpeg's
/// own encode at their times, in the order of their times among the
/// sound's
#[test]
fn a_picture_encode_holds_what_ffmpeg_encodes_of_the_picture() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let own = dir.path().join("own.mkv");
    own_encode(&x265, &input, 0, &own);
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, x265),
        ],
        vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(packets(&job.output, 1), packets(&own, 1));
    assert_eq!(packets(&job.output, 2), packets(&input, 2));
    let encoded = entry_of(&job.output, 1);
    assert_eq!(encoded.codec_private(), entry_of(&own, 1).codec_private());
    // a B-frame lies before the frame ahead of it, by no more than x265's
    // reorder
    let order = file_order(&job.output);
    let late = order
        .windows(2)
        .filter(|pair| pair[1].1 + Duration::from_millis(200) < pair[0].1);
    assert_eq!(late.count(), 0, "{order:?}");
}

/// The head keeps room for what the encoded track's entry takes of the
/// fed track's. A name of 2500 characters, past the room ffmpeg's entry of
/// a sound takes, goes into the entry whole
#[test]
fn the_long_name_of_a_fed_track_goes_into_the_encoded_entry() {
    let dir = tempfile::tempdir().unwrap();
    let name = "n".repeat(2500);
    let title = format!("title={name}");
    let args = [
        "-f",
        "lavfi",
        "-i",
        "sine=duration=1",
        "-c:a",
        "ac3",
        "-metadata:s:a:0",
        &title,
        "-f",
        "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &args);
    let probe = testing::probed(&input);
    let flac = sound_run(&probe, 0, AudioCodec::Flac);
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, flac),
        ],
        vec![track(1, 1, "0", ENCODED_UID)],
    );
    run(&job).unwrap();

    let entry = entry_of(&job.output, 1);
    assert_eq!(entry.child(id::NAME), Some(name.as_bytes()));
}

/// A sync of an encoded track moves the encoded packets, as mkvmerge moves
/// the packets of a synced track. Those it puts before 0 are left out
#[test]
fn a_sync_moves_the_packets_of_the_encode() {
    let dir = tempfile::tempdir().unwrap();
    let input = two_tones(dir.path(), 3);
    let probe = testing::probed(&input);
    let flac = sound_run(&probe, 1, AudioCodec::Flac);
    let own = dir.path().join("own.mka");
    own_encode(&flac, &input, 1, &own);
    let sync = TrackSync {
        shift_ms: -300,
        stretch: None,
    };
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 2, &input, flac),
        ],
        vec![
            track(0, 1, "0", KEPT_UID),
            MuxedTrack {
                sync: Some(sync),
                ..track(1, 1, "1", ENCODED_UID)
            },
        ],
    );
    run(&job).unwrap();

    let shift = Duration::from_millis(300);
    let moved: Vec<(Duration, bool, Vec<u8>)> = (packets(&own, 1).into_iter())
        .filter(|(time, _, _)| *time >= shift)
        .map(|(time, key, frame)| (time - shift, key, frame))
        .collect();
    assert_eq!(packets(&job.output, 2), moved);
}

/// A GPU encode's patch writes its static values into x265's frames and
/// its colour into the entry, as it does in the copy. The patch is put on
/// a CPU encode here, as no GPU is needed for it
#[test]
fn the_patch_of_a_gpu_encode_goes_into_the_encoded_frames() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 1, 1, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let own = dir.path().join("own.mkv");
    own_encode(&x265, &input, 0, &own);
    let mut source = encoding(0, 1, &input, x265);
    if let Source::Encoded(encoding) = &mut source {
        encoding.gpu_stream_patch = Some(P3_1000_PATCH);
    }
    let job = job(
        dir.path(),
        vec![Source::Matroska(input.clone()), source],
        vec![track(1, 1, "0", ENCODED_UID)],
    );
    run(&job).unwrap();

    let mut patch = SplicedGpuStreamPatch::new(P3_1000_PATCH, VideoCodec::Hevc);
    let own_entry = entry_of(&own, 1);
    let private = patch
        .encoded_codec_private(own_entry.codec_private().unwrap())
        .unwrap();
    let private = private.unwrap_or_else(|| own_entry.codec_private().unwrap().to_vec());
    assert_eq!(entry_of(&job.output, 1).codec_private(), Some(&private[..]));
    let patched: Vec<(Duration, bool, Vec<u8>)> = (packets(&own, 1).into_iter())
        .map(|(time, key, frame)| (time, key, patch.rewrite(&frame).unwrap().to_vec()))
        .collect();
    assert_eq!(packets(&job.output, 1), patched);
}

/// Runs with mkvmerge in tools/. The mux feeds x265 a source of 48 frames
/// with B-frames, each with an RPU and an HDR10+ message of its own, and
/// carries them into x265's frames. What is read out of the output is the
/// source's, byte for byte, and each frame has its source frame's time
#[test]
fn the_metadata_of_a_carried_encode_is_the_sources_byte_for_byte() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = testing::dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let same =
        |name: &str, other: &str| fs::read(at(name)).unwrap() == fs::read(at(other)).unwrap();
    write_real_source(&ffmpeg, &mkvmerge, dir.path(), &[]);
    let source = at("source.mkv");
    let probe = testing::probed(&source);
    let x265 = picture_run(&probe, 0, ultrafast());
    let frame_duration = entry_of(&source, 1).default_duration();
    let carry = Carry {
        encoded: None,
        output: None,
        output_format: StreamFormat::Matroska,
        timestamps: None,
        frame_duration: frame_duration.map(|lasts| lasts.as_nanos() as u64),
        ..plain_carry(&dir)
    };
    let mut fed = encoding(0, 1, &source, x265);
    if let Source::Encoded(encoding) = &mut fed {
        encoding.carry = Some(carry);
    }
    let job = job(
        dir.path(),
        vec![Source::Matroska(source.clone()), fed],
        vec![track(1, 1, "0", ENCODED_UID)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    extract_metadata(dir.path(), "out.mkv", "out");
    assert!(same("out.rpu.bin", "source.rpu.bin"));
    assert!(same("out.json", "source.json"));
    assert_eq!(block_times(&job.output), block_times(&source));
    testing::assert_decodes(&ffmpeg, &job.output);
}

/// The file of an encoded picture's track holds what the output's track
/// holds: the same as a tap of the output's track in a plain mux of it
#[test]
fn the_tap_of_an_encoded_picture_holds_the_outputs_track() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = picture_and_sound(dir.path(), 1, 1, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let encoded = MuxedTrack {
        tap: Some(at("encoded.hevc")),
        ..track(1, 1, "0", ENCODED_UID)
    };
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, x265),
        ],
        vec![encoded, track(0, 2, "1", KEPT_UID)],
    );
    run(&job).unwrap();

    let again = Mux {
        output: at("again.mkv"),
        ..self::job(
            dir.path(),
            vec![Source::Matroska(job.output.clone())],
            vec![MuxedTrack {
                tap: Some(at("again.hevc")),
                ..track(0, 1, "0", ENCODED_UID)
            }],
        )
    };
    run(&again).unwrap();
    let tapped = fs::read(at("encoded.hevc")).unwrap();
    assert!(!tapped.is_empty());
    assert_eq!(tapped, fs::read(at("again.hevc")).unwrap());
}

/// The ffmpeg of the encode never reads its feed, and returns nothing for
/// a minute. A cancel kills it, and the mux ends as cancelled long before
/// that
#[test]
fn a_mux_that_waits_for_an_encode_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let input = two_tones(dir.path(), 1);
    let probe = testing::probed(&input);
    #[rustfmt::skip]
    let idle = ["-re", "-f", "lavfi", "-i", "anullsrc", "-t", "60", "-f", "null", "-"];
    let run = EncodeRun {
        args: idle.map(OsString::from).to_vec(),
        ..sound_run(&probe, 1, AudioCodec::Flac)
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(input.clone()), encoding(0, 2, &input, run)],
        vec![track(0, 1, "0", KEPT_UID), track(1, 1, "1", ENCODED_UID)],
    );
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let ended = thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(500));
            cancel.store(true, Relaxed);
        });
        mux(&job, &testing::ffmpeg(), &mut |_| {}, &cancel)
    });

    assert!(matches!(ended, Err(MuxError::Cancelled)), "{ended:?}");
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_secs(20),
        "the mux waited {waited:?}"
    );
}

/// A track stored with a compression that remuxkit does not undo cannot be
/// fed. Its encode fails the mux by its name, ahead of any ffmpeg
#[test]
fn a_track_whose_compression_is_not_undone_cannot_be_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let bzlib = vec![compressed(1)];
    let tracks = Element::Master(id::TRACKS, vec![tests::entry(1, 101, 2, "A_AC3", bzlib)]);
    let blocks = vec![simple_block(1, 0, b"as bzlib stores it")];
    let source = matroska(vec![tests::info(None), tracks, cluster(0, blocks)]);
    let input = dir.path().join("in.mkv");
    fs::write(&input, source).unwrap();
    let run = EncodeRun {
        args: Vec::new(),
        log_tracks: Vec::new(),
        rewrap: None,
        label: "audio #0".to_owned(),
        kind: TrackKind::Audio,
        encoder: None,
        decoded: None,
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(input.clone()), encoding(0, 1, &input, run)],
        vec![track(1, 1, "0", ENCODED_UID)],
    );

    let failed = self::run(&job).unwrap_err().to_string();
    assert_eq!(
        failed,
        "audio #0 is stored with a compression that remuxkit does not undo, so it cannot be \
         encoded"
    );
}

/// An ffmpeg that ends its stream while the mux still feeds it has
/// stopped early, whatever its exit code. Here ffmpeg is told to write half
/// a second of a minute of sound, exits with 0, and leaves megabytes of its
/// feed unread
#[test]
fn an_encode_whose_ffmpeg_ends_before_its_feed_fails_the_mux() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=48000:duration=60";
    let args = [
        "-f",
        "lavfi",
        "-i",
        tone,
        "-ac",
        "2",
        "-c:a",
        "pcm_s16le",
        "-f",
        "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &args);
    let probe = testing::probed(&input);
    let mut flac = sound_run(&probe, 0, AudioCodec::Flac);
    let output = flac.args.iter().rposition(|arg| arg == "-f").unwrap();
    flac.args
        .splice(output..output, ["-t".into(), "0.5".into()]);
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, flac),
        ],
        vec![track(1, 1, "0", ENCODED_UID)],
    );

    let Err(MuxError::Encode(failure)) = run(&job) else {
        panic!("the encode fails the mux");
    };
    let stopped = failure
        .errors
        .iter()
        .any(|line| line.contains("before its feed ended"));
    assert!(stopped, "{failure:?}");
}

/// Runs on a GPU with Vulkan. The step's decoder is the GPU's Vulkan,
/// which does not decode a picture of 64 by 64. ffmpeg goes on in software.
/// The job hears of it once, by the name the copy gives a fallback, though
/// the mux tells its progress many times after ffmpeg's log says so. It is
/// warned of the track the CPU decoded
#[test]
#[ignore = "needs a GPU"]
fn a_fallback_from_a_hardware_decoder_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    // lossless, so the read of the file lasts while ffmpeg decodes it
    let picture = "testsrc=size=64x64:rate=25:duration=60";
    let args = [
        "-f",
        "lavfi",
        "-i",
        picture,
        "-c:v",
        "libx265",
        "-pix_fmt",
        "yuv444p",
        "-x265-params",
        "log-level=error:lossless=1",
        "-f",
        "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &args);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let mut job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, x265),
        ],
        vec![track(1, 1, "0", ENCODED_UID)],
    );
    job.most_held_bytes = 1 << 20;
    let vulkan = HardwareDecoder::unopened_vulkan();
    let fallback = JobEvent::Decoder(vulkan.fallback_name());
    let coders = StepCoders {
        decoder: Some(StepDecoder {
            name: "a GPU (Vulkan)".to_owned(),
            hardware: Some(vulkan),
        }),
        encoder: None,
    };
    let ffmpeg = testing::ffmpeg();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (events, outcome) = runtime.block_on(async move {
        let mut running = local::spawn(move |sink| super::run_on(&job, &ffmpeg, &coders, sink));
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        (events, running.handle.wait().await)
    });

    assert!(
        matches!(outcome, Ok(JobOutcome::SuccessWithWarnings)),
        "{outcome:?}"
    );
    let told = events.iter().filter(|event| **event == fallback).count();
    assert_eq!(told, 1, "{events:?}");
    let at = events.iter().position(|event| *event == fallback).unwrap();
    let progress_after = (events[at..].iter())
        .filter(|event| matches!(event, JobEvent::Progress(_)))
        .count();
    assert!(progress_after > 1, "{events:?}");
    let warned = (events.iter())
        .any(|event| matches!(event, JobEvent::Warning(w) if w.ends_with("so the CPU decoded it")));
    assert!(warned, "{events:?}");
}

/// An ffmpeg that does not start its encode fails the mux by the encode's
/// track, with the lines of ffmpeg's log
#[test]
fn an_encode_that_fails_fails_the_mux_by_its_track() {
    let dir = tempfile::tempdir().unwrap();
    let input = two_tones(dir.path(), 1);
    let probe = testing::probed(&input);
    let mut flac = sound_run(&probe, 1, AudioCodec::Flac);
    let codec = flac.args.iter().position(|arg| arg == "flac").unwrap();
    flac.args[codec] = "no_such_encoder".into();
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 2, &input, flac),
        ],
        vec![track(1, 1, "1", ENCODED_UID)],
    );

    let Err(MuxError::Encode(failure)) = run(&job) else {
        panic!("the encode fails the mux");
    };
    assert!(failure.errors[0].contains("audio #1"), "{failure:?}");
    assert!(failure.errors.len() > 1, "{failure:?}");
}
