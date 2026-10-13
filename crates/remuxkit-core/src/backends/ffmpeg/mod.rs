pub(crate) mod bake;
mod crop_detect;
#[cfg(test)]
mod external_ffmpeg_tests;
mod hardware;
mod log;
mod video_encoder_args;

use std::ffi::OsString;
use std::io::{BufRead as _, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

pub(crate) use crop_detect::detect_crop;
pub(crate) use hardware::{
    HardwareDecoder, SOFTWARE_DECODER, device_setup_failed, hardware_decoder,
    platform_decoder_name, vulkan_decode_gpus,
};
pub(crate) use log::Log;
use video_encoder_args::{
    encoder_args, goes_through_hevc_metadata, gpu_colour_args, gpu_frame_filters,
};

use super::{Job, JobHandle, blocking_command, command, pump};
use crate::dovi::StreamFormat;
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};
use crate::probe::{AudioTrack, ColorInfo, ExtendedSurround, TrackCommon, VideoTrack};
use crate::spec::{
    AudioCodec, AudioEncode, Downmix, Encode, Takes, TrackRef, VideoCodec, VideoEncode,
    VideoEncoder,
};
use crate::tools::Tools;

/// Ahead of a run's own arguments: no prompt and no banner, the log down
/// to its info lines with the level of each, and scratch an earlier run
/// left behind overwritten
const GLOBAL: [&str; 6] = [
    "-nostdin",
    "-hide_banner",
    "-v",
    "level+info",
    "-nostats",
    "-y",
];

/// The chroma sitings by ffprobe's names. zscale and ffmpeg's
/// `-chroma_sample_location` take the same names. A siting's index here is
/// its `chroma_sample_loc_type` in H.265
const KNOWN_SITINGS: [&str; 6] = ["left", "center", "topleft", "top", "bottomleft", "bottom"];

/// After a picture's filters, its frames on stdout in YUV4MPEG2, 10-bit
/// 4:2:0. `-fps_mode passthrough` writes each frame once, none dropped or
/// repeated. `-strict -1` lets YUV4MPEG2 carry 10-bit samples
const FRAMES_ON_STDOUT: [&str; 9] = [
    "-fps_mode",
    "passthrough",
    "-strict",
    "-1",
    "-f",
    "yuv4mpegpipe",
    "-pix_fmt",
    "yuv420p10le",
    "pipe:1",
];

/// After a hardware decode, its frames on stdout raw in P010. A hardware
/// decoder gives P010, so ffmpeg converts nothing. `-avioflags direct`
/// writes each frame in one go
const P010_ON_STDOUT: [&str; 9] = [
    "-fps_mode",
    "passthrough",
    "-f",
    "rawvideo",
    "-pix_fmt",
    "p010le",
    "-avioflags",
    "direct",
    "pipe:1",
];

/// After [`GLOBAL`], the progress blocks on stdout. The copy's ffmpeg
/// runs without them, since its stdout carries the encoded stream
const PROGRESS: [&str; 2] = ["-progress", "pipe:1"];

/// The most pictures a decoder holds back to put them in display order.
/// A stream that starts on an open GOP has at most as many leading
/// frames that no decoder can show
pub(crate) const MOST_REORDERED_FRAMES: u64 = 16;

/// What an encode run reads
pub(crate) enum EncodeInput<'a> {
    File(&'a Path),
    /// One track as a Matroska stream on stdin, which the copy feeds
    Feed,
}

/// One output of an encode run
pub(crate) enum EncodeOutput<'a> {
    Scratch {
        path: &'a Path,
        start_secs: Option<f64>,
        tracks: Vec<EncodedTrack<'a>>,
    },
    /// The encoded tracks the copy keeps, as one Matroska stream on stdout
    Stdout { tracks: Vec<EncodedTrack<'a>> },
    /// One encoded track in a file of its codec's own format
    Extraction {
        path: &'a Path,
        track: EncodedTrack<'a>,
    },
}

/// One encode of a source track
#[derive(Clone, Copy)]
pub(crate) enum EncodedTrack<'a> {
    Audio {
        /// ffmpeg's index of the source track in the input
        stream: u64,
        encode: AudioEncode,
        /// The source track as probed
        source: &'a AudioTrack,
    },
    Video {
        /// ffmpeg's index of the source track in the input
        stream: u64,
        encode: VideoEncode,
        /// The source track as probed
        source: &'a VideoTrack,
    },
}

impl<'a> EncodedTrack<'a> {
    /// The encode, reading its track as stream `stream` of the input
    pub(crate) fn reading_stream(mut self, stream: u64) -> EncodedTrack<'a> {
        let (EncodedTrack::Audio { stream: index, .. } | EncodedTrack::Video { stream: index, .. }) =
            &mut self;
        *index = stream;

        self
    }

    /// The encode the track was asked for
    pub(crate) fn encode(&self) -> Encode {
        match *self {
            EncodedTrack::Audio { encode, .. } => Encode::Audio(encode),
            EncodedTrack::Video { encode, .. } => Encode::Video(encode),
        }
    }

    /// What the probe says of the source track, whatever its kind
    pub(crate) fn source_common(&self) -> &'a TrackCommon {
        match self {
            EncodedTrack::Audio { source, .. } => &source.common,
            EncodedTrack::Video { source, .. } => &source.common,
        }
    }
}

/// The arguments of one run that reads `input` once and writes each of
/// `outputs`
pub(crate) fn encode_args(input: &EncodeInput, outputs: &[EncodeOutput]) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    // the AC-3 and E-AC-3 decoders compress the dynamic range unless told
    // not to
    let decoder = ["-drc_scale", "0"];
    match input {
        EncodeInput::File(path) => {
            args.extend(decoder.map(OsString::from));
            args.extend(["-i".into(), file(path)]);
        }
        // the feed carries the input's own times, which the copy places
        // the encoded blocks by
        EncodeInput::Feed => {
            args.push("-copyts".into());
            args.extend(decoder.map(OsString::from));
            args.extend(["-f", "matroska", "-i", "pipe:0"].map(OsString::from));
        }
    }

    for output in outputs {
        let tracks = match output {
            EncodeOutput::Scratch { tracks, .. } | EncodeOutput::Stdout { tracks } => &tracks[..],
            EncodeOutput::Extraction { track, .. } => std::slice::from_ref(track),
        };
        // ffmpeg numbers a per-stream option within the output's streams
        // of one type
        let (mut audio_encodes, mut video_encodes) = (0, 0);
        for track in tracks {
            let n = match track {
                EncodedTrack::Audio { .. } => &mut audio_encodes,
                EncodedTrack::Video { .. } => &mut video_encodes,
            };
            args.extend(track_args(track, *n).into_iter().map(OsString::from));
            *n += 1;
        }

        // the two apply to the next output only. Without them the source's
        // tags and chapters land in it
        args.extend(["-map_metadata", "-1", "-map_chapters", "-1"].map(OsString::from));
        match output {
            EncodeOutput::Scratch {
                path, start_secs, ..
            } => {
                // ffmpeg moves a file's times to start at 0. The offset
                // moves them back, so the muxer finds the source's times
                if let Some(start) = start_secs.filter(|start| *start != 0.0) {
                    args.extend(["-output_ts_offset".into(), start.to_string().into()]);
                }
                args.extend(["-f".into(), "matroska".into(), file(path)]);
            }
            EncodeOutput::Stdout { .. } => {
                args.extend(["-f", "matroska", "pipe:1"].map(OsString::from));
            }
            EncodeOutput::Extraction { path, track } => {
                // the feed keeps the input's times. A file of its own starts
                // at 0
                let start = track.source_common().start_secs;
                let start = start.filter(|start| *start != 0.0);
                if let (EncodeInput::Feed, Some(start)) = (input, start) {
                    args.extend(["-output_ts_offset".into(), (-start).to_string().into()]);
                }
                args.extend(["-f".into(), muxer(track).into(), file(path)]);
            }
        }
    }

    args
}

