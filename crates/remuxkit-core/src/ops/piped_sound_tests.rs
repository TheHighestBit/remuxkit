//! Which files of sound alone ffmpeg's pipe carries into the muxer, and
//! what the plan tells the mux of them: held against the table of
//! docs/design/native-muxer.md, "Files that are not Matroska, after the
//! arc", and the kinds this build tested against mkvmerge

use std::path::Path;

use super::graph::anchor;
use super::mux::muxes;
use super::{Step, compile};
use crate::mux::{Mux, PipedSound, Source};
use crate::plan::PlanContext;
use crate::probe::{self, FirstFrame, MediaInfo, Track};
use crate::spec::{RemuxSpec, TrackSelection};
use crate::testing::{self, audio, info, matroska_info, plan_context, video};

/// A file of `format` whose one track, at index 0, is sound of `codec` at
/// `rate`. The probe read its first frame as `first_frame`
fn sound_file(format: &str, codec: &str, rate: u32, first_frame: Option<FirstFrame>) -> MediaInfo {
    let mut track = audio(0);
    let Track::Audio(sound) = &mut track else {
        unreachable!();
    };
    sound.common.codec = codec.to_owned();
    sound.common.start_secs = Some(0.0);
    sound.sample_rate = Some(rate);
    sound.first_frame = first_frame;
    let mut file = info(vec![track]);
    file.container.format = Some(format.to_owned());
    file.container.start_secs = Some(0.0);
    file.container.duration_secs = Some(60.0);

    file
}

/// The header of a first frame of `samples` at `rate`
fn frames_of(samples: u32, rate: u32) -> Option<FirstFrame> {
    Some(FirstFrame {
        samples,
        rate,
        source_bits: None,
    })
}

/// The mux that the plan of `spec` over `probes` has
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Mux {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec));
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// Whether the muxer writes the output of a job that keeps every track of
/// `file`
fn on_the_pipe(file: &MediaInfo) -> bool {
    let spec = RemuxSpec::keeping_all(file, "in.snd", "out.mkv");

    muxes(&spec, std::slice::from_ref(file))
}

/// Each kind and codec this build tested against mkvmerge goes through
/// ffmpeg's pipe. Its file is never moved, and the mux counts each of its
/// frames from 0 by what the probe read of the first frame
#[test]
fn each_kind_of_sound_alone_goes_through_ffmpegs_pipe_and_keeps_its_times() {
    let cases = [
        ("ac3", "ac3", 48_000, None),
        ("ac3", "ac3", 32_000, None),
        ("eac3", "eac3", 48_000, frames_of(1536, 48_000)),
        ("dts", "dts", 48_000, frames_of(512, 48_000)),
        ("truehd", "truehd", 48_000, None),
        ("mlp", "mlp", 48_000, None),
        ("flac", "flac", 44_100, None),
        ("mp3", "mp2", 44_100, None),
        ("mp3", "mp3", 44_100, None),
        ("tta", "tta", 8_000, None),
        ("caf", "alac", 44_100, None),
        ("wv", "wavpack", 44_100, frames_of(4000, 44_100)),
        ("wav", "pcm_s16le", 44_100, None),
        ("wav", "pcm_s24le", 48_000, None),
    ];

    for (format, codec, rate, first_frame) in cases {
        let mut file = sound_file(format, codec, rate, first_frame);
        // ffprobe starts an MP3 file with LAME's encoder delay at 25 ms
        file.container.start_secs = Some(0.025);
        file.tracks[0].common_mut().unwrap().start_secs = Some(0.025);
        assert!(on_the_pipe(&file), "{format} {codec}");

        let spec = RemuxSpec::keeping_all(&file, "in.snd", "out.mkv");
        let Source::Remuxed(remuxing) = &planned(&spec, std::slice::from_ref(&file)).sources[0]
        else {
            panic!("{format} {codec}");
        };
        assert_eq!(remuxing.moved_nanos, 0, "{format} {codec}");
        let sound = PipedSound {
            stream: 0,
            first_frame,
            counted: true,
        };
        assert_eq!(remuxing.sound, [sound], "{format} {codec}");
    }
}

/// What the pipe does not carry keeps mkvmerge: AAC in LATM, W64, each
/// codec of Ogg, PCM of a kind not tested, MPEG audio of Layer I, a
/// codec whose frame length the probe did not read, and a DTS track
/// without a core.
///
/// ffmpeg times a bare AC-3, E-AC-3 or DTS file in whole ticks of 90 kHz.
/// At 44.1 kHz a frame lasts no whole number of them, and ffmpeg's times
/// drift from the frames' count
#[test]
fn a_file_of_sound_the_pipe_does_not_carry_keeps_mkvmerge() {
    let cases = [
        ("loas", "aac_latm", 48_000, None),
        ("w64", "pcm_s16le", 48_000, None),
        ("ogg", "vorbis", 48_000, None),
        ("ogg", "opus", 48_000, None),
        ("ogg", "flac", 48_000, None),
        ("wav", "pcm_f32le", 48_000, None),
        ("mp3", "mp1", 44_100, None),
        ("eac3", "eac3", 48_000, None),
        ("dts", "dts", 48_000, None),
        ("wv", "wavpack", 44_100, None),
        ("ac3", "ac3", 44_100, None),
        ("eac3", "eac3", 44_100, frames_of(1536, 44_100)),
        ("dts", "dts", 44_100, frames_of(512, 44_100)),
    ];

    for (format, codec, rate, first_frame) in cases {
        let file = sound_file(format, codec, rate, first_frame);
        assert!(!on_the_pipe(&file), "{format} {codec} at {rate}");
    }
}

