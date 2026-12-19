use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use super::bake::bake_args;
use super::encode_args::{EncodeInput, EncodeOutput, EncodedTrack, encode_args, known_siting};
use super::encoded_frame_rate;
use super::hardware::{ended_by_crash, step_encoder};
use super::log::{LogLine, error_message};
use crate::backends::blocking_spawn_child;
use crate::job::JobError;
use crate::probe::VideoTrack;
use crate::spec::{TrackRef, VideoEncode, VideoEncoder};
use crate::static_hdr10::StaticHdr10;
use crate::tools::ToolProgram;

/// How many frames a trial encodes
const TRIAL_FRAMES: u64 = 2;

/// How long a trial may take. x265 at `placebo` encodes two frames of
/// 3840×2160 in under two seconds
const TRIAL_TIMEOUT: Duration = Duration::from_secs(120);

/// How often a trial's wait looks at the clock and the cancel flag
const TRIAL_POLL: Duration = Duration::from_millis(20);

/// Ahead of a trial's own arguments: no prompt and no banner, and the log
/// down to its warnings with the level of each
const TRIAL_GLOBAL: [&str; 5] = [
    "-nostdin",
    "-hide_banner",
    "-v",
    "level+warning",
    "-nostats",
];

/// The pixel format of a trial's frames for a track whose own is unknown
const UNKNOWN_PIXEL_FORMAT: &str = "yuv420p10le";

/// The bytes of one sample of the frames a bake composes. They are 12-bit
/// 4:2:0, each sample in two bytes. A trial feeds a bake's encode frames
/// of that format
const COMPOSED_BYTES_PER_SAMPLE: u64 = 2;

/// How a warning or an error starts that x265 or SVT-AV1 prints itself.
/// Such a line has no level tag of ffmpeg's
const LIBRARY_LINES: [(&str, bool); 5] = [
    ("x265 [warning]: ", false),
    ("x265 [error]: ", true),
    ("Svt[warn]: ", false),
    ("Svt[error]: ", true),
    ("Svt[fatal]: ", true),
];

/// How a warning of ffmpeg's starts that says x265 or SVT-AV1 was not
/// given a parameter. The encode goes on without it. x265's wrapper has
/// one line for a name and one for a value, SVT-AV1's has one for both
const LEFT_OUT_BY_A_LIBRARY: [&str; 3] = [
    "Unknown option: ",
    "Invalid value for ",
    "Error parsing option ",
];

/// How ffmpeg's warning starts and goes on for an option that no encoder
/// of the run took. The encode goes on without it
const OPTION_NOT_USED: (&str, &str) = ("Codec AVOption ", " has not been used for any stream");

/// What a trial says of a line that does not fit a command line. Windows
/// takes 32,767 characters
const TOO_LONG: &str = "the parameters are too long for a command line";

/// How the job writes the encode a trial opens
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TriedOutput {
    /// A container, as an encode writes that reads its track. It holds the
    /// static HDR10 values the job gives the encode
    /// (`EncodedTrack::Video::written_hdr10`)
    Container { written_hdr10: Option<StaticHdr10> },
    /// A bare stream, as a bake writes. It holds the static HDR10 values
    /// of the baked track
    BareStream { hdr10: StaticHdr10 },
}

/// An encode of a job whose parameters a line gives
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TriedEncode {
    pub(crate) track: TrackRef,
    pub(crate) encode: VideoEncode,
    /// The source track as the job reads it
    pub(crate) source: VideoTrack,
    pub(crate) output: TriedOutput,
}

/// What the trial of an encode's parameters found
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParameterTrial {
    /// The encoder took every parameter and encoded. `notes` holds the
    /// warnings and the errors the encoder printed on the way
    Passed { notes: Vec<String> },
    /// The encoder did not open, did not encode, or was not given a
    /// parameter. `reasons` holds the lines that say why
    Refused { reasons: Vec<String> },
}

