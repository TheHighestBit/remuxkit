use std::path::{Path, PathBuf};

use super::bake_job_tests::rewritten_by_ffmpeg;
use super::bake_tests::VIDEO;
use super::gpu_encode_tests::{TRIAL_SIZE, encode_on, gpu_test_runtime};
use super::tests::{dolby_vision_source_with_tone_by, whole_job_tools};
use crate::encoder_parameters::{EntryState, ParameterTable, TableEntry, ValueKind, table_of};
use crate::error::Error;
use crate::fel::compose_track_tests::DualLayerSource;
use crate::job::{self, JobError, JobOutcome, Verification};
use crate::probe::{self, MediaInfo};
use crate::spec::{
    DolbyVision, DvTarget, FelUse, Intents, RemuxSpec, TrackTransform, VideoCodec, VideoEncode,
    VideoEncoder, VideoIntents,
};
use crate::testing::{
    PQ_COLOUR, dev_tools, expert_encode, gpu_av1_encoders, gpu_encoders, gpu_lock, hevc_source,
};
use crate::tools::Tools;

/// Parameters of a line, each a name and its value
type Parameters = &'static [(&'static str, &'static str)];

/// What a parameter needs beside it on the line to run: the table's
/// ffmpeg encoder, the parameter, and the parameters the sweep adds. A
/// parameter the encode starts with gives way to one of these
const COMPANIONS: &[(&str, &str, Parameters)] = &[
    ("hevc_vulkan", "rc_mode", &[("b", "2M")]),
    (
        "hevc_vulkan",
        "rc_init_occupancy",
        &[("rc_mode", "vbr"), ("b", "2M"), ("bufsize", "4M")],
    ),
    // with B-frames NVENC fails on the first frame it is given [measured]
    ("hevc_nvenc", "zerolatency", &[("bf", "0")]),
    // NVENC refuses it beside B-frames
    ("hevc_nvenc", "weighted_pred", &[("bf", "0")]),
    // the padding is written in `cbr` alone
    ("hevc_nvenc", "cbr_padding", &[("rc", "cbr"), ("b", "2M")]),
    // x265 takes it beside a bit rate and a rate buffer alone
    (
        "libx265",
        "strict-cbr",
        &[
            ("bitrate", "2000"),
            ("vbv-maxrate", "2000"),
            ("vbv-bufsize", "4000"),
        ],
    ),
    // SVT-AV1 takes a bit rate in `vbr` and `cbr` alone
    ("libsvtav1", "tbr", &[("rc", "vbr")]),
    ("libsvtav1", "b", &[("rc", "vbr")]),
    // SVT-AV1 holds a GOP to the bit rate in `vbr` alone
    ("libsvtav1", "gop-constraint-rc", &[("rc", "vbr")]),
];

/// The value the sweep gives a parameter in place of the one it would
/// pick: the table's ffmpeg encoder, the parameter, and the value
const VALUES: &[(&str, &str, &str)] = &[
    // a buffer of one frame is too small for the B-frames of the preset.
    // NVENC then writes a VPS that `hevc_metadata` refuses [measured]
    ("hevc_nvenc", "dpb_size", "4"),
    // the level beside `auto` is too low for the picture
    ("hevc_nvenc", "level", "5.1"),
    // at 0 every frame is an I-frame, and x265 states an intra profile in
    // the stream. Verify reports that profile [measured]
    ("libx265", "g", "48"),
    // x265 takes no fewer than one reference frame
    ("libx265", "refs", "4"),
    // x265 turns 1 back into 0
    ("libx265", "scale-factor", "2"),
    // the level beside the default is too low for the picture
    ("libsvtav1", "level", "40"),
    // ffmpeg warns of a bit rate of 1
    ("libsvtav1", "b", "2M"),
    // on an Arm processor SVT-AV1 has no plain C code for some of its
    // routines, and `c` stops it as it starts [measured]
    #[cfg(target_arch = "aarch64")]
    ("libsvtav1", "asm", "neon"),
];

