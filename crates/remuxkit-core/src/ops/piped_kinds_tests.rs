//! What the plan tells ffmpeg's pipe of a file by its kind, and which files
//! are refused by what the probe found in the file outside its stream: the
//! options of ffmpeg's read, the clock whose times libavformat wraps, a
//! WavPack file's correction file, a tag at the end of a FLAC or WavPack
//! file, and a script whose events are in another order

use super::graph::anchor;
use super::mux::muxes;
use super::remux_refusals_tests::piped_file_refused;
use super::{PipedFileRefusal, Step, compile};
use crate::mux::{Mux, PipedClock, Remuxing, Source};
use crate::plan::PlanContext;
use crate::probe::{EndTag, FirstFrame, IrregularLine, IrregularTextLine, MediaInfo, Track};
use crate::spec::RemuxSpec;
use crate::testing::{audio, info, plan_context, subtitle, video};

/// A file of `format` whose one track, at index 0, is of `codec`. Its
/// sound, where it is of sound, is at 48 kHz, and the probe read its first
/// frame as `samples` at that rate
fn file_of(format: &str, track: Track, codec: &str, samples: Option<u32>) -> MediaInfo {
    let mut track = track;
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(0.0);
    if let Track::Audio(sound) = &mut track {
        sound.sample_rate = Some(48_000);
        sound.first_frame = samples.map(|samples| FirstFrame {
            samples,
            rate: 48_000,
            source_bits: None,
        });
    }
    let mut file = info(vec![track]);
    file.container.format = Some(format.to_owned());
    file.container.start_secs = Some(0.0);
    file.container.duration_secs = Some(60.0);

    file
}

/// A file of sound alone of `format` and `codec`
fn sound_file(format: &str, codec: &str, samples: Option<u32>) -> MediaInfo {
    file_of(format, audio(0), codec, samples)
}

/// Whether the muxer writes the output of a job that keeps every track of
/// `file`
fn on_the_pipe(file: &MediaInfo) -> bool {
    let spec = RemuxSpec::keeping_all(file, "in", "out.mkv");

    muxes(&spec, std::slice::from_ref(file))
}