/// Opens the encoder of `tried` with the encode's own arguments, and
/// encodes two black frames. The frames have the size, the format and the
/// colour of the source's, and the frame rate ffmpeg encodes the source
/// at. The output is of the kind the job writes, and is thrown away. A GPU encoder runs on the GPU
/// `encode_gpus` names for it, as the job's step picks it.
///
/// The trial is refused when ffmpeg fails, and when ffmpeg says that it
/// left a parameter out. Fails with `JobError::EncodeGpu` when no GPU
/// encodes the codec, and with `JobError::Cancelled` once `cancel` is set
pub(crate) fn try_encode(
    ffmpeg: &ToolProgram,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
    tried: &TriedEncode,
    cancel: &AtomicBool,
) -> Result<ParameterTrial, JobError> {
    let encoder = tried.encode.codec_encoder();
    let resolved = step_encoder(ffmpeg, encode_gpus, encoder, cancel)?;
    // a bake's stream goes into a folder that lasts as long as the trial
    let (_scratch, args, fed_bytes) = match tried.output {
        TriedOutput::Container { written_hdr10 } => {
            (None, container_trial_args(tried, written_hdr10), 0)
        }
        TriedOutput::BareStream { hdr10 } => {
            let scratch = tempfile::tempdir().map_err(JobError::EncodeIo)?;
            let args = bake_trial_args(tried, hdr10, &scratch.path().join("stream"));
            let fed_bytes = TRIAL_FRAMES * composed_frame_bytes(&tried.source);

            (Some(scratch), args, fed_bytes)
        }
    };
    let args = resolved.with_vulkan_quality_level(&args);

    let mut command = ffmpeg.blocking_command();
    command
        .args(TRIAL_GLOBAL)
        .args(&resolved.device_args)
        .args(args);
    let ended = match run(command, fed_bytes, cancel, TRIAL_TIMEOUT) {
        Ok(ended) => ended,
        Err(Stopped::Cancelled) => return Err(JobError::Cancelled),
        Err(Stopped::TimedOut) => {
            let reason = format!(
                "the encoder did not encode {TRIAL_FRAMES} frames in {} seconds",
                TRIAL_TIMEOUT.as_secs()
            );
            return Ok(ParameterTrial::Refused {
                reasons: vec![reason],
            });
        }
        Err(Stopped::NotStarted(error)) if is_too_long(&error) => {
            return Ok(ParameterTrial::Refused {
                reasons: vec![TOO_LONG.to_owned()],
            });
        }
        Err(Stopped::NotStarted(error)) => return Err(JobError::EncodeIo(error)),
    };
    let ffmpeg_encoder = (encoder.encoder.ffmpeg_encoder(encoder.codec)).unwrap_or_default();
    let log = TrialLog::read(&ended.log, ffmpeg_encoder);
    let crashed = ended_by_crash(ended.status);

    Ok(log.verdict(ended.status.success(), crashed))
}

/// The arguments of the trial of `tried`, an encode that reads its track,
/// after the global ones and the GPU's. They are the job's arguments for
/// the encode, reading a lavfi graph's frames and writing its container to
/// stdout. `written_hdr10` holds the static HDR10 values the job gives the
/// encode
fn container_trial_args(tried: &TriedEncode, written_hdr10: Option<StaticHdr10>) -> Vec<OsString> {
    let frames = generated_frames(&tried.source);
    let track = EncodedTrack::Video {
        // the graph's one stream
        stream: 0,
        encode: tried.encode.clone(),
        source: &tried.source,
        written_hdr10,
        first_frame_shift_nanos: 0,
    };
    let outputs = [EncodeOutput::Stdout {
        tracks: vec![track],
    }];

    encode_args(&EncodeInput::Generated(&frames), &outputs)
}

/// The arguments of the trial of `tried`, a bake, after the global ones
/// and the GPU's. They are the job's arguments for the bake's encode,
/// which reads composed frames on stdin and writes its bare stream to
/// `stream`. `hdr10` holds the static HDR10 values of the baked track
fn bake_trial_args(tried: &TriedEncode, hdr10: StaticHdr10, stream: &Path) -> Vec<OsString> {
    let measured = false;

    bake_args(&tried.encode, &tried.source, hdr10, measured, stream)
}