/// The arguments of one encode of an output. It is the output's `n`th
/// encode of its type, audio or video
fn track_args(track: &EncodedTrack, n: usize) -> Vec<String> {
    match *track {
        EncodedTrack::Audio {
            stream,
            encode,
            source,
        } => audio_args(stream, encode, source, n),
        EncodedTrack::Video {
            stream,
            encode,
            source,
        } => video_args(stream, encode, source, n),
    }
}

/// The arguments of the `n`th audio encode of an output. It encodes
/// stream `stream` of the input, which the probe has as `source`
fn audio_args(stream: u64, encode: AudioEncode, source: &AudioTrack, n: usize) -> Vec<String> {
    let codec = encode.codec;
    let mut args = vec!["-map".to_owned(), format!("0:{stream}")];
    args.extend([format!("-c:a:{n}"), codec.encoder().to_owned()]);
    if let Some(kbps) = encode.bitrate_kbps {
        args.extend([format!("-b:a:{n}"), format!("{kbps}k")]);
    }

    // a downmix comes out in a layout every encoder takes as it is
    let downmix = encode.downmix_for(source.channels);
    let layout = source.channel_layout.as_deref();
    let filter = match (downmix, layout.map(|layout| codec.takes(layout))) {
        // the matrix scaled so no sum of channels passes full scale
        (Some(mix), _) => Some(format!("aresample=ochl={}:rematrix_maxval=1", mix.layout())),
        // swresample moves side channels to the back ones as they are. A
        // channelmap would do the same, but fails when the layout changes
        // mid-track
        (None, Some(Takes::Relabel(to))) => Some(format!("aresample=ochl={to}")),
        (None, _) => None,
    };
    if let Some(filter) = filter {
        args.extend([format!("-filter:a:{n}"), filter]);
    }

    let channels = downmix.map(Downmix::channels).or(source.channels);
    match codec {
        // libopus's own choice of mapping moves the channels of 5.0 and
        // 6.1. Mono and stereo have one mapping
        AudioCodec::Opus if channels.is_none_or(|channels| channels > 2) => {
            args.extend([format!("-mapping_family:a:{n}"), "1".to_owned()]);
        }
        AudioCodec::Eac3 | AudioCodec::Ac3 => {
            // the encoder writes -31 otherwise, which plays the track
            // louder than its source
            if let Some(dialnorm) = source.dialnorm.filter(|level| (-31..=-1).contains(level)) {
                args.extend([format!("-dialnorm:a:{n}"), dialnorm.to_string()]);
            }
            let surround_ex = source.extended_surround == Some(ExtendedSurround::SurroundEx);
            if surround_ex && downmix != Some(Downmix::Stereo) {
                args.extend([format!("-dsurex_mode:a:{n}"), "on".to_owned()]);
            }
        }
        // a 96 kHz AAC plays on too little
        AudioCodec::Aac if source.sample_rate.is_some_and(|rate| rate > 48_000) => {
            args.extend([format!("-ar:a:{n}"), "48000".to_owned()]);
        }
        AudioCodec::Flac | AudioCodec::Opus | AudioCodec::Aac => {}
    }

    args
}

/// The arguments of the `n`th video encode of an output. It encodes
/// stream `stream` of the input, which the probe has as `source`
fn video_args(stream: u64, encode: VideoEncode, source: &VideoTrack, n: usize) -> Vec<String> {
    let mut args = vec!["-map".to_owned(), format!("0:{stream}")];
    args.extend(encoder_args(encode, source, n));
    // each frame keeps its time. Without the two, ffmpeg counts the frames
    // by the frame rate and rounds their times again
    args.extend([format!("-fps_mode:v:{n}"), "passthrough".to_owned()]);
    args.extend([format!("-enc_time_base:v:{n}"), "demux".to_owned()]);
    // x265 and SVT-AV1 write no RPUs of their own, whatever their default
    // is. A GPU encoder writes none and has no such option
    if !encode.encoder.on_gpu() {
        args.extend([format!("-dolbyvision:v:{n}"), "0".to_owned()]);
    }

    // measure_filters reuses video_filters, so the format and the upload
    // stay out of it
    let mut filters = video_filters(encode, source);
    filters.extend(gpu_frame_filters(encode.encoder, source));
    if !filters.is_empty() {
        args.extend([format!("-filter:v:{n}"), filters.join(",")]);
    }

    args.extend(gpu_colour_args(encode.encoder, source, n));

    args
}

/// The filters on the picture of an encode of `source`, in the order they
/// run. A GPU encode's format and upload follow them. The sizes of the
/// crop and the scale are in pixels of the picture as the container shows
/// it. ffmpeg takes a container's own crop off the
/// picture it decodes
fn video_filters(encode: VideoEncode, source: &VideoTrack) -> Vec<String> {
    let mut filters: Vec<String> = container_colour_filter(source).into_iter().collect();
    let (crop, scale) = crop_and_scale(encode, source);
    filters.extend(crop);
    if let Some((width, height)) = scale {
        // `scale` would move the chroma siting, and zscale keeps it. A frame
        // a GPU decoded loses its siting when ffmpeg converts it from p010,
        // so zscale is told the source's
        let siting =
            known_siting(source).map(|siting| format!(":chromalin={siting}:chromal={siting}"));
        let siting = siting.unwrap_or_default();
        filters.push(format!("zscale={width}:{height}:filter=spline36{siting}"));
    }

    filters
}

/// The crop filter of an encode of `source`, and the width and height the
/// encode scales the cropped picture to. Both are in pixels of the picture
/// as the container shows it. `None` for a crop or a scale the encode
/// leaves out
fn crop_and_scale(
    encode: VideoEncode,
    source: &VideoTrack,
) -> (Option<String>, Option<(u32, u32)>) {
    let (shown_width, shown_height) = source.shown_size();
    let (crop, cropped) = match encode.crop {
        Some(crop) => {
            let (width, height) = crop.cropped_size(shown_width, shown_height);
            let filter = crop_filter((width, height), crop.left.into(), crop.top.into());
            (Some(filter), (width, height))
        }
        None => (None, (shown_width, shown_height)),
    };
    let scaled = encode.picture_size(shown_width, shown_height);

    (crop, (scaled != cropped).then_some(scaled))
}