/// A file of sound alone carried beside a Matroska film keeps its times
/// as the film's input does: it is not moved to start with the film's
/// earliest track
#[test]
fn a_file_of_sound_alone_beside_a_film_is_not_moved() {
    let film = matroska_info(vec![video(0), audio(1)]);
    let mut extra = sound_file("dts", "dts", 48_000, frames_of(512, 48_000));
    extra.container.start_secs = Some(1.5);
    extra.tracks[0].common_mut().unwrap().start_secs = Some(1.5);
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("extra.dts".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());

    let mux = planned(&spec, &[film, extra]);

    let Source::Remuxed(remuxing) = &mux.sources[1] else {
        panic!("{:?}", mux.sources[1]);
    };
    assert_eq!(remuxing.moved_nanos, 0);
    assert!(remuxing.sound.iter().all(|sound| sound.counted));
}

/// The probe reads the first block of a WavPack file through the linked
/// ffmpeg. The plan gives the mux the samples the block states: 4000 at
/// 44.1 kHz, as the fixture was encoded (`tests/fixtures/README.md`)
#[tokio::test]
async fn the_plan_gives_the_mux_the_samples_of_a_wavpack_files_first_block() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound/tone.wv");
    let file = probe::probe_with(&testing::dev_tools(), &path)
        .await
        .unwrap();
    assert!(on_the_pipe(&file));

    let spec = RemuxSpec::keeping_all(&file, path.clone(), "out.mkv");
    let mux = planned(&spec, std::slice::from_ref(&file));

    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    let first_frame = remuxing.sound[0].first_frame;
    let read = first_frame.map(|frame| (frame.samples, frame.rate));
    assert_eq!(read, Some((4000, 44_100)));
}

/// A transport stream's sound keeps the stream's times. The mux learns
/// what the probe read of its first frame, for the DefaultDuration
#[test]
fn a_transport_streams_sound_is_not_counted_and_takes_its_first_frame() {
    let mut film = sound_file("mpegts", "eac3", 48_000, frames_of(1536, 48_000));
    film.tracks.insert(0, video(1));
    film.tracks[0].common_mut().unwrap().codec = "h264".to_owned();
    let spec = RemuxSpec::keeping_all(&film, "in.ts", "out.mkv");

    let mux = planned(&spec, std::slice::from_ref(&film));

    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    let sound = PipedSound {
        stream: 0,
        first_frame: frames_of(1536, 48_000),
        counted: false,
    };
    assert_eq!(remuxing.sound, [sound]);
}

/// A kept sound track whose first packet the probe read, and which starts
/// with no whole frame of its codec, keeps mkvmerge, in a file of each
/// kind. ffmpeg's stream of such a track does not hold mkvmerge's frames. A
/// track that starts with a frame, and one whose start the probe did not
/// read, go through ffmpeg's pipe
#[test]
fn a_sound_track_that_does_not_start_with_a_frame_keeps_mkvmerge() {
    let cases = [
        ("ac3", "ac3", 48_000, None),
        ("eac3", "eac3", 48_000, frames_of(1536, 48_000)),
        ("dts", "dts", 48_000, frames_of(512, 48_000)),
        ("truehd", "truehd", 48_000, None),
        ("mlp", "mlp", 48_000, None),
        ("wv", "wavpack", 44_100, frames_of(4000, 44_100)),
        ("mpegts", "ac3", 48_000, frames_of(1536, 48_000)),
        ("mpeg", "ac3", 48_000, frames_of(1536, 48_000)),
    ];

    for (format, codec, rate, first_frame) in cases {
        for (starts_with_a_frame, carried) in
            [(Some(true), true), (None, true), (Some(false), false)]
        {
            let mut file = sound_file(format, codec, rate, first_frame);
            let Track::Audio(sound) = &mut file.tracks[0] else {
                unreachable!();
            };
            sound.starts_with_a_frame = starts_with_a_frame;

            let piped = on_the_pipe(&file);

            assert_eq!(piped, carried, "{format} {codec} {starts_with_a_frame:?}");
        }
    }
}

/// The probe reads whether the first packet ffmpeg gives of a track starts
/// with a frame. ffmpeg gives the bytes ahead of an AC-3 file's first frame
/// as a packet of their own [measured]. Such a file keeps mkvmerge, and the
/// file of its frames alone goes through ffmpeg's pipe
#[tokio::test]
async fn the_probe_finds_no_frame_at_the_start_of_an_ac3_file_with_bytes_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let ac3 = testing::ffmpeg_to_file(
        dir.path(),
        "tone.ac3",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "ac3", "-f", "ac3",
        ],
    );
    let frames = std::fs::read(&ac3).unwrap();
    let ahead: Vec<u8> = b"no frame here, "
        .iter()
        .copied()
        .cycle()
        .take(1000)
        .collect();
    let behind_bytes = dir.path().join("ahead.ac3");
    std::fs::write(&behind_bytes, [ahead, frames].concat()).unwrap();

    for (path, starts_with_a_frame) in [(ac3, true), (behind_bytes, false)] {
        let file = probe::probe_with(&testing::dev_tools(), &path)
            .await
            .unwrap();
        let Track::Audio(sound) = &file.tracks[0] else {
            panic!("{:?}", file.tracks);
        };
        let name = path.display();
        assert_eq!(
            sound.starts_with_a_frame,
            Some(starts_with_a_frame),
            "{name}"
        );
        assert_eq!(on_the_pipe(&file), starts_with_a_frame, "{name}");
    }
}