/// The parameters the sweep does not run: the table's ffmpeg encoder and
/// the parameter
const LEFT_OUT: &[(&str, &str)] = &[
    // NVENC fails on a frame that carries the record x265 leaves of its
    // settings [measured], and x265 wrote every source of the sweep
    ("hevc_nvenc", "udu_sei"),
    // x265 takes it with `keyint` at 1 alone, where it states an intra
    // profile that verify reports [measured]
    ("libx265", "cra-nal"),
    // on a picture that is not PQ x265 turns it off with an error line,
    // and the job ends with a warning of it [measured]
    ("libx265", "hdr10-opt"),
    ("libx265", "hdr-opt"),
    // turned off, the output holds no light level, as the line asks.
    // Verify reports the source's as lost [measured]
    ("libx265", "cll"),
];

/// The parameters an encoder refuses on a source of the sweep, in the
/// trial ahead of the job: the table's ffmpeg encoder, the parameter, and
/// a part of the encoder's reason. Any other refusal is a fault of the
/// sweep, and so is a parameter of these that no trial refuses
const REFUSED: &[(&str, &str, &str)] = &[
    // SVT-AV1 encodes 4:2:0 alone, and each profile but `main` holds more
    ("libsvtav1", "profile", "requires 4:4:4 color format"),
    // an RTX 3090 cuts no HEVC slices by their size [measured]
    (
        "hevc_nvenc",
        "max_slice_size",
        "Byte based slice encoding is not supported",
    ),
    // an integrated Radeon refuses it on a 10-bit picture [measured]
    ("hevc_amf", "preanalysis", "encoder->Init() failed"),
    // VideoToolbox takes `low_delay` beside a bit rate and no `q`, and the
    // line of the sweep starts with a `q` [measured]
    (
        "hevc_videotoolbox",
        "flags",
        "Doesn't support automatic bitrate in low_delay mode",
    ),
];

/// A source the sweep encodes
struct Source {
    name: &'static str,
    file: PathBuf,
    probe: MediaInfo,
    /// Whether the job bakes the source's FEL into the picture
    has_fel: bool,
}

/// The static HDR10 values of the sweep's HDR10 source, as x265 takes them
const STATIC_HDR10: &str = "master-display=G(13250,34500)B(7500,3000)R(34000,16000)\
                            WP(15635,16450)L(10000000,50):max-cll=1000,400";

/// The three sources of a sweep, written into `dir`: an 8-bit SDR
/// picture, a 10-bit HDR10 picture with Dolby Vision of profile 8 and
/// HDR10+, and a Dolby Vision source of profile 7 with a FEL. `size` is
/// the width and height of a GPU sweep's pictures. `None` leaves each
/// source at its own small size
fn sources(
    runtime: &tokio::runtime::Runtime,
    tools: &Tools,
    dir: &Path,
    size: Option<(usize, usize)>,
) -> Vec<Source> {
    let scale = size.map(|(width, height)| format!("scale={width}:{height}"));
    let scale: Vec<&str> = scale.iter().map(String::as_str).collect();
    let folder = |name: &str| {
        let folder = dir.join(name);
        std::fs::create_dir(&folder).unwrap();
        folder
    };

    let sdr = folder("sdr").join("source.mkv");
    let to_8_bits = [&scale[..], &["format=yuv420p"]].concat();
    hevc_source(&tools.ffmpeg, &to_8_bits, &[], &sdr);

    let hdr10 = [&scale[..], &[PQ_COLOUR]].concat();
    let dolby_vision = dolby_vision_source_with_tone_by(
        tools,
        &folder("dolby-vision"),
        &hdr10,
        &["-x265-params", STATIC_HDR10],
    );

    let fel = folder("fel");
    let written = match size {
        Some(size) => DualLayerSource::write_sized(&tools.ffmpeg, &fel, size),
        None => DualLayerSource::write(&tools.ffmpeg, &fel),
    };
    let fel = rewritten_by_ffmpeg(&tools.ffmpeg, &written);

    let source = |name, file: PathBuf, has_fel| {
        let probe = runtime.block_on(probe::probe_with(tools, &file)).unwrap();

        Source {
            name,
            file,
            probe,
            has_fel,
        }
    };

    vec![
        source("8-bit SDR", sdr, false),
        source("HDR10 with Dolby Vision 8 and HDR10+", dolby_vision, false),
        source("a FEL bake", fel, true),
    ]
}