/// The lavfi graph of the frames a trial encodes in place of the decoded
/// frames of `source`. They are black. They have the size ffmpeg decodes
/// the track to, the track's pixel format and the frame rate ffmpeg encodes
/// it at. ffprobe reads a frame rate in the thousands for a track of a
/// variable frame rate, and SVT-AV1 opens at up to 480 frames a second.
/// The frames state the colour and the siting the track declares. x265
/// turns `hdr10-opt` off on frames that state no colour
fn generated_frames(source: &VideoTrack) -> String {
    let (width, height) = source.shown_size();
    let rate = encoded_frame_rate(source).filter(|rate| rate.num > 0 && rate.den > 0);
    let rate = rate.map(|rate| format!(":r={rate}")).unwrap_or_default();
    let format = source.pix_fmt.as_deref().unwrap_or(UNKNOWN_PIXEL_FORMAT);
    let colour = [
        (
            "color_primaries",
            source.declared_colour(|colour| &colour.primaries),
        ),
        (
            "color_trc",
            source.declared_colour(|colour| &colour.transfer),
        ),
        (
            "colorspace",
            source.declared_colour(|colour| &colour.matrix),
        ),
        ("range", source.declared_colour(|colour| &colour.range)),
        ("chroma_location", known_siting(source)),
    ];
    let stated: Vec<String> = (colour.into_iter())
        .filter_map(|(param, value)| Some(format!("{param}={}", value?)))
        .collect();

    let mut filters = vec![
        format!("color=black:s={width}x{height}{rate}"),
        format!("trim=end_frame={TRIAL_FRAMES}"),
        format!("format={format}"),
    ];
    if !stated.is_empty() {
        filters.push(format!("setparams={}", stated.join(":")));
    }

    filters.join(",")
}

/// The bytes of one composed frame of `source`: its whole coded picture
/// in 4:2:0, at two bytes a sample
fn composed_frame_bytes(source: &VideoTrack) -> u64 {
    let (width, height) = (u64::from(source.width), u64::from(source.height));
    let chroma = width.div_ceil(2) * height.div_ceil(2);

    (width * height + 2 * chroma) * COMPOSED_BYTES_PER_SAMPLE
}

/// Why a trial's ffmpeg gave no log
enum Stopped {
    Cancelled,
    TimedOut,
    NotStarted(std::io::Error),
}

/// How a trial's ffmpeg ended
struct Ended {
    status: ExitStatus,
    log: String,
}

/// Runs `command`, a trial's ffmpeg, and reads its log. Its stdin gets
/// `fed_bytes` bytes of zeros, the samples of frames. Its stdout is thrown
/// away. The run stops once `cancel` is set, and once it outlasts `limit`
fn run(
    mut command: std::process::Command,
    fed_bytes: u64,
    cancel: &AtomicBool,
    limit: Duration,
) -> Result<Ended, Stopped> {
    let stdin = match fed_bytes {
        0 => Stdio::null(),
        _ => Stdio::piped(),
    };
    command
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = blocking_spawn_child(&mut command).map_err(Stopped::NotStarted)?;
    // written and read on threads, so a full pipe cannot stall ffmpeg. A
    // write that fails leaves the run to fail. Dropping stdin ends ffmpeg's
    // input
    if let Some(mut stdin) = child.stdin.take() {
        thread::spawn(move || {
            let zeros = [0u8; 64 * 1024];
            let mut left = fed_bytes;
            while left > 0 {
                let chunk = left.min(zeros.len() as u64) as usize;
                if stdin.write_all(&zeros[..chunk]).is_err() {
                    break;
                }
                left -= chunk as u64;
            }
        });
    }
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let reader = thread::spawn(move || {
        let mut log = Vec::new();
        let _ = stderr.read_to_end(&mut log);

        log
    });

    let started = Instant::now();
    let stopped = loop {
        if cancel.load(Relaxed) {
            break Err(Stopped::Cancelled);
        }

        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() > limit => break Err(Stopped::TimedOut),
            Ok(None) => thread::sleep(TRIAL_POLL),
            // a wait that fails stops ffmpeg too, rather than leave it
            // running
            Err(error) => break Err(Stopped::NotStarted(error)),
        }
    };
    if stopped.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }

    let log = reader.join().unwrap_or_default();

    Ok(Ended {
        status: stopped?,
        log: String::from_utf8_lossy(&log).into_owned(),
    })
}

/// Whether `error`, of a child that did not start, says that its command
/// line was too long
fn is_too_long(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    let too_long = windows_sys::Win32::Foundation::ERROR_FILENAME_EXCED_RANGE as i32;
    #[cfg(not(windows))]
    let too_long = libc::E2BIG;

    error.raw_os_error() == Some(too_long)
}