/// The filter that keeps `width` by `height` pixels of the picture, from
/// `left` pixels across and `top` pixels down
fn crop_filter((width, height): (u32, u32), left: u32, top: u32) -> String {
    format!("crop={width}:{height}:{left}:{top}")
}

/// The chroma siting of `source` by ffprobe's name. `None` when it is
/// unknown or unspecified
pub(crate) fn known_siting(source: &VideoTrack) -> Option<&str> {
    (source.chroma_location.as_deref()).filter(|siting| is_known_siting(siting))
}

/// Whether `siting` names a chroma siting by ffprobe's name. `unknown` and
/// `unspecified` name none
pub(crate) fn is_known_siting(siting: &str) -> bool {
    KNOWN_SITINGS.contains(&siting)
}

/// The chroma siting the stream of an encode of `source` declares. `None`
/// when the encode leaves the siting as the decoder gave it.
///
/// x265 and SVT-AV1 write the siting their frames have. A scale gives the
/// frames the source's siting. `hevc_metadata` writes the source's siting
/// into the stream of every GPU encode but AMF's
pub(crate) fn encode_siting(encode: VideoEncode, source: &VideoTrack) -> Option<&str> {
    let (_, scale) = crop_and_scale(encode, source);
    let writes_source_siting = match encode.encoder {
        VideoEncoder::Cpu => scale.is_some(),
        encoder => goes_through_hevc_metadata(encoder),
    };

    known_siting(source).filter(|_| writes_source_siting)
}

/// A colour value of `source`: the stream's, else the container's.
/// `value` picks it out of either. `None` when neither knows it
fn declared(source: &VideoTrack, value: fn(&ColorInfo) -> &Option<String>) -> Option<&str> {
    let stream = (source.bitstream.as_ref()).and_then(|bitstream| known(value(&bitstream.color)));

    stream.or(known(value(&source.color)))
}

/// Whether ffmpeg decodes the picture of `source` as full range. The
/// decoded frame's own range wins over the container's, as in
/// `container_colour_filter`
pub(crate) fn decodes_full_range(source: &VideoTrack) -> bool {
    declared(source, |colour| &colour.range) == Some("pc")
}

/// A colour value a probe gives, unless it is `unknown`
fn known(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| *value != "unknown")
}

/// The filters on the picture that a measurement of `source` reads. They
/// are the filters of the track's `encode`, without a GPU encode's format
/// and upload. The measured picture is then the output's. A track without an encode gets no filters
pub(crate) fn measure_filters(encode: Option<VideoEncode>, source: &VideoTrack) -> Vec<String> {
    encode.map_or_else(Vec::new, |encode| video_filters(encode, source))
}

/// The setparams filter that gives the frames of `source` the colour only
/// its container declares. A decoded frame has only the colour its stream
/// declares. The encoder writes the colour its frames have. `None` when
/// the stream declares every value the container declares. `None` too
/// when the probe read no first frame. Nothing then says what the stream
/// lacks
fn container_colour_filter(source: &VideoTrack) -> Option<String> {
    let frame = &source.bitstream.as_ref()?.color;
    let container = &source.color;
    let declared = [
        ("color_primaries", &container.primaries, &frame.primaries),
        ("color_trc", &container.transfer, &frame.transfer),
        ("colorspace", &container.matrix, &frame.matrix),
        ("range", &container.range, &frame.range),
    ];
    let params: Vec<String> = declared
        .into_iter()
        .filter(|(_, _, frame)| known(frame).is_none())
        .filter_map(|(param, container, _)| Some(format!("{param}={}", known(container)?)))
        .collect();

    (!params.is_empty()).then(|| format!("setparams={}", params.join(":")))
}

/// The muxer of the file format an extraction of the encode `track` is
/// written in
fn muxer(track: &EncodedTrack) -> &'static str {
    match track {
        EncodedTrack::Audio { encode, .. } => match encode.codec {
            AudioCodec::Flac => "flac",
            AudioCodec::Opus => "opus",
            AudioCodec::Aac => "adts",
            AudioCodec::Eac3 => "eac3",
            AudioCodec::Ac3 => "ac3",
        },
        EncodedTrack::Video { encode, .. } => match encode.codec {
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "ivf",
        },
    }
}

/// `path` as a `file:` URL. Bare, ffmpeg would take a leading `-` for an
/// option, and `name:` for a protocol it lacks
fn file(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path);
    url
}

/// Spawn ffmpeg with `args` after the global ones and `device_args`.
/// `device_args` are the arguments that open the GPU the run encodes on.
/// The progress is the share written of `duration`, the longest encoded
/// track's length in seconds. `counted` is the video track whose encoded
/// frames the progress counts, with the frames its source holds. A run
/// that leaves out leading frames of it ends with a warning. The run's
/// log is read into `log`.
///
/// Must be called from within a tokio runtime
pub(crate) fn spawn(
    tools: &Tools,
    device_args: &[OsString],
    args: &[OsString],
    duration: Option<f64>,
    counted: Option<(TrackRef, u64)>,
    log: Log,
) -> Result<Job, Error> {
    let mut cmd = command(&tools.ffmpeg);
    cmd.args(GLOBAL).args(PROGRESS).args(device_args).args(args);
    start(cmd, duration, counted, log)
}

/// The warning of an encode that left out the first `frames` frames of a
/// track. `name` is the track as the message names it: `video #0`
pub(crate) fn leading_frames_warning(name: &str, frames: u64) -> String {
    let (frames, them) = match frames {
        1 => ("1 frame".to_owned(), "it"),
        n => (format!("{n} frames"), "them"),
    };

    format!(
        "{name}: {frames} before the first keyframe cannot be decoded, and the encode leaves {them} out"
    )
}

/// The warning of a measurement whose decode left out the first `frames`
/// frames of a track. `name` is the track as the message names it:
/// `video #0`
pub(crate) fn measured_leading_frames_warning(name: &str, frames: u64) -> String {
    let (frames, take) = match frames {
        1 => ("1 frame".to_owned(), "takes"),
        n => (format!("{n} frames"), "take"),
    };

    format!(
        "{name}: {frames} before the first keyframe cannot be decoded, and {take} the HDR10+ measured for the first scene"
    )
}

/// The warning of a run that encoded fewer frames than the source track
/// holds. `counted` is the track and its source's frame count. `encoded`
/// is the last frame count of the progress. More than
/// `MOST_REORDERED_FRAMES` missing frames are not leading frames. Verify
/// reports them
fn missing_leading_frames_warning(
    counted: Option<(TrackRef, u64)>,
    encoded: Option<u64>,
) -> Option<String> {
    let (track, source_frames) = counted?;
    let left_out = source_frames.checked_sub(encoded?)?;
    let leading = (1..=MOST_REORDERED_FRAMES).contains(&left_out);

    leading.then(|| leading_frames_warning(&format!("video #{track}"), left_out))
}