/// `text` as a number, where it is one. ffmpeg writes a default as
/// `2M` or `128k`
fn number_of(text: &str) -> Option<f64> {
    let (digits, times) = match text.as_bytes().last()? {
        b'k' => (&text[..text.len() - 1], 1e3),
        b'M' => (&text[..text.len() - 1], 1e6),
        b'G' => (&text[..text.len() - 1], 1e9),
        _ => (text, 1.0),
    };

    digits.parse::<f64>().ok().map(|number| number * times)
}

/// A value of `entry` that is not its default: the other state of a
/// switch, a number beside the default inside the range, the first named
/// value that is not the default, a text's example. `None` where the
/// table gives no such value
fn value_off_the_default(entry: &TableEntry) -> Option<String> {
    let default = entry.default.as_deref();
    let default_number = default.and_then(number_of);

    match entry.kind.as_ref()? {
        ValueKind::Switch => {
            let is_on = matches!(default, Some("1" | "true"));

            Some(if is_on { "0" } else { "1" }.to_owned())
        }
        ValueKind::Whole { min, max, .. } => {
            let default = default_number.map(|number| number as i64);
            let beside = default.map(|number| [number.checked_add(1), number.checked_sub(1)]);
            let candidates = (beside.into_iter().flatten().flatten())
                .chain([*min, *max].into_iter().flatten())
                .chain([1, 0]);
            let fits = |number: &i64| {
                min.is_none_or(|min| *number >= min)
                    && max.is_none_or(|max| *number <= max)
                    && Some(*number) != default
            };

            candidates
                .into_iter()
                .find(fits)
                .map(|number| number.to_string())
        }
        ValueKind::Decimal { min, max } => {
            let beside = default_number.map(|number| [number + 1.0, number - 1.0]);
            let candidates = (beside.into_iter().flatten())
                .chain([*min, *max].into_iter().flatten())
                .chain([1.0, 0.0]);
            let fits = |number: &f64| {
                min.is_none_or(|min| *number >= min)
                    && max.is_none_or(|max| *number <= max)
                    && Some(*number) != default_number
            };

            candidates
                .into_iter()
                .find(fits)
                .map(|number| number.to_string())
        }
        ValueKind::Choice { values } => {
            let named_default = (values.iter()).find(|value| Some(value.value.as_str()) == default);
            let number_of_default = named_default.and_then(|value| value.number);
            // two names of one number are one value
            let is_default = |value: &&crate::encoder_parameters::NamedValue| {
                let number = value.number.map(|number| number.to_string());

                Some(value.value.as_str()) == default
                    || number.as_deref() == default
                    || (value.number.is_some() && value.number == number_of_default)
            };

            (values.iter().find(|value| !is_default(value))).map(|value| value.value.clone())
        }
        ValueKind::Flags { values } => values.first().map(|value| format!("+{}", value.value)),
        ValueKind::Text => entry.example.clone(),
    }
}

/// The line that sets `name` to `value` among the parameters `encode`
/// starts with, and `companions` after them. A parameter the encode
/// starts with takes the value in its place
fn line_with(
    encode: &VideoEncode,
    name: &str,
    value: &str,
    companions: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut line: Vec<(String, String)> = (encode.parameters().iter())
        .filter(|parameter| companions.iter().all(|(name, _)| parameter.name != *name))
        .map(|parameter| (parameter.name.clone(), parameter.value.clone()))
        .collect();
    match line.iter_mut().find(|(started, _)| started == name) {
        Some(started) => started.1 = value.to_owned(),
        None => line.push((name.to_owned(), value.to_owned())),
    }

    let companions =
        (companions.iter()).map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
    line.extend(companions);

    line
}

/// The job that writes `source` into `output` with its video encoded by
/// `encode`. A source with a FEL is baked, and its RPUs written at 8.1
fn job_of(source: &Source, output: &Path, encode: &VideoEncode) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(&source.probe, &source.file, output);
    let intents = match source.has_fel {
        true => VideoIntents {
            encode: Some(VideoEncode {
                fel: Some(FelUse::Composed),
                ..encode.clone()
            }),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
        },
        false => VideoIntents {
            encode: Some(encode.clone()),
            ..VideoIntents::default()
        },
    };
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(intents),
    }];

    spec
}

/// How the job of one parameter went on one source
#[derive(Debug, PartialEq)]
enum Run {
    /// It succeeded without a warning and verified clean
    Clean,
    /// The trial of the line was refused, ahead of the job's first step.
    /// It holds the trial's reasons
    RefusedByItsTrial(Vec<String>),
    Fault(String),
}