/// A warning or an error the encoder printed
#[derive(Debug, PartialEq)]
struct Note {
    text: String,
    is_error: bool,
    /// Whether x265 or SVT-AV1 printed it itself. Any other comes through
    /// ffmpeg's log
    of_library: bool,
}

/// What a trial's log holds
#[derive(Debug, Default, PartialEq)]
struct TrialLog {
    /// The warnings and the errors the encoder printed, each once
    notes: Vec<Note>,
    /// ffmpeg's lines that say a parameter was left out
    left_out: Vec<String>,
    /// The first error line of anything but the encoder. It says what
    /// failed, and the later ones follow from it
    first_ffmpeg_error: Option<String>,
}

impl TrialLog {
    /// What `log` holds, the log of a trial of `ffmpeg_encoder` at
    /// `level+warning`. A line of the encoder's own names the encoder as
    /// its only context. x265 and SVT-AV1 print their lines themselves
    fn read(log: &str, ffmpeg_encoder: &str) -> TrialLog {
        let mut read = TrialLog::default();
        for line in log.lines().map(str::trim) {
            let of_library = (LIBRARY_LINES.iter())
                .find_map(|(start, is_error)| Some((line.strip_prefix(start)?, *is_error)));
            if let Some((text, is_error)) = of_library {
                read.note(text, is_error, true);
                continue;
            }

            let Some(parsed) = LogLine::parse(line) else {
                continue;
            };
            let message = parsed.message.trim();
            let own = parsed.contexts == [ffmpeg_encoder];
            let is_error = matches!(parsed.level, "error" | "fatal" | "panic");
            let (not_used, goes_on) = OPTION_NOT_USED;
            let option_not_used = (message.strip_prefix(not_used))
                .and_then(|rest| rest.split_once(goes_on))
                .map(|(option, _)| format!("{not_used}{option}{goes_on}"));
            let left_out_by_a_library =
                own && (LEFT_OUT_BY_A_LIBRARY.iter()).any(|start| message.starts_with(start));
            if let Some(not_used) = option_not_used {
                read.left_out.push(not_used);
            } else if left_out_by_a_library {
                read.left_out.push(message.to_owned());
            } else if own && (is_error || parsed.level == "warning") {
                read.note(message, is_error, false);
            } else if is_error {
                (read.first_ffmpeg_error).get_or_insert_with(|| error_message(line));
            }
        }

        read
    }

    /// Keeps `text`, a line of the encoder's, unless it is kept already
    fn note(&mut self, text: &str, is_error: bool, of_library: bool) {
        let text = text.trim();
        if self.notes.iter().any(|kept| kept.text == text) {
            return;
        }

        self.notes.push(Note {
            text: text.to_owned(),
            is_error,
            of_library,
        });
    }

    /// The trial's outcome. `succeeded` says whether ffmpeg exited with 0,
    /// and `crashed` whether a crash ended it. A run that left a parameter
    /// out is refused with the lines that say so. A run that failed is
    /// refused with the encoder's errors. A GPU encoder says in the
    /// warning before its first error why it fails, so that warning comes
    /// first. Where the encoder printed no error, its warnings and
    /// ffmpeg's own first error stand in
    fn verdict(self, succeeded: bool, crashed: bool) -> ParameterTrial {
        let texts = |notes: &[Note]| -> Vec<String> {
            notes.iter().map(|note| note.text.clone()).collect()
        };
        if succeeded && self.left_out.is_empty() {
            return ParameterTrial::Passed {
                notes: texts(&self.notes),
            };
        }

        let mut reasons = self.left_out;
        if succeeded {
            return ParameterTrial::Refused { reasons };
        }

        if crashed {
            reasons.push("the encoder crashed".to_owned());
        }

        match self.notes.iter().position(|note| note.is_error) {
            Some(first_error) => {
                let before = first_error.checked_sub(1).map(|at| &self.notes[at]);
                let why = before.filter(|note| !note.of_library);
                reasons.extend(why.map(|note| note.text.clone()));
                let errors = self.notes.iter().filter(|note| note.is_error);
                reasons.extend(errors.map(|note| note.text.clone()));
            }
            None => {
                reasons.extend(texts(&self.notes));
                reasons.extend(self.first_ffmpeg_error);
            }
        }
        if reasons.is_empty() {
            reasons.push("ffmpeg failed and said nothing".to_owned());
        }

        ParameterTrial::Refused { reasons }
    }
}