/// The arguments, after the global ones, of a decode into raw frames. The
/// stream comes on stdin. `format` says whether it is Matroska or a bare
/// HEVC stream. `filters` run on the decoded picture. The frames go to
/// stdout one per decoded frame, in display order. `hardware` decodes the
/// stream when it is set. ffmpeg takes a Matroska track's crop off the
/// picture, unless `uncropped` is set.
///
/// The frames are YUV4MPEG2. Its header gives the frames' size. ffmpeg may
/// round a crop, so the size is unknown beforehand. With `p010_size` the
/// frames are raw P010 of that size instead. Set it only for a hardware
/// decode with no filters.
///
/// ffmpeg scales a frame of another size to `p010_size`. A probe takes the
/// size from the track's header. The stream's own pictures can have another
/// size
pub(crate) fn decode_args(
    format: StreamFormat,
    uncropped: bool,
    filters: &[String],
    hardware: Option<&HardwareDecoder>,
    p010_size: Option<(usize, usize)>,
) -> Vec<OsString> {
    let demuxer = match format {
        StreamFormat::Matroska => "matroska",
        StreamFormat::Raw => "hevc",
    };
    let mut args = hardware.map(HardwareDecoder::args).unwrap_or_default();
    // the codec's own crop, its conformance window, still comes off
    if uncropped {
        args.extend(["-apply_cropping", "codec"].map(OsString::from));
    }

    args.extend(["-f", demuxer, "-i", "pipe:0", "-map", "0:v:0"].map(OsString::from));
    if !filters.is_empty() {
        args.extend(["-vf".into(), filters.join(",").into()]);
    }

    match p010_size {
        Some((width, height)) => {
            args.extend(["-s".into(), format!("{width}x{height}").into()]);
            args.extend(P010_ON_STDOUT.map(OsString::from));
        }
        None => args.extend(FRAMES_ON_STDOUT.map(OsString::from)),
    }

    args
}

/// ffmpeg with `args` after the global ones and `device_args`, and with
/// its stdin and stderr on pipes. `device_args` are the arguments that
/// open the GPU the run encodes on. The caller gives it its stdout. It is
/// a std command, since a decode or a bake spawns it from a blocking
/// thread
pub(crate) fn fed_command(
    ffmpeg: &Path,
    device_args: &[OsString],
    args: &[OsString],
) -> std::process::Command {
    let mut cmd = blocking_command(ffmpeg);
    cmd.args(GLOBAL).args(device_args).args(args);
    cmd.stdin(Stdio::piped()).stderr(Stdio::piped());

    cmd
}

/// ffmpeg with `args` after the global ones and `device_args`, and with
/// its stdin, stdout and stderr on pipes. `device_args` are the arguments
/// that open the GPU the run encodes on. It prints no progress. It is a
/// std command, since the copy spawns it from a blocking thread
pub(crate) fn piped_command(
    ffmpeg: &Path,
    device_args: &[OsString],
    args: &[OsString],
) -> std::process::Command {
    let mut cmd = blocking_command(ffmpeg);
    cmd.args(GLOBAL).args(device_args).args(args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cmd
}

fn start(
    mut cmd: Command,
    duration: Option<f64>,
    counted: Option<(TrackRef, u64)>,
    log: Log,
) -> Result<Job, Error> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|source| Error::JobSpawn {
        tool: "ffmpeg",
        source,
    })?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let total_us = duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| d * 1e6);

    // drained beside stdout, since a full stderr pipe would stall ffmpeg
    let log = tokio::spawn(read_log(stderr, log));
    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(drive(
        child,
        stdout,
        log,
        total_us,
        counted,
        events_tx,
        driver_cancel,
        done_tx,
    ));

    Ok(Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    })
}

/// Pumps the progress into the event channel and reports the outcome
/// through the handle. Exit code 0 is success, with a warning for each
/// thing `log` says went wrong on the way, and for leading frames of
/// `counted` that were left out. Anything else fails with the last error
/// lines of the log
#[expect(
    clippy::too_many_arguments,
    reason = "one caller hands over all a run has"
)]
async fn drive(
    mut child: Child,
    stdout: ChildStdout,
    log: JoinHandle<Log>,
    total_us: Option<f64>,
    counted: Option<(TrackRef, u64)>,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let mut written = 0.0;
    let mut encoded_frames = None;
    let parse = |line: &str| {
        if let Some(frames) = line.strip_prefix("frame=") {
            encoded_frames = frames.trim().parse().ok();
            return None;
        }

        written = share(line, total_us?)?;
        Some(JobEvent::Progress(written))
    };
    let Some(ended) = pump(&mut child, stdout, parse, &events, &cancel, &mut done).await else {
        return;
    };

    let result = match ended {
        Ok((Some(0), _)) => {
            let mut warnings = log.await.unwrap_or_default().warnings();
            warnings.extend(missing_leading_frames_warning(counted, encoded_frames));
            let outcome = if warnings.is_empty() {
                JobOutcome::Success
            } else {
                JobOutcome::SuccessWithWarnings
            };
            // ffmpeg's last progress block can end short of the length
            let full = (written < 1.0).then_some(JobEvent::Progress(1.0));
            let closing = full
                .into_iter()
                .chain(warnings.into_iter().map(JobEvent::Warning));
            match send_all(closing, &events, &cancel, &mut done).await {
                Some(true) => Ok(outcome),
                Some(false) => Err(JobError::Cancelled),
                None => return,
            }
        }
        Ok((code, _)) => Err(JobError::Failed {
            code,
            errors: log.await.unwrap_or_default().errors.into(),
        }),
        Err(e) => Err(e),
    };
    let _ = done.send(result);
}

/// Sends each of `closing`, the events of a run that has ended. `false`
/// when the job was cancelled first, and `None` when the handle was
/// dropped
async fn send_all(
    closing: impl Iterator<Item = JobEvent>,
    events: &mpsc::Sender<JobEvent>,
    cancel: &Notify,
    done: &mut oneshot::Sender<Result<JobOutcome, JobError>>,
) -> Option<bool> {
    for event in closing {
        tokio::select! {
            _ = events.send(event) => {}
            _ = cancel.notified() => return Some(false),
            _ = done.closed() => return None,
        }
    }

    Some(true)
}

/// The share of a `total_us` long track written, from the `out_time_us`
/// line of a progress block.
fn share(line: &str, total_us: f64) -> Option<f32> {
    let us: i64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    Some((us as f64 / total_us).clamp(0.0, 1.0) as f32)
}

/// `log` with the log on `stderr` read into it. The log is read as bytes
/// so a message with a path that is not UTF-8 cannot stop the draining
async fn read_log(stderr: impl AsyncRead + Unpin, mut log: Log) -> Log {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    while reader
        .read_until(b'\n', &mut buf)
        .await
        .is_ok_and(|n| n > 0)
    {
        log.read(&String::from_utf8_lossy(&buf));
        buf.clear();
    }

    log
}