/// What ffmpeg's pipe of the job that keeps every track of `file` takes
fn remuxing(file: &MediaInfo) -> Remuxing {
    let spec = RemuxSpec::keeping_all(file, "in", "out.mkv");
    let context = PlanContext {
        sources: vec![file.clone()],
        ..plan_context(file)
    };
    let graph = compile(&spec, &context, anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux: Option<Mux> = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    match mux.expect("the muxer writes the output").sources.remove(0) {
        Source::Remuxed(remuxing) => *remuxing,
        other => panic!("{other:?}"),
    }
}

/// A file of sound alone of each kind the pipe carries: its format, its
/// codec and the samples of its first frame
const SOUND_ALONE: [(&str, &str, Option<u32>); 12] = [
    ("ac3", "ac3", None),
    ("eac3", "eac3", Some(1536)),
    ("dts", "dts", Some(512)),
    ("truehd", "truehd", None),
    ("mlp", "mlp", None),
    ("flac", "flac", None),
    ("mp3", "mp2", None),
    ("mp3", "mp3", None),
    ("tta", "tta", None),
    ("caf", "alac", None),
    ("wv", "wavpack", Some(4000)),
    ("wav", "pcm_s16le", None),
];

/// ffmpeg's raw reader of AC-3, E-AC-3 and DTS reads 1 KiB at a time, and
/// `raw_packet_size` sets how much (`libavformat/rawdec.c`). 64 KiB at a
/// time reads a large file faster, with the same packets [measured]. A
/// TrueHD or MLP file reads no faster so, and the other kinds of sound
/// alone have readers of their own
#[test]
fn a_bare_ac3_eac3_or_dts_file_is_read_64_kib_at_a_time() {
    for (format, codec, samples) in SOUND_ALONE {
        let file = sound_file(format, codec, samples);
        assert!(on_the_pipe(&file), "{format} {codec}");
        let options = remuxing(&file).input_options;

        match format {
            "ac3" | "eac3" | "dts" => assert_eq!(options, ["-raw_packet_size", "65536"]),
            _ => assert_eq!(options, Vec::<String>::new(), "{format} {codec}"),
        }
    }
}

/// libavformat wraps the times of a transport stream's and of a program
/// stream's clock of 33 bits. The times of the other kinds are the file's
/// own
#[test]
fn the_clock_of_a_transport_stream_and_of_a_program_stream_wraps() {
    let film = |format: &str, codec: &str| file_of(format, video(0), codec, None);
    assert_eq!(
        remuxing(&film("mpegts", "h264")).clock,
        PipedClock::TransportStream
    );
    assert_eq!(
        remuxing(&film("mpeg", "mpeg2video")).clock,
        PipedClock::ProgramStream
    );

    assert_eq!(remuxing(&film("flv", "h264")).clock, PipedClock::Own);
    let subtitles = file_of("srt", subtitle(0), "subrip", None);
    assert_eq!(remuxing(&subtitles).clock, PipedClock::Own);
    for (format, codec, samples) in SOUND_ALONE {
        let clock = remuxing(&sound_file(format, codec, samples)).clock;
        assert_eq!(clock, PipedClock::Own, "{format} {codec}");
    }
}

/// mkvmerge writes each block of a hybrid WavPack file's correction file as
/// a BlockAddition of the block it corrects [measured]. ffmpeg's stream
/// holds the WavPack file alone. Such a file is refused
#[test]
fn a_wavpack_file_with_a_correction_file_beside_it_is_refused() {
    let mut file = sound_file("wv", "wavpack", Some(4000));
    assert!(on_the_pipe(&file));

    file.container.correction_file = true;
    let beside = PipedFileRefusal::WavPackCorrectionFile;
    assert_eq!(piped_file_refused(&file), Some(beside));
}

/// ffmpeg's read of a WavPack file that ends with an ID3v1 tag fails, and
/// one that ends with an APE tag alone is read right. ffmpeg's stream of a
/// FLAC file holds an ID3v1 or APE tag at its end in its last frame. Its
/// MPEG audio reader passes over either [measured, ffmpeg n8.1]. A FLAC
/// file whose tag states no length that the probe read, and a WavPack file
/// that ends with an ID3v1 tag, are refused
#[test]
fn a_flac_file_that_ends_with_a_tag_or_a_wavpack_file_that_ends_with_id3v1_is_refused() {
    let ending_with = |format: &str, codec: &str, samples: Option<u32>, tag: EndTag| {
        let mut file = sound_file(format, codec, samples);
        file.container.end_tag = Some(tag);
        file
    };

    for tag in [EndTag::Id3v1, EndTag::Ape] {
        let of_no_length = Some(PipedFileRefusal::FlacEndTagUnsized);
        let flac = ending_with("flac", "flac", None, tag);
        assert_eq!(piped_file_refused(&flac), of_no_length, "{tag:?}");
        assert!(on_the_pipe(&ending_with("mp3", "mp3", None, tag)));
    }
    let wavpack = |tag| ending_with("wv", "wavpack", Some(4000), tag);
    let id3v1 = Some(PipedFileRefusal::WavPackId3v1);
    assert_eq!(piped_file_refused(&wavpack(EndTag::Id3v1)), id3v1);
    assert!(on_the_pipe(&wavpack(EndTag::Ape)));
}

/// ffmpeg reads a script's events in ASS's order or SSA's. mkvmerge reads
/// them by the script's Format line. A script whose events the muxer cannot
/// put into ffmpeg's order goes to the muxer too. The probe names its line,
/// which refuses the job before it starts
/// (`IrregularLine::FormatLineFfmpegCannotRead`)
#[test]
fn a_script_whose_events_cannot_be_put_into_ffmpegs_order_goes_to_the_muxer() {
    let mut script = file_of("ass", subtitle(0), "ass", None);
    assert!(on_the_pipe(&script));

    script.container.irregular_text_line = Some(IrregularTextLine {
        number: 9,
        kind: IrregularLine::FormatLineFfmpegCannotRead,
    });
    assert!(on_the_pipe(&script));
}
