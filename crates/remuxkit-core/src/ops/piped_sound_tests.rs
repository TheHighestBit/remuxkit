//! Which files of sound alone ffmpeg's pipe carries into the muxer, and
//! what the plan tells the mux of them: held against the table of
//! docs/design/native-muxer.md, "Files that are not Matroska, after the
//! arc", and the kinds this build tested against mkvmerge

use std::path::Path;

use super::graph::anchor;
use super::mux::muxes;
use super::remux_refusals_tests::{file_refused, piped_track_refused};
use super::{FileRefusal, PipedTrackRefusal, Step, compile};
use crate::mux::{Mux, PipedSound, PipedStart, Source};
use crate::plan::PlanContext;
use crate::probe::{self, FirstFrame, MediaInfo, Track};
use crate::spec::{RemuxSpec, TrackSelection};
use crate::testing::{self, audio, info, matroska_info, plan_context, video};

/// A file of `format` whose one track, at index 0, is sound of `codec` at
/// `rate`. The probe read its first frame as `first_frame`
pub(super) fn sound_file(
    format: &str,
    codec: &str,
    rate: u32,
    first_frame: Option<FirstFrame>,
) -> MediaInfo {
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
pub(super) fn frames_of(samples: u32, rate: u32) -> Option<FirstFrame> {
    Some(FirstFrame {
        samples,
        rate,
        source_bits: None,
    })
}

/// The mux that the plan of `spec` over `probes` has
pub(super) fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Mux {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// Whether the muxer writes the output of a job that keeps every track of
/// `file`
pub(super) fn on_the_pipe(file: &MediaInfo) -> bool {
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
        // ffmpeg's raw reader times a bare AC-3, E-AC-3 or DTS file in
        // ticks of 90 kHz (`libavformat/rawdec.c`)
        let raw = ["ac3", "eac3", "dts"].contains(&format);
        let sound = PipedSound {
            stream: 0,
            first_frame,
            counted: true,
            ffmpeg_ticks_a_second: raw.then_some(90_000),
            start: PipedStart::AsTheFile,
            bytes_dropped_ahead: 0,
        };
        assert_eq!(remuxing.sound, [sound], "{format} {codec}");
    }
}

/// What the pipe does not carry is refused by what it is. AAC in LATM and
/// W64 are kinds of file that no reader takes. PCM of a kind not tested
/// and MPEG audio of Layer I are codecs that the pipe was not tested with
/// in their kind of file. A codec whose frame length the probe did not
/// read, as of a DTS track without a core, is refused for its first frame
#[test]
fn a_file_of_sound_the_pipe_does_not_carry_is_refused_by_what_it_is() {
    let no_reader = |format: &str, codec: &str| {
        let file = sound_file(format, codec, 48_000, None);
        matches!(file_refused(&file), Some(FileRefusal::NoReader { .. }))
    };
    assert!(no_reader("loas", "aac_latm"));
    assert!(no_reader("w64", "pcm_s16le"));

    let not_carried = |codec: &str, kind| PipedTrackRefusal::CodecNotCarried {
        codec: codec.to_owned(),
        kind,
    };
    let unread = |codec: &str| PipedTrackRefusal::FirstFrameUnread {
        codec: codec.to_owned(),
    };
    let cases = [
        (
            "wav",
            "adpcm_ms",
            48_000,
            not_carried("adpcm_ms", "a WAV file"),
        ),
        (
            "mp3",
            "mp1",
            44_100,
            not_carried("mp1", "an MPEG audio file"),
        ),
        ("eac3", "eac3", 48_000, unread("eac3")),
        ("dts", "dts", 48_000, unread("dts")),
        ("wv", "wavpack", 44_100, unread("wavpack")),
    ];
    for (format, codec, rate, refusal) in cases {
        let file = sound_file(format, codec, rate, None);
        assert_eq!(
            piped_track_refused(&file),
            Some(refusal),
            "{format} {codec}"
        );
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
        ffmpeg_ticks_a_second: None,
        start: PipedStart::AsTheFile,
        bytes_dropped_ahead: 0,
    };
    assert_eq!(remuxing.sound, [sound]);
}

/// A kept sound track whose first packet the probe read, and which starts
/// with no whole frame of its codec, is refused in a bare DTS, TrueHD, MLP
/// or WavPack file. ffmpeg's stream of such a track does not hold
/// mkvmerge's frames. A track that starts with a frame, and one whose start
/// the probe did not read, go through ffmpeg's pipe
#[test]
fn a_bare_sound_file_that_does_not_start_with_a_frame_is_refused() {
    let cases = [
        ("dts", "dts", 48_000, frames_of(512, 48_000), "a DTS file"),
        ("truehd", "truehd", 48_000, None, "a TrueHD file"),
        ("mlp", "mlp", 48_000, None, "an MLP file"),
        (
            "wv",
            "wavpack",
            44_100,
            frames_of(4000, 44_100),
            "a WavPack file",
        ),
    ];

    for (format, codec, rate, first_frame, kind) in cases {
        let cut = PipedTrackRefusal::StartsInsideAFrame { kind };
        for (starts_with_a_frame, refusal) in
            [(Some(true), None), (None, None), (Some(false), Some(cut))]
        {
            let mut file = sound_file(format, codec, rate, first_frame);
            let Track::Audio(sound) = &mut file.tracks[0] else {
                unreachable!();
            };
            sound.starts_with_a_frame = starts_with_a_frame;

            let case = format!("{format} {codec} {starts_with_a_frame:?}");
            assert_eq!(on_the_pipe(&file), refusal.is_none(), "{case}");
            assert_eq!(piped_track_refused(&file), refusal, "{case}");
        }
    }
}

/// A transport stream's or a program stream's sound track that starts
/// inside a frame goes through ffmpeg's pipe. The mux learns that ffmpeg's
/// stream has the first whole frames of AC-3 a frame late [measured]. It
/// takes ffmpeg's times of E-AC-3, DTS and MPEG audio, which are the
/// stream's [measured]. Every TrueHD track of a transport stream may have
/// its first unit too early [measured]. A track that starts with a frame
/// is timed as the file has it
#[test]
fn a_pes_streams_sound_that_starts_inside_a_frame_goes_through_ffmpegs_pipe() {
    let inside = PipedStart::InsideAFrame {
        first_packet_dropped: false,
    };
    let cases = [
        ("mpegts", "ac3", frames_of(1536, 48_000), inside),
        ("mpeg", "ac3", frames_of(1536, 48_000), inside),
        (
            "mpegts",
            "eac3",
            frames_of(1536, 48_000),
            PipedStart::AsTheFile,
        ),
        (
            "mpegts",
            "dts",
            frames_of(512, 48_000),
            PipedStart::AsTheFile,
        ),
        ("mpeg", "dts", frames_of(512, 48_000), PipedStart::AsTheFile),
        ("mpegts", "mp2", None, PipedStart::AsTheFile),
        ("mpeg", "mp2", None, PipedStart::AsTheFile),
        (
            "mpegts",
            "truehd",
            None,
            PipedStart::TrueHdOfATransportStream,
        ),
    ];

    for (format, codec, first_frame, start) in cases {
        for starts_with_a_frame in [Some(true), Some(false)] {
            let mut file = sound_file(format, codec, 48_000, first_frame);
            let Track::Audio(sound) = &mut file.tracks[0] else {
                unreachable!();
            };
            sound.starts_with_a_frame = starts_with_a_frame;
            let case = format!("{format} {codec} {starts_with_a_frame:?}");
            assert!(on_the_pipe(&file), "{case}");

            let spec = RemuxSpec::keeping_all(&file, "in", "out.mkv");
            let Source::Remuxed(remuxing) = &planned(&spec, std::slice::from_ref(&file)).sources[0]
            else {
                panic!("{case}");
            };
            let inside_a_frame = starts_with_a_frame == Some(false);
            let expected = match start {
                PipedStart::InsideAFrame { .. } if !inside_a_frame => PipedStart::AsTheFile,
                start => start,
            };
            assert_eq!(remuxing.sound[0].start, expected, "{case}");
            assert_eq!(remuxing.filters, [], "{case}");
        }
    }
}

/// The read holds no first frame of a bare TrueHD or AC-3 file, also where
/// the file starts without a frame. Each frame of such a file lies at its
/// count of frames from 0
#[test]
fn a_bare_sound_files_first_frames_are_timed_as_the_file_has_them() {
    for (format, starts_with_a_frame) in [("truehd", None), ("ac3", Some(false))] {
        let mut file = sound_file(format, format, 48_000, None);
        let Track::Audio(sound) = &mut file.tracks[0] else {
            unreachable!();
        };
        sound.starts_with_a_frame = starts_with_a_frame;
        let spec = RemuxSpec::keeping_all(&file, "in", "out.mka");

        let mux = planned(&spec, std::slice::from_ref(&file));

        let Source::Remuxed(remuxing) = &mux.sources[0] else {
            panic!("{:?}", mux.sources[0]);
        };
        assert_eq!(remuxing.sound[0].start, PipedStart::AsTheFile, "{format}");
    }
}

/// DTS joins the kinds of a program stream's sound, as a DVD carries it.
/// MP3 in a program stream is refused, and so are AAC, E-AC-3 and a DVD's
/// LPCM
#[test]
fn a_program_streams_dts_goes_through_ffmpegs_pipe_and_its_mp3_is_refused() {
    let dts = sound_file("mpeg", "dts", 48_000, frames_of(512, 48_000));
    assert!(on_the_pipe(&dts));

    // ffprobe's long name of a DVD's LPCM names its bits alone
    let codecs = [
        ("mp3", "mp3"),
        ("aac", "aac"),
        ("eac3", "eac3"),
        ("pcm_dvd", "LPCM of a DVD"),
    ];
    for (codec, in_words) in codecs {
        let file = sound_file("mpeg", codec, 48_000, frames_of(1536, 48_000));
        let refusal = PipedTrackRefusal::CodecNotCarried {
            codec: in_words.to_owned(),
            kind: "a program stream",
        };
        assert_eq!(piped_track_refused(&file), Some(refusal), "{codec}");
    }
}

/// The probe reads whether the first packet ffmpeg gives of a track starts
/// with a frame. ffmpeg gives the bytes ahead of an AC-3 file's first frame
/// as a packet of their own [measured]. The read leaves such a packet out,
/// so the file goes through ffmpeg's pipe, as the file of its frames alone
/// does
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
        assert!(on_the_pipe(&file), "{name}");
    }
}