/// `read_log` for a blocking thread. It returns once `stderr` ends. ffmpeg
/// closes its stderr when it exits
pub(crate) fn read_log_blocking(stderr: impl Read, mut log: Log) -> Log {
    let mut reader = std::io::BufReader::new(stderr);
    let mut buf = Vec::new();
    while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
        log.read(&String::from_utf8_lossy(&buf));
        buf.clear();
    }

    log
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Track};
    use crate::spec::{PictureCrop, Preset, ScaleToFit, VideoEncoder, X265Preset};

    /// The first and last blocks of a 6 s FLAC encode, as ffmpeg 8.1
    /// printed them
    const BLOCKS: &str = "\
bitrate=   1.8kbits/s
total_size=553
out_time_us=2507755
out_time_ms=2507755
out_time=00:00:02.507755
dup_frames=0
drop_frames=0
speed=4.97x
progress=continue
bitrate=  97.5kbits/s
total_size=73118
out_time_us=6000000
out_time_ms=6000000
out_time=00:00:06.000000
dup_frames=0
drop_frames=0
speed=4.36x
progress=end
";

    #[test]
    fn a_decode_reads_its_feed_and_writes_10_bit_frames_with_their_size() {
        let args = |format, uncropped, filters: &[&str]| {
            let filters: Vec<String> = filters.iter().map(|f| f.to_string()).collect();
            let args = decode_args(format, uncropped, &filters, None, None);
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };

        let output = "-fps_mode passthrough -strict -1 -f yuv4mpegpipe -pix_fmt yuv420p10le pipe:1";

        assert_eq!(
            args(StreamFormat::Matroska, false, &[]),
            format!("-f matroska -i pipe:0 -map 0:v:0 {output}")
        );
        let filters = ["crop=3840:1600:0:280", "zscale=1920:800"];
        assert_eq!(
            args(StreamFormat::Raw, false, &filters),
            format!(
                "-f hevc -i pipe:0 -map 0:v:0 -vf {} {output}",
                filters.join(",")
            )
        );
        assert_eq!(
            args(StreamFormat::Matroska, true, &[]),
            format!("-apply_cropping codec -f matroska -i pipe:0 -map 0:v:0 {output}")
        );

        let p010 = decode_args(StreamFormat::Matroska, false, &[], None, Some((1920, 1080)));
        assert_eq!(
            strs(&p010).join(" "),
            "-f matroska -i pipe:0 -map 0:v:0 -s 1920x1080 -fps_mode passthrough -f rawvideo \
             -pix_fmt p010le -avioflags direct pipe:1"
        );
    }

    #[test]
    fn progress_is_the_share_of_the_source_written() {
        let shares: Vec<f32> = BLOCKS.lines().filter_map(|l| share(l, 6e6)).collect();
        assert_eq!(shares, [(2_507_755.0 / 6e6) as f32, 1.0]);
        assert_eq!(share("out_time_us=N/A", 6e6), None, "nothing written yet");
        assert_eq!(share("out_time_us=-23220", 6e6), Some(0.0));
        assert_eq!(share("out_time_us=7000000", 6e6), Some(1.0));
    }

    pub(super) fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    /// A probed audio track of `codec`
    pub(super) fn source(codec: &str, channels: u32, layout: &str, sample_rate: u32) -> AudioTrack {
        let Track::Audio(mut audio) = crate::testing::audio(1) else {
            unreachable!()
        };
        audio.common.codec = codec.to_owned();
        audio.channels = Some(channels);
        audio.channel_layout = Some(layout.to_owned());
        audio.sample_rate = Some(sample_rate);
        audio
    }

    pub(super) fn encoding(codec: AudioCodec, bitrate_kbps: Option<u32>) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        }
    }

    /// The encode of `source` as stream `stream`
    pub(super) fn encoded(
        stream: u64,
        encode: AudioEncode,
        source: &AudioTrack,
    ) -> EncodedTrack<'_> {
        EncodedTrack::Audio {
            stream,
            encode,
            source,
        }
    }

    /// A probed video track of 3840 by 2160 pixels
    pub(super) fn uhd_picture() -> VideoTrack {
        let Track::Video(video) = crate::testing::video(0) else {
            unreachable!()
        };

        VideoTrack {
            width: 3840,
            height: 2160,
            ..*video
        }
    }

    pub(super) fn x265(crf: u8, preset: X265Preset) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            quality: crf,
            preset: Some(Preset::X265(preset)),
            crop: None,
            scale: None,
            fel: None,
        }
    }

    #[test]
    fn a_video_encode_keeps_each_frames_time_and_writes_no_dolby_vision() {
        let source = uhd_picture();
        let hevc = EncodedTrack::Video {
            stream: 0,
            encode: x265(18, X265Preset::Slow),
            source: &source,
        };
        let outputs = [EncodeOutput::Scratch {
            path: Path::new("scratch.mkv"),
            start_secs: Some(0.083),
            tracks: vec![hevc],
        }];
        let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &outputs);
        #[rustfmt::skip]
        assert_eq!(
            strs(&args),
            [
                "-drc_scale", "0", "-i", "file:in.mkv",
                "-map", "0:0", "-c:v:0", "libx265", "-crf:v:0", "18", "-preset:v:0", "slow",
                "-fps_mode:v:0", "passthrough", "-enc_time_base:v:0", "demux",
                "-dolbyvision:v:0", "0",
                "-map_metadata", "-1", "-map_chapters", "-1",
                "-output_ts_offset", "0.083", "-f", "matroska", "file:scratch.mkv",
            ]
        );
    }

    /// A 10-bit picture of 3840 by 2160 pixels with topleft chroma, whose
    /// matrix is declared
    fn topleft_picture() -> VideoTrack {
        VideoTrack {
            pix_fmt: Some("yuv420p10le".to_owned()),
            color: ColorInfo {
                matrix: Some("bt2020nc".to_owned()),
                ..ColorInfo::default()
            },
            chroma_location: Some("topleft".to_owned()),
            ..uhd_picture()
        }
    }

    /// A Vulkan encode at QP 16, scaled to fit 1920 by 1080 pixels
    fn scaled_vulkan_encode() -> VideoEncode {
        VideoEncode {
            encoder: VideoEncoder::Vulkan,
            quality: 16,
            preset: None,
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            ..x265(18, X265Preset::Slow)
        }
    }

    #[test]
    fn a_gpu_encode_ends_its_filters_in_the_encoders_frames_and_writes_the_siting() {
        let source = topleft_picture();
        let vulkan = scaled_vulkan_encode();
        let encoded = |stream| EncodedTrack::Video {
            stream,
            encode: vulkan,
            source: &source,
        };
        let outputs = [EncodeOutput::Scratch {
            path: Path::new("scratch.mkv"),
            start_secs: None,
            tracks: vec![encoded(0), encoded(2)],
        }];
        let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &outputs);
        let video = |n: usize, stream: u64| {
            let zscale = "zscale=1920:1080:filter=spline36:chromalin=topleft:chromal=topleft";
            format!(
                "-map 0:{stream} -c:v:{n} hevc_vulkan -rc_mode:v:{n} cqp -qp:v:{n} 16 \
                 -quality:v:{n} 0 -tune:v:{n} hq -profile:v:{n} main10 \
                 -fps_mode:v:{n} passthrough -enc_time_base:v:{n} demux \
                 -filter:v:{n} {zscale},format=p010le,hwupload \
                 -chroma_sample_location:v:{n} topleft \
                 -bsf:v:{n} hevc_metadata=chroma_sample_loc_type=2"
            )
        };
        // the arguments hold no -filter_hw_device. The device arguments
        // ahead of them carry it, once a run
        assert_eq!(
            strs(&args).join(" "),
            format!(
                "-drc_scale 0 -i file:in.mkv {} {} \
                 -map_metadata -1 -map_chapters -1 -f matroska file:scratch.mkv",
                video(0, 0),
                video(1, 2)
            )
        );

        // a measurement reads the scaled picture, without the format and the
        // upload
        assert_eq!(
            measure_filters(Some(vulkan), &source),
            ["zscale=1920:1080:filter=spline36:chromalin=topleft:chromal=topleft"]
        );
        let unscaled = VideoEncode {
            scale: None,
            ..vulkan
        };
        assert!(measure_filters(Some(unscaled), &source).is_empty());
    }

    #[test]
    fn the_stream_of_a_gpu_encode_but_amfs_declares_the_sources_siting() {
        let source = topleft_picture();
        let vulkan = VideoEncode {
            scale: None,
            ..scaled_vulkan_encode()
        };
        assert_eq!(encode_siting(vulkan, &source), Some("topleft"));

        // AMF's stream and an unscaled x265 encode's stream keep the
        // decoder's
        let amf = VideoEncode {
            encoder: VideoEncoder::Amf,
            ..vulkan
        };
        assert_eq!(encode_siting(amf, &source), None);
        assert_eq!(encode_siting(x265(18, X265Preset::Slow), &source), None);
    }

    #[test]
    fn the_encodes_of_an_output_are_numbered_within_their_type() {
        let (picture, truehd) = (uhd_picture(), source("truehd", 6, "5.1", 48_000));
        let svt_av1 = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            quality: 25,
            preset: Some(Preset::SvtAv1(4)),
            crop: None,
            scale: None,
            fel: None,
        };
        let av1 = EncodedTrack::Video {
            stream: 0,
            encode: svt_av1,
            source: &picture,
        };
        let flac = encoded(1, encoding(AudioCodec::Flac, None), &truehd);
        let ac3 = encoded(1, encoding(AudioCodec::Ac3, Some(640)), &truehd);

        let outputs = [
            EncodeOutput::Scratch {
                path: Path::new("scratch.mkv"),
                start_secs: None,
                tracks: vec![flac, av1, ac3],
            },
            EncodeOutput::Extraction {
                path: Path::new("out.ivf"),
                track: av1,
            },
        ];
        let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &outputs);
        #[rustfmt::skip]
        assert_eq!(
            strs(&args),
            [
                "-drc_scale", "0", "-i", "file:in.mkv",
                "-map", "0:1", "-c:a:0", "flac",
                // the output's first video encode, after an audio encode
                "-map", "0:0", "-c:v:0", "libsvtav1", "-crf:v:0", "25", "-preset:v:0", "4",
                "-fps_mode:v:0", "passthrough", "-enc_time_base:v:0", "demux",
                "-dolbyvision:v:0", "0",
                // its second audio encode, after a video encode
                "-map", "0:1", "-c:a:1", "ac3", "-b:a:1", "640k",
                "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "file:scratch.mkv",
                "-map", "0:0", "-c:v:0", "libsvtav1", "-crf:v:0", "25", "-preset:v:0", "4",
                "-fps_mode:v:0", "passthrough", "-enc_time_base:v:0", "demux",
                "-dolbyvision:v:0", "0",
                "-map_metadata", "-1", "-map_chapters", "-1", "-f", "ivf", "file:out.ivf",
            ]
        );
    }

    #[test]
    fn a_video_extraction_is_written_in_its_codecs_own_format() {
        let picture = uhd_picture();
        let extraction_of = |encode| {
            muxer(&EncodedTrack::Video {
                stream: 0,
                encode,
                source: &picture,
            })
        };
        let hevc = x265(18, X265Preset::Slow);
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            preset: Some(Preset::SvtAv1(4)),
            ..hevc
        };

        assert_eq!(extraction_of(hevc), "hevc");
        assert_eq!(extraction_of(av1), "ivf");
    }

    #[test]
    fn a_video_encode_is_cropped_and_scaled_in_the_picture_its_container_shows() {
        let filters = |crop, scale, source: &VideoTrack| {
            let encode = VideoEncode {
                crop,
                scale,
                ..x265(18, X265Preset::Slow)
            };
            video_filters(encode, source)
        };
        let scope = PictureCrop {
            left: 0,
            right: 0,
            top: 276,
            bottom: 276,
        };
        let full_hd = ScaleToFit {
            width: 1920,
            height: 1080,
        };
        let uhd = uhd_picture();

        assert!(filters(None, None, &uhd).is_empty());
        assert_eq!(filters(Some(scope), None, &uhd), ["crop=3840:1608:0:276"]);
        assert_eq!(
            filters(Some(scope), Some(full_hd), &uhd),
            ["crop=3840:1608:0:276", "zscale=1920:804:filter=spline36"]
        );
        assert_eq!(
            filters(None, Some(full_hd), &uhd),
            ["zscale=1920:1080:filter=spline36"]
        );

        // the source's siting goes to zscale, which a GPU's frame has lost
        let topleft = VideoTrack {
            chroma_location: Some("topleft".to_owned()),
            ..uhd_picture()
        };
        assert_eq!(
            filters(None, Some(full_hd), &topleft),
            ["zscale=1920:1080:filter=spline36:chromalin=topleft:chromal=topleft"]
        );

        // a picture that fits is not scaled
        let hd = VideoTrack {
            width: 1280,
            height: 720,
            ..uhd_picture()
        };
        assert!(filters(None, Some(full_hd), &hd).is_empty());

        // ffmpeg has taken the container's crop off the picture it decodes
        let letterboxed = VideoTrack {
            cropping: Some(ContainerCrop {
                left: 0,
                right: 0,
                top: 280,
                bottom: 280,
            }),
            ..uhd_picture()
        };
        let sides = PictureCrop {
            left: 240,
            right: 240,
            top: 0,
            bottom: 0,
        };
        assert_eq!(
            filters(Some(sides), Some(full_hd), &letterboxed),
            ["crop=3360:1600:240:0", "zscale=1920:914:filter=spline36"]
        );
    }

    #[test]
    fn the_frames_are_given_the_colour_only_the_container_declares() {
        let colour = |primaries: &str, transfer: &str, matrix: &str, range: &str| {
            let known = |value: &str| (!value.is_empty()).then(|| value.to_owned());
            ColorInfo {
                primaries: known(primaries),
                transfer: known(transfer),
                matrix: known(matrix),
                range: known(range),
            }
        };
        let first_frame = |color: ColorInfo| {
            Some(BitstreamInfo {
                color,
                ..BitstreamInfo::default()
            })
        };
        let pq = colour("bt2020", "smpte2084", "bt2020nc", "tv");
        let mut source = VideoTrack {
            color: pq.clone(),
            ..uhd_picture()
        };

        // no first frame was read, so nothing says what the stream lacks
        assert_eq!(container_colour_filter(&source), None);

        source.bitstream = first_frame(colour("", "", "", "tv"));
        let params = "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";
        assert_eq!(container_colour_filter(&source).as_deref(), Some(params));
        source.bitstream = first_frame(colour("unknown", "smpte2084", "bt2020nc", ""));
        let params = "setparams=color_primaries=bt2020:range=tv";
        assert_eq!(container_colour_filter(&source).as_deref(), Some(params));

        // the crop works on frames that have their colour
        let crop = PictureCrop {
            left: 0,
            right: 0,
            top: 276,
            bottom: 276,
        };
        let cropped = VideoEncode {
            crop: Some(crop),
            ..x265(18, X265Preset::Slow)
        };
        assert_eq!(
            video_filters(cropped, &source),
            [params, "crop=3840:1608:0:276"]
        );

        // a stream that declares every value its container declares
        source.bitstream = first_frame(pq);
        assert_eq!(container_colour_filter(&source), None);
        // a container that declares nothing
        source.color = ColorInfo::default();
        source.bitstream = first_frame(ColorInfo::default());
        assert_eq!(container_colour_filter(&source), None);
    }

    #[test]
    fn an_encode_run_reads_its_file_once_for_every_output() {
        let truehd = source("truehd", 6, "5.1(side)", 48_000);
        let mut eac3 = source("eac3", 6, "5.1(side)", 48_000);
        eac3.extended_surround = Some(ExtendedSurround::SurroundEx);
        eac3.dialnorm = Some(-22);
        let opus = encoded(1, encoding(AudioCodec::Opus, Some(256)), &truehd);
        let ac3 = encoded(2, encoding(AudioCodec::Ac3, Some(640)), &eac3);
        let flac = encoded(1, encoding(AudioCodec::Flac, None), &truehd);

        let outputs = [
            EncodeOutput::Scratch {
                path: Path::new("scratch.mka"),
                start_secs: Some(0.5),
                tracks: vec![opus, ac3],
            },
            EncodeOutput::Extraction {
                path: Path::new("-out.flac"),
                track: flac,
            },
        ];
        let args = encode_args(&EncodeInput::File(Path::new("a:in.mkv")), &outputs);
        #[rustfmt::skip]
        assert_eq!(
            strs(&args),
            [
                "-drc_scale", "0", "-i", "file:a:in.mkv",
                // relabelled for libopus, and its channels kept in place
                "-map", "0:1", "-c:a:0", "libopus", "-b:a:0", "256k",
                "-filter:a:0", "aresample=ochl=5.1", "-mapping_family:a:0", "1",
                // what the source says of its level and its surrounds
                "-map", "0:2", "-c:a:1", "ac3", "-b:a:1", "640k",
                "-dialnorm:a:1", "-22", "-dsurex_mode:a:1", "on",
                "-map_metadata", "-1", "-map_chapters", "-1",
                "-output_ts_offset", "0.5", "-f", "matroska", "file:scratch.mka",
                // the extraction, numbered from 0 again, without an offset
                "-map", "0:1", "-c:a:0", "flac",
                "-map_metadata", "-1", "-map_chapters", "-1",
                "-f", "flac", "file:-out.flac",
            ]
        );

        // a file that starts at 0, or at no known time, takes no offset
        for start_secs in [Some(0.0), None] {
            let outputs = [EncodeOutput::Scratch {
                path: Path::new("scratch.mka"),
                start_secs,
                tracks: vec![flac],
            }];
            let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &outputs);
            assert!(!strs(&args).contains(&"-output_ts_offset"));
        }
    }

    #[test]
    fn the_copys_run_reads_its_feed_and_writes_matroska_on_stdout() {
        let ac3 = source("ac3", 2, "stereo", 48_000);
        let opus = encoded(0, encoding(AudioCodec::Opus, Some(128)), &ac3);
        let outputs = [
            EncodeOutput::Stdout { tracks: vec![opus] },
            EncodeOutput::Extraction {
                path: Path::new("out.opus"),
                track: opus,
            },
        ];
        #[rustfmt::skip]
        assert_eq!(
            strs(&encode_args(&EncodeInput::Feed, &outputs)),
            [
                "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
                "-map", "0:0", "-c:a:0", "libopus", "-b:a:0", "128k",
                "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
                "-map", "0:0", "-c:a:0", "libopus", "-b:a:0", "128k",
                "-map_metadata", "-1", "-map_chapters", "-1", "-f", "opus", "file:out.opus",
            ]
        );
    }

    #[test]
    fn each_encode_takes_what_its_encoder_and_its_source_need() {
        // the options of an encode after its codec and its rate
        let rules = |encode: AudioEncode, source: &AudioTrack| {
            let track = encoded(1, encode, source);
            let skipped = if encode.bitrate_kbps.is_some() { 6 } else { 4 };
            track_args(&track, 0).split_off(skipped)
        };
        let downmixed = |codec, kbps, downmix| AudioEncode {
            downmix: Some(downmix),
            ..encoding(codec, kbps)
        };
        let truehd = source("truehd", 8, "7.1", 48_000);
        let matrix = |layout: &str| format!("aresample=ochl={layout}:rematrix_maxval=1");

        // a downmix that was asked for, and Opus's stereo with its one mapping
        let stereo = downmixed(AudioCodec::Opus, Some(128), Downmix::Stereo);
        assert_eq!(rules(stereo, &truehd), ["-filter:a:0", &matrix("stereo")]);
        let surround = downmixed(AudioCodec::Flac, None, Downmix::Surround51);
        assert_eq!(rules(surround, &truehd), ["-filter:a:0", &matrix("5.1")]);

        // the encoder's own, through the matrix too
        for codec in [AudioCodec::Eac3, AudioCodec::Ac3, AudioCodec::Aac] {
            let own = rules(encoding(codec, Some(640)), &truehd);
            assert_eq!(own, ["-filter:a:0", &matrix("5.1")], "{codec}");
        }

        // all eight channels as they are
        let opus = rules(encoding(AudioCodec::Opus, Some(512)), &truehd);
        assert_eq!(opus, ["-mapping_family:a:0", "1"]);
        assert!(rules(encoding(AudioCodec::Flac, None), &truehd).is_empty());

        // a 5.1 E-AC-3 marked Surround EX at -27
        let mut eac3 = source("eac3", 6, "5.1(side)", 48_000);
        eac3.extended_surround = Some(ExtendedSurround::SurroundEx);
        eac3.dialnorm = Some(-27);
        let ac3 = encoding(AudioCodec::Ac3, Some(640));
        assert_eq!(
            rules(ac3, &eac3),
            ["-dialnorm:a:0", "-27", "-dsurex_mode:a:0", "on"]
        );
        let stereo = downmixed(AudioCodec::Ac3, Some(192), Downmix::Stereo);
        assert_eq!(
            rules(stereo, &eac3),
            ["-filter:a:0", &matrix("stereo"), "-dialnorm:a:0", "-27"],
            "stereo has no surrounds to mark"
        );
        assert!(
            rules(encoding(AudioCodec::Flac, None), &eac3).is_empty(),
            "only AC-3 and E-AC-3 carry a dialnorm"
        );
        eac3.extended_surround = None;
        eac3.dialnorm = Some(0);
        assert!(rules(ac3, &eac3).is_empty(), "0 is no dialnorm");

        // AAC written at 48 kHz at most
        let high = source("flac", 2, "stereo", 96_000);
        let aac = encoding(AudioCodec::Aac, Some(256));
        assert_eq!(rules(aac, &high), ["-ar:a:0", "48000"]);
        assert!(rules(aac, &source("flac", 2, "stereo", 44_100)).is_empty());

        // a track of unknown channels may have more than two
        let Track::Audio(unknown) = crate::testing::audio(1) else {
            unreachable!()
        };
        let opus = rules(encoding(AudioCodec::Opus, Some(128)), &unknown);
        assert_eq!(opus, ["-mapping_family:a:0", "1"]);
    }

    /// ffmpeg played by a shell one-liner, over a 1 s source. Its first
    /// output holds the encodes of the input's tracks 3 and 1
    fn fake(script: &str) -> Job {
        let tracks = vec![[3, 1].map(TrackRef::input).to_vec()];
        start(
            crate::backends::script(script),
            Some(1.0),
            None,
            Log::of(tracks, None),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn an_encode_that_leaves_out_leading_frames_warns_of_them() {
        #[cfg(windows)]
        let script = "echo frame=10 & echo out_time_us=500000 & echo frame=482 & echo out_time_us=1000000 & exit 0";
        #[cfg(not(windows))]
        let script = "echo frame=10; echo out_time_us=500000; echo frame=482; echo out_time_us=1000000; exit 0";
        let run_with = |source_frames| {
            let counted = Some((TrackRef::input(0), source_frames));
            start(
                crate::backends::script(script),
                Some(1.0),
                counted,
                Log::default(),
            )
            .unwrap()
        };

        let mut job = run_with(484);
        let warning = "video #0: 2 frames before the first keyframe cannot be decoded, and the encode leaves them out";
        assert_eq!(
            drain(&mut job).await,
            [
                JobEvent::Progress(0.5),
                JobEvent::Progress(1.0),
                JobEvent::Warning(warning.to_owned()),
            ]
        );
        let outcome = job.handle.wait().await;
        assert!(matches!(outcome, Ok(JobOutcome::SuccessWithWarnings)));

        // every frame encoded, more frames than the source holds, and
        // more missing than a decoder reorders
        for source_frames in [482, 480, 499] {
            let mut job = run_with(source_frames);
            assert_eq!(drain(&mut job).await.len(), 2, "{source_frames}");
            assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));
        }

        assert_eq!(
            leading_frames_warning("video #1", 1),
            "video #1: 1 frame before the first keyframe cannot be decoded, and the encode leaves it out"
        );
    }

    async fn drain(job: &mut Job) -> Vec<JobEvent> {
        let mut events = Vec::new();
        while let Some(event) = job.events.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn a_failure_carries_its_code_and_the_last_error_lines() {
        #[cfg(windows)]
        let script = "echo out_time_us=500000 & (for /L %i in (1,1,25) do @echo [error] line %i 1>&2) & echo [info] Conversion failed! 1>&2 & exit 3";
        #[cfg(not(windows))]
        let script = "echo out_time_us=500000; i=1; while [ $i -le 25 ]; do echo \"[error] line $i\" >&2; i=$((i+1)); done; echo '[info] Conversion failed!' >&2; exit 3";

        let mut job = fake(script);
        assert_eq!(drain(&mut job).await, [JobEvent::Progress(0.5)]);
        match job.handle.wait().await {
            Err(JobError::Failed {
                code: Some(3),
                errors,
            }) => {
                let last: Vec<String> = (6..=25).map(|i| format!("line {i}")).collect();
                assert_eq!(errors, last, "the last twenty, the info line skipped");
            }
            other => panic!("expected the failure, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_clean_exit_ends_at_full_progress() {
        #[cfg(windows)]
        let script =
            "echo out_time_us=500000 & echo progress=end & echo [info] size= 397KiB 1>&2 & exit 0";
        #[cfg(not(windows))]
        let script =
            "echo out_time_us=500000; echo progress=end; echo '[info] size= 397KiB' >&2; exit 0";

        let mut job = fake(script);
        assert_eq!(
            drain(&mut job).await,
            [JobEvent::Progress(0.5), JobEvent::Progress(1.0)],
            "ffmpeg's last block can end short"
        );
        assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));
    }

    #[tokio::test]
    async fn a_clean_exit_warns_of_what_the_log_says_went_wrong() {
        #[cfg(windows)]
        let script = "echo out_time_us=1000000 & echo [ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range 1>&2 & echo [af#0:1 @ 0000021746bd9e00] [info] Reconfiguring filter graph because audio parameters changed to 48000 Hz, 5.1(side), fltp 1>&2 & exit 0";
        #[cfg(not(windows))]
        let script = "echo out_time_us=1000000; echo '[ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range' >&2; echo '[af#0:1 @ 0000021746bd9e00] [info] Reconfiguring filter graph because audio parameters changed to 48000 Hz, 5.1(side), fltp' >&2; exit 0";

        let mut job = fake(script);
        let warning = |text: &str| JobEvent::Warning(text.to_owned());
        assert_eq!(
            drain(&mut job).await,
            [
                JobEvent::Progress(1.0),
                warning("ffmpeg concealed 1 decode error"),
                warning(
                    "audio #1 changes to 48000 Hz, 5.1(side) mid-track, and is converted to what it started as"
                ),
            ]
        );
        let outcome = job.handle.wait().await;
        assert!(matches!(outcome, Ok(JobOutcome::SuccessWithWarnings)));
    }

    #[tokio::test]
    async fn cancel_kills_ffmpeg() {
        #[cfg(windows)]
        let script = "echo out_time_us=100000 & ping -n 30 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo out_time_us=100000; sleep 30";

        let mut job = fake(script);
        assert!(job.events.recv().await.is_some(), "ffmpeg is running");
        job.handle.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(10), job.handle.wait())
            .await
            .expect("cancel must not hang");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_launch_names_ffmpeg() {
        let tools = Tools {
            ffmpeg: "definitely-not-a-real-ffmpeg".into(),
            ..Default::default()
        };
        let spawned = spawn(&tools, &[], &[], None, None, Log::default());
        assert!(matches!(
            spawned,
            Err(Error::JobSpawn { tool: "ffmpeg", .. })
        ));
    }
}