/// Runs the job of `spec`
fn run(runtime: &tokio::runtime::Runtime, tools: &Tools, spec: &RemuxSpec) -> Run {
    let (events, report) = runtime.block_on(async {
        let mut running = job::run(tools, spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }

        (events, running.wait().await)
    });
    let said = || {
        let lines = events.iter().filter_map(|event| match event {
            job::JobEvent::Warning(line) | job::JobEvent::Error(line) => Some(line.as_str()),
            _ => None,
        });

        lines.collect::<Vec<_>>().join(" | ")
    };

    match report {
        Err(Error::Job(JobError::ParameterTrial { reasons, .. })) => {
            Run::RefusedByItsTrial(reasons)
        }
        Err(error) => {
            let error = error.to_string();
            let start: Vec<&str> = error.split("; ").take(3).collect();

            Run::Fault(format!("the job failed: {}", start.join("; ")))
        }
        Ok(report) if report.outcome != JobOutcome::Success => {
            Run::Fault(format!("the job warned: {}", said()))
        }
        Ok(report) => match report.verification {
            Verification::Clean => Run::Clean,
            other => Run::Fault(format!("verify: {other:?}")),
        },
    }
}

/// Runs each parameter a line may set in the table of `encoder` for
/// `codec` through a job on each of `sources`, alone beside the
/// parameters an encode starts with, at a value that is not its default.
/// Returns a line for each run that did not succeed and verify clean, and
/// for each parameter the table gives no value to try. A run whose trial
/// was refused for the reason `REFUSED` gives is no such line: it is
/// printed. A parameter of `REFUSED` that no trial refused is such a line
fn swept(
    runtime: &tokio::runtime::Runtime,
    tools: &Tools,
    (codec, encoder): (VideoCodec, VideoEncoder),
    sources: &[Source],
    dir: &Path,
) -> Vec<String> {
    let table: &ParameterTable = table_of(codec, encoder).expect("the encoder has a table");
    let ffmpeg_encoder = encoder
        .ffmpeg_encoder(codec)
        .expect("the encoder has the codec");
    let started = encode_on(encoder, codec);
    let settable = (table.parameters.iter()).filter(|entry| {
        matches!(entry.state, EntryState::Open | EntryState::FilledIn)
            && entry.is_on_this_platform()
            && !LEFT_OUT.contains(&(ffmpeg_encoder, entry.name.as_str()))
    });

    let mut faults = Vec::new();
    let mut refused = Vec::new();
    for (index, entry) in settable.enumerate() {
        let name = entry.name.as_str();
        let of_this =
            |(table, parameter): (&str, &str)| table == ffmpeg_encoder && parameter == name;
        let given = (VALUES.iter()).find(|(table, parameter, _)| of_this((table, parameter)));
        let value = match given {
            Some((_, _, value)) => Some((*value).to_owned()),
            None => value_off_the_default(entry),
        };
        let Some(value) = value else {
            faults.push(format!(
                "{ffmpeg_encoder} {name}: the table gives no value to try"
            ));
            continue;
        };

        let companions = (COMPANIONS.iter())
            .find(|(table, parameter, _)| of_this((table, parameter)))
            .map_or(&[][..], |(_, _, companions)| companions);
        let line = line_with(&started, name, &value, companions);
        let line: Vec<(&str, &str)> = (line.iter())
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let encode = expert_encode(&started, &line);

        let expected = (REFUSED.iter())
            .find(|(table, parameter, _)| of_this((table, parameter)))
            .map(|(_, _, reason)| *reason);
        let mut was_refused = false;
        for source in sources {
            let output = dir.join(format!("{ffmpeg_encoder}-{index}-{}.mkv", source.has_fel));
            let spec = job_of(source, &output, &encode);
            let fault = match run(runtime, tools, &spec) {
                Run::Clean => None,
                Run::RefusedByItsTrial(reasons) => {
                    let is_expected = expected
                        .is_some_and(|part| reasons.iter().any(|reason| reason.contains(part)));
                    was_refused |= is_expected;
                    match is_expected {
                        true => {
                            refused.push(format!("{name}={value} on {}", source.name));
                            None
                        }
                        false => Some(format!("refused in the trial: {}", reasons.join("; "))),
                    }
                }
                Run::Fault(fault) => Some(fault),
            };
            if let Some(fault) = fault {
                faults.push(format!(
                    "{ffmpeg_encoder} {name}={value} on {}: {fault}",
                    source.name
                ));
            }

            let _ = std::fs::remove_file(&output);
        }

        if expected.is_some() && !was_refused {
            faults.push(format!(
                "{ffmpeg_encoder} {name}={value}: no trial refused it"
            ));
        }
    }

    eprintln!(
        "{ffmpeg_encoder} refused in the trial: {}",
        refused.join(", ")
    );

    faults
}