#[cfg(test)]
mod tests {
    use super::super::encode_args::tests::{strs, uhd_picture, x265};
    use super::*;
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Rational};
    use crate::spec::X265Preset;
    use crate::static_hdr10::tests::P3_1000_HDR10;
    use crate::testing::ffmpeg;

    const VIDEO: TrackRef = TrackRef::input(0);

    /// A 3840×2160 track at 24000/1001 frames a second, whose stream is PQ
    /// in BT.2020 with its chroma at the top left
    fn pq_picture() -> VideoTrack {
        let colour = ColorInfo {
            primaries: Some("bt2020".to_owned()),
            transfer: Some("smpte2084".to_owned()),
            matrix: Some("bt2020nc".to_owned()),
            range: Some("tv".to_owned()),
        };

        VideoTrack {
            pix_fmt: Some("yuv420p10le".to_owned()),
            frame_rate: Some(Rational {
                num: 24000,
                den: 1001,
            }),
            chroma_location: Some("topleft".to_owned()),
            bitstream: Some(BitstreamInfo {
                color: colour,
                ..BitstreamInfo::default()
            }),
            ..uhd_picture()
        }
    }

    fn passed(notes: &[&str]) -> ParameterTrial {
        ParameterTrial::Passed {
            notes: notes.iter().map(|note| (*note).to_owned()).collect(),
        }
    }

    fn refused(reasons: &[&str]) -> ParameterTrial {
        ParameterTrial::Refused {
            reasons: reasons.iter().map(|reason| (*reason).to_owned()).collect(),
        }
    }

    #[test]
    fn a_trials_frames_have_the_size_the_rate_the_format_and_the_colour_of_the_tracks() {
        assert_eq!(
            generated_frames(&pq_picture()),
            "color=black:s=3840x2160:r=24000/1001,trim=end_frame=2,format=yuv420p10le,\
             setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:\
             range=tv:chroma_location=topleft"
        );

        // ffmpeg takes the container's crop off the picture it decodes
        let cropped = VideoTrack {
            cropping: Some(ContainerCrop {
                top: 280,
                bottom: 280,
                ..ContainerCrop::default()
            }),
            ..pq_picture()
        };
        assert!(generated_frames(&cropped).starts_with("color=black:s=3840x1600:"));

        let unknown = VideoTrack {
            pix_fmt: None,
            frame_rate: None,
            chroma_location: None,
            bitstream: None,
            ..pq_picture()
        };
        assert_eq!(
            generated_frames(&unknown),
            "color=black:s=3840x2160,trim=end_frame=2,format=yuv420p10le"
        );
    }

    #[test]
    fn the_frames_of_a_track_of_a_variable_frame_rate_run_at_its_average_rate() {
        let rate = |num, den| Some(Rational { num, den });
        let recording = VideoTrack {
            frame_rate: rate(16000, 1),
            average_frame_rate: rate(2997, 100),
            ..pq_picture()
        };
        assert!(generated_frames(&recording).starts_with("color=black:s=3840x2160:r=2997/100,"));

        // an average rate within a tenth of the frame rate is not the
        // rate of the encode
        let film = VideoTrack {
            average_frame_rate: rate(2397, 100),
            ..pq_picture()
        };
        assert!(generated_frames(&film).starts_with("color=black:s=3840x2160:r=24000/1001,"));
    }

    #[test]
    fn an_encode_that_reads_its_track_is_tried_with_its_own_arguments_into_a_container() {
        let encode = x265(18, X265Preset::Slow);
        let source = pq_picture();
        let tried = TriedEncode {
            track: VIDEO,
            encode: encode.clone(),
            source: source.clone(),
            output: TriedOutput::Container {
                written_hdr10: Some(P3_1000_HDR10),
            },
        };
        let args = container_trial_args(&tried, Some(P3_1000_HDR10));

        let frames = generated_frames(&source);
        let made = EncodedTrack::Video {
            stream: 0,
            encode,
            source: &source,
            written_hdr10: Some(P3_1000_HDR10),
            first_frame_shift_nanos: 0,
        };
        let job = encode_args(
            &EncodeInput::Feed,
            &[EncodeOutput::Stdout { tracks: vec![made] }],
        );
        // the job's arguments, but for the input
        let job_input = [
            "-copyts",
            "-drc_scale",
            "0",
            "-f",
            "matroska",
            "-i",
            "pipe:0",
        ];
        assert_eq!(strs(&job)[..job_input.len()], job_input);
        let own = ["-f", "lavfi", "-i", &frames];
        assert_eq!(strs(&args)[..own.len()], own);
        assert_eq!(args[own.len()..], job[job_input.len()..]);
    }

    #[test]
    fn a_bake_is_tried_with_its_own_arguments_on_frames_of_the_composed_format() {
        let encode = x265(18, X265Preset::Slow);
        let source = pq_picture();
        let tried = TriedEncode {
            track: VIDEO,
            encode: encode.clone(),
            source: source.clone(),
            output: TriedOutput::BareStream {
                hdr10: P3_1000_HDR10,
            },
        };
        let stream = Path::new("scratch").join("stream");
        assert_eq!(
            bake_trial_args(&tried, P3_1000_HDR10, &stream),
            bake_args(&encode, &source, P3_1000_HDR10, false, &stream)
        );
        // 3840×2160 of luma and two planes of 1920×1080 of chroma, at two
        // bytes a sample
        let frame_bytes = (3840 * 2160 + 2 * 1920 * 1080) * 2;
        assert_eq!(composed_frame_bytes(&source), frame_bytes);

        let odd = VideoTrack {
            width: 5,
            height: 3,
            ..source
        };
        assert_eq!(composed_frame_bytes(&odd), (15 + 2 * 3 * 2) * 2);
    }

    const X265_WENT_ON: &str = "\
x265 [warning]: --rd-refine disabled, requires RD level > 4 and adaptive quant
x265 [info]: HEVC encoder version 4.3+1-e9b8812
x265 [warning]: Source height < 720p; disabling lookahead-slices
x265 [warning]: Source height < 720p; disabling lookahead-slices
x265 [error]: a line x265 marks as an error, and opens after
";

    #[test]
    fn a_run_that_went_well_passes_with_the_encoders_warnings_and_errors_each_once() {
        let log = TrialLog::read(X265_WENT_ON, "libx265");
        assert_eq!(
            log.verdict(true, false),
            passed(&[
                "--rd-refine disabled, requires RD level > 4 and adaptive quant",
                "Source height < 720p; disabling lookahead-slices",
                "a line x265 marks as an error, and opens after",
            ])
        );

        let nvenc = "[hevc_nvenc @ 000001f1a2b3c4d0] [warning] The selected preset is deprecated\n\
                     [matroska @ 000001f1a2b3c4e0] [warning] a line of the muxer\n";
        assert_eq!(
            TrialLog::read(nvenc, "hevc_nvenc").verdict(true, false),
            passed(&["The selected preset is deprecated"])
        );
    }

    const LEFT_OUT: &str = "\
[libx265 @ 000002b182dcc480] [warning] Invalid value for masking-strength: 500,5,6.
[libx265 @ 000002b182dcc480] [warning] Unknown option: aq-mod.
x265 [warning]: Source height < 720p; disabling lookahead-slices
[out#0/matroska @ 000002b182da4480] [warning] Codec AVOption cq (Set target quality level) has not been used for any stream. The most likely reason is either wrong type (e.g. a video option with no video streams) or that it is a private option of some encoder which was not actually used for any stream.
";

    #[test]
    fn a_parameter_ffmpeg_left_out_refuses_a_run_that_went_well() {
        let log = TrialLog::read(LEFT_OUT, "libx265");
        assert_eq!(
            log.verdict(true, false),
            refused(&[
                "Invalid value for masking-strength: 500,5,6.",
                "Unknown option: aq-mod.",
                "Codec AVOption cq (Set target quality level) has not been used for any stream",
            ])
        );

        let svt_av1 = "[libsvtav1 @ 000001f72fb06fc0] [warning] Error parsing option asm: neon.\n";
        assert_eq!(
            TrialLog::read(svt_av1, "libsvtav1").verdict(true, false),
            refused(&["Error parsing option asm: neon."])
        );
    }

    const REFUSED_BY_SVT_AV1: &str = "\
Svt[warn]: Preset M12 is mapped to M11.
Svt[error]: Invalid tune flag [0 - 6], your input: 99
Svt[warn]: Non-RTC M10+ are meant for automation tooling usage.
[libsvtav1 @ 000001f72fb06fc0] [error] Error setting encoder parameters: bad parameter (0x80001005)
[vost#0:0/libsvtav1 @ 000001f72fb04380] [enc:libsvtav1 @ 000001f72fad1e80] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
";

    const REFUSED_BY_NVENC: &str = "\
[hevc_nvenc @ 000001f1a2b3c4d0] [warning] an earlier warning
[hevc_nvenc @ 000001f1a2b3c4d0] [warning] YUV422P not supported
[hevc_nvenc @ 000001f1a2b3c4d0] [error] No capable devices found
[vost#0:0/hevc_nvenc @ 000001f1a2b3c4e0] [enc:hevc_nvenc @ 000001f1a2b3c4f0] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
";

    #[test]
    fn a_failed_run_is_refused_with_the_encoders_errors_and_a_gpu_encoders_warning_before_them() {
        let svt_av1 = TrialLog::read(REFUSED_BY_SVT_AV1, "libsvtav1");
        assert_eq!(
            svt_av1.verdict(false, false),
            refused(&[
                "Invalid tune flag [0 - 6], your input: 99",
                "Error setting encoder parameters: bad parameter (0x80001005)",
            ])
        );

        let nvenc = TrialLog::read(REFUSED_BY_NVENC, "hevc_nvenc");
        assert_eq!(
            nvenc.verdict(false, false),
            refused(&["YUV422P not supported", "No capable devices found"])
        );
    }

    const REFUSED_BY_A_FILTER: &str = "\
[hevc_vulkan @ 0000020c5a4f2a00] [warning] No bitrate specified!
[hevc_metadata @ 0000020c5a4f2b00] [error] vps_max_num_reorder_pics[i] out of range: 2, but must be in [0,1].
[hevc_metadata @ 0000020c5a4f2b00] [error] Failed to read extradata.
";

    #[test]
    fn a_failed_run_whose_encoder_printed_no_error_takes_its_warnings_and_ffmpegs_first_error() {
        let log = TrialLog::read(REFUSED_BY_A_FILTER, "hevc_vulkan");
        assert_eq!(
            log.verdict(false, false),
            refused(&[
                "No bitrate specified!",
                "[hevc_metadata] vps_max_num_reorder_pics[i] out of range: 2, but must be in [0,1].",
            ])
        );
    }

    #[test]
    fn a_trial_ends_as_cancelled_once_its_job_is() {
        let tried = TriedEncode {
            track: VIDEO,
            encode: x265(18, X265Preset::Slow),
            source: pq_picture(),
            output: TriedOutput::Container {
                written_hdr10: None,
            },
        };
        let cancel = AtomicBool::new(true);
        let ended = try_encode(&ffmpeg(), &BTreeMap::new(), &tried, &cancel);
        assert!(matches!(ended, Err(JobError::Cancelled)), "{ended:?}");
    }

    #[test]
    fn a_run_that_outlasts_its_limit_is_stopped() {
        let mut command = ffmpeg().blocking_command();
        // frames without an end
        let endless = [
            "-f",
            "lavfi",
            "-i",
            "color=black:s=16x16",
            "-f",
            "null",
            "-",
        ];
        command.args(TRIAL_GLOBAL).args(endless);
        let cancel = AtomicBool::new(false);
        let stopped = run(command, 0, &cancel, Duration::from_millis(100));
        assert!(matches!(stopped, Err(Stopped::TimedOut)));
    }

    #[test]
    fn a_crash_is_named_and_a_failure_without_a_word_says_so() {
        let log = TrialLog::read("x265 [info]: HEVC encoder version 4.3\n", "libx265");
        assert_eq!(log.verdict(false, true), refused(&["the encoder crashed"]));

        let silent = TrialLog::read("", "libx265");
        assert_eq!(
            silent.verdict(false, false),
            refused(&["ffmpeg failed and said nothing"])
        );
    }
}