/// Each parameter a line may set in x265's table runs through a job
/// alone, at a value that is not its default: on an 8-bit SDR source, on a
/// source with Dolby Vision and HDR10+, and in a bake of a FEL. Each job
/// succeeds and verifies clean, but for the parameters of `REFUSED`
#[test]
#[ignore = "runs several hundred encodes"]
fn each_parameter_a_line_may_set_in_x265s_table_runs_through_a_job() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let sources = sources(&runtime, &tools, dir.path(), None);

    let cpu = (VideoCodec::Hevc, VideoEncoder::Cpu);
    let faults = swept(&runtime, &tools, cpu, &sources, dir.path());
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// Each parameter a line may set in SVT-AV1's table runs through a job
/// alone, at a value that is not its default: on an 8-bit SDR source, on a
/// source with Dolby Vision and HDR10+, and in a bake of a FEL. Each job
/// succeeds and verifies clean, but for the parameters of `REFUSED`
#[test]
#[ignore = "runs several hundred encodes"]
fn each_parameter_a_line_may_set_in_svt_av1s_table_runs_through_a_job() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let sources = sources(&runtime, &tools, dir.path(), None);

    let cpu = (VideoCodec::Av1, VideoEncoder::Cpu);
    let faults = swept(&runtime, &tools, cpu, &sources, dir.path());
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// Runs on a GPU. `REMUXKIT_GPU_ENCODERS` names the encoders whose HEVC
/// this machine has, and `REMUXKIT_GPU_AV1_ENCODERS` those whose AV1. Each
/// parameter a line may set in the table of each runs through a job
/// alone, at a value that is not its default: on an 8-bit SDR source, on a
/// source with Dolby Vision and HDR10+, and in a bake of a FEL. Each job
/// succeeds and verifies clean, but for the parameters of `REFUSED`
#[test]
#[ignore = "needs a GPU"]
fn gpu_each_parameter_a_line_may_set_in_a_gpu_encoders_table_runs_through_a_job() {
    let hevc = (gpu_encoders().into_iter()).map(|encoder| (VideoCodec::Hevc, encoder));
    let av1 = (gpu_av1_encoders().into_iter()).map(|encoder| (VideoCodec::Av1, encoder));
    let encoders: Vec<(VideoCodec, VideoEncoder)> = hevc.chain(av1).collect();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let sources = sources(&runtime, &tools, dir.path(), Some(TRIAL_SIZE));

    let mut faults = Vec::new();
    for encoder in encoders {
        faults.extend(swept(&runtime, &tools, encoder, &sources, dir.path()));
    }

    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// x265 records each zone of a line in the settings it writes into the
/// track's entry, in 67 bytes where the zone has a bit rate. The room of
/// an entry without zones holds 84 of them [measured]
#[test]
fn an_x265_line_of_many_zones_runs_through_a_job() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let file = dir.path().join("source.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &file);
    let probe = runtime.block_on(probe::probe_with(&tools, &file)).unwrap();
    let source = Source {
        name: "10-bit SDR",
        file,
        probe,
        has_fel: false,
    };

    let zones: Vec<String> = (0..400)
        .map(|zone| format!("{},{},b=0.9", zone * 10, zone * 10 + 9))
        .collect();
    let started = encode_on(VideoEncoder::Cpu, VideoCodec::Hevc);
    let line = line_with(&started, "zones", &zones.join("/"), &[]);
    let line: Vec<(&str, &str)> = (line.iter())
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let encode = expert_encode(&started, &line);

    let spec = job_of(&source, &dir.path().join("output.mkv"), &encode);
    assert_eq!(run(&runtime, &tools, &spec), Run::Clean);
}
