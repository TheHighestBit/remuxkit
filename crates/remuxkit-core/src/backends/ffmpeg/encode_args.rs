use std::ffi::OsString;
use std::path::Path;

use super::file;
use super::hardware::{DecodedStream, decoder_pick_codec};
use super::video_encoder_args::{
    cpu_encoder_params, encode_level, encoder_args, encoder_rpus_off, encodes_10_bits,
    gpu_frame_filters, stream_metadata_args, writes_header_late,
};
use crate::dovi::constant_frame_rate;
use crate::probe::{
    AudioTrack, ContainerCrop, ContainerInfo, ExtendedSurround, Hdr10Info, TrackCommon, VideoTrack,
    known_colour,
};
use crate::spec::{
    AudioCodec, AudioEncode, CodecEncoder, Downmix, Encode, Takes, VideoCodec, VideoEncode,
};
use crate::static_hdr10::{MasteringDisplay, StaticHdr10};

/// The chroma sitings by ffprobe's names. zscale and ffmpeg's
/// `-chroma_sample_location` take the same names. A siting's index here is
/// its `chroma_sample_loc_type` in H.265
pub(super) const KNOWN_SITINGS: [&str; 6] =
    ["left", "center", "topleft", "top", "bottomleft", "bottom"];

/// The chroma sitings an AV1 stream can declare, by ffprobe's names. A
/// siting's index here, plus one, is its `chroma_sample_position` in AV1
const AV1_SITINGS: [&str; 2] = ["left", "topleft"];

/// The largest FLAC frame Android's FLAC decoder takes, in bytes. Playback
/// on Android stops at a larger frame
const ANDROID_FLAC_FRAME_LIMIT: u32 = 32 * 1024;

/// The most bytes a FLAC frame holds beside its samples. They are the
/// frame's header and CRC, and each channel's subframe header
const FLAC_FRAME_OVERHEAD: u32 = 64;

/// The most samples of a FLAC frame remuxkit writes, at any rate. ffmpeg
/// picks it itself at 44.1 and 48 kHz
const LARGEST_FLAC_BLOCK_SIZE: u32 = 4608;

/// The fewest samples of a FLAC frame remuxkit writes
const SMALLEST_FLAC_BLOCK_SIZE: u32 = 576;

/// What an encode run reads
pub(crate) enum EncodeInput<'a> {
    File(&'a Path),
    /// One track as a Matroska stream on stdin, which the mux or the copy
    /// feeds
    Feed,
}

/// One output of an encode run
pub(crate) enum EncodeOutput<'a> {
    Scratch {
        path: &'a Path,
        /// The `-output_ts_offset` of the file, in whole microseconds
        offset_micros: i64,
        tracks: Vec<EncodedTrack<'a>>,
    },
    /// The encoded tracks the mux or the copy keeps, as one stream on
    /// stdout. It is NUT where `writes_nut` holds, for a second ffmpeg to
    /// rewrap into Matroska, else Matroska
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
        /// The static HDR10 values the stream gets in place of those the
        /// decoder hands the encoder. A CPU encoder takes them as an
        /// option. A pass writes them into a GPU encoder's stream. `None`
        /// leaves the encoder the decoder's
        written_hdr10: Option<StaticHdr10>,
        /// How much later a scratch file holds each frame than ffmpeg reads
        /// it, in nanoseconds. ffmpeg starts the first shown frame of some
        /// MP4 tracks earlier than mkvmerge does
        /// (`ffmpeg_first_frame_shift_nanos`)
        first_frame_shift_nanos: i64,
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

    /// The encoder of a video encode. `None` for an audio encode
    pub(crate) fn video_encoder(&self) -> Option<CodecEncoder> {
        match self {
            EncodedTrack::Video { encode, .. } => Some(encode.codec_encoder()),
            EncodedTrack::Audio { .. } => None,
        }
    }

    /// The input's stream a video encode decodes. `None` for an audio
    /// encode
    pub(crate) fn decoded_stream(&self) -> Option<DecodedStream> {
        match *self {
            EncodedTrack::Video { stream, source, .. } => Some(DecodedStream {
                index: stream,
                codec: decoder_pick_codec(source),
            }),
            EncodedTrack::Audio { .. } => None,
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
        // the feed carries the input's own times, which the mux or the
        // copy places the encoded blocks by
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
            let made = track_args(track, *n, output);
            args.extend(made.into_iter().map(OsString::from));
            *n += 1;
        }

        // the two apply to the next output only. Without them the source's
        // tags and chapters land in it
        args.extend(["-map_metadata", "-1", "-map_chapters", "-1"].map(OsString::from));
        match output {
            EncodeOutput::Scratch {
                path,
                offset_micros,
                ..
            } => {
                // ffmpeg starts a file's times at 0. The offset moves them
                // to where the job puts the source's times
                if *offset_micros != 0 {
                    let offset = seconds_text(*offset_micros);
                    args.extend(["-output_ts_offset".into(), offset.into()]);
                }
                args.extend(["-f".into(), "matroska".into(), file(path)]);
            }
            // NUT moves every stream's times when one stream's first
            // decoding time is below 0, as a stream of B-frames' is. The
            // copy places the blocks by the times as they are
            EncodeOutput::Stdout { tracks } if writes_nut(tracks) => {
                let nut = ["-avoid_negative_ts", "disabled", "-f", "nut", "pipe:1"];
                args.extend(nut.map(OsString::from));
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

/// `micros` microseconds in seconds, as ffmpeg reads a duration: `0.021333`,
/// `-0.5`, and `2` for whole seconds. Each microsecond is written out.
/// ffmpeg drops any digit past them (`parseutils.c:685-696`)
pub(crate) fn seconds_text(micros: i64) -> String {
    decimal_seconds_text(micros, 6)
}

/// `count` units in seconds, a unit being the second's `digits`th decimal
/// place. 21333 at 6 digits is `0.021333`. The fraction's trailing zeros
/// are left out
fn decimal_seconds_text(count: i64, digits: usize) -> String {
    let sign = if count < 0 { "-" } else { "" };
    let magnitude = count.unsigned_abs();
    let per_second = 10u64.pow(digits as u32);
    let (whole, fraction) = (magnitude / per_second, magnitude % per_second);
    if fraction == 0 {
        return format!("{sign}{whole}");
    }

    let fraction = format!("{fraction:0digits$}");
    format!("{sign}{whole}.{}", fraction.trim_end_matches('0'))
}

/// Whether a run writes `tracks` to its stdout as NUT, for a second ffmpeg
/// to rewrap into Matroska.
///
/// An encoder that writes its stream's header late, such as Quick Sync's
/// AV1, writes it with its first packet. ffmpeg's Matroska muxer has
/// written the track's entry by then. It goes back to put the header in
/// only in a file it can seek in, and fails on a pipe. NUT takes the
/// header as it comes. The second ffmpeg's demuxer finds the header in the
/// first packets, before its muxer writes the entry
fn writes_nut(tracks: &[EncodedTrack]) -> bool {
    (tracks.iter())
        .filter_map(EncodedTrack::video_encoder)
        .any(writes_header_late)
}

/// The arguments of the ffmpeg that rewraps a run's stdout into Matroska,
/// when the run encodes `tracks` there. `None` when the run writes
/// Matroska itself
pub(crate) fn stdout_rewrap_args(tracks: &[EncodedTrack]) -> Option<Vec<OsString>> {
    writes_nut(tracks).then(rewrap_args)
}

/// The arguments of an ffmpeg that rewraps the NUT on its stdin into
/// Matroska on its stdout, with the times and the streams as they are
pub(crate) fn rewrap_args() -> Vec<OsString> {
    // the times are the ones the mux or the copy places the blocks by
    let input = ["-copyts", "-f", "nut", "-i", "pipe:0"];
    // the encode's tags land in the output otherwise
    let output = [
        "-map",
        "0",
        "-c",
        "copy",
        "-map_metadata",
        "-1",
        "-f",
        "matroska",
        "pipe:1",
    ];

    input
        .into_iter()
        .chain(output)
        .map(OsString::from)
        .collect()
}

/// The arguments of one encode of `output`. It is the output's `n`th
/// encode of its type, audio or video. A video encode into a scratch file
/// moves its frames by the track's first frame shift. A scratch file holds
/// each frame where mkvmerge times it. ffmpeg's Matroska muxer would
/// otherwise move every track of a file whose first frame lies before 0
fn track_args(track: &EncodedTrack, n: usize, output: &EncodeOutput) -> Vec<String> {
    let into_scratch = matches!(output, EncodeOutput::Scratch { .. });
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
            written_hdr10,
            first_frame_shift_nanos,
        } => {
            let shift_nanos = if into_scratch {
                first_frame_shift_nanos
            } else {
                0
            };
            let time_base = encode_time_base(encode, source, output);
            video_args(
                stream,
                encode,
                source,
                written_hdr10,
                shift_nanos,
                &time_base,
                n,
            )
        }
    }
}

/// The `-enc_time_base` of the encode of `source` into `output`. `demux`
/// keeps each frame's time as ffmpeg reads it. An AV1 file that ffmpeg
/// writes itself takes a constant frame rate of its track instead. ffmpeg's
/// IVF muxer writes a frame count into the file's header. Its demuxer reads
/// that count as a length in the file's time base as well
fn encode_time_base(encode: VideoEncode, source: &VideoTrack, output: &EncodeOutput) -> String {
    let own_file = matches!(output, EncodeOutput::Extraction { .. });
    let rate = (own_file && encode.codec == VideoCodec::Av1)
        .then(|| constant_frame_rate(source))
        .flatten();

    match rate {
        Some((rate, scale)) => format!("{scale}/{rate}"),
        None => "demux".to_owned(),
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
        AudioCodec::Flac => {
            // ffmpeg writes FLAC at 16 or 24 bits. A source of unknown depth,
            // such as a lossy one, comes out at 24
            let bits = if source.bit_depth.is_some_and(|depth| depth <= 16) {
                16
            } else {
                24
            };
            let block_size = flac_block_size(channels.unwrap_or(8), bits);
            args.extend([format!("-frame_size:a:{n}"), block_size.to_string()]);
        }
        AudioCodec::Opus | AudioCodec::Aac => {}
    }

    args
}

/// The samples in each frame of a FLAC encode. `bits` is the width of one
/// sample. A frame of that many samples is at most
/// `ANDROID_FLAC_FRAME_LIMIT` bytes even when FLAC stores them
/// uncompressed. FLAC decodes the same samples at any frame size. Smaller
/// frames compress a little worse
fn flac_block_size(channels: u32, bits: u32) -> u32 {
    // a stereo frame may store its side channel, which takes one bit more
    let side_bit = u32::from(channels == 2);
    let frame_bytes =
        |samples: u32| (samples * (channels * bits + side_bit)).div_ceil(8) + FLAC_FRAME_OVERHEAD;
    let mut samples = LARGEST_FLAC_BLOCK_SIZE;
    while samples > SMALLEST_FLAC_BLOCK_SIZE && frame_bytes(samples) > ANDROID_FLAC_FRAME_LIMIT {
        samples /= 2;
    }

    samples
}

/// The arguments of the `n`th video encode of an output. It encodes
/// stream `stream` of the input, which the probe has as `source`. The
/// stream gets `written_hdr10` in place of the values the decoder hands
/// the encoder. Each frame comes out `shift_nanos` later than ffmpeg reads
/// it. `time_base` is the encode's `-enc_time_base`
fn video_args(
    stream: u64,
    encode: VideoEncode,
    source: &VideoTrack,
    written_hdr10: Option<StaticHdr10>,
    shift_nanos: i64,
    time_base: &str,
    n: usize,
) -> Vec<String> {
    let mut args = vec!["-map".to_owned(), format!("0:{stream}")];
    let ten_bit = encodes_10_bits(source);
    let level = encode_level(encode, source);
    args.extend(encoder_args(encode, ten_bit, level, n));
    // each frame keeps its time. Without the two, ffmpeg counts the frames
    // by the frame rate and rounds their times again
    args.extend([format!("-fps_mode:v:{n}"), "passthrough".to_owned()]);
    args.extend([format!("-enc_time_base:v:{n}"), time_base.to_owned()]);
    args.extend(encoder_rpus_off(encode.encoder, n));

    // measure_filters reuses video_filters, so the shift, the side data,
    // the format and the upload stay out of it
    let mut filters: Vec<String> = first_frame_shift_filter(shift_nanos).into_iter().collect();
    filters.extend(video_filters(encode, source));
    filters.extend(static_side_data_filter(encode, source, written_hdr10));
    filters.extend(gpu_frame_filters(encode.encoder, ten_bit));
    if !filters.is_empty() {
        args.extend([format!("-filter:v:{n}"), filters.join(",")]);
    }

    args.extend(stream_metadata_args(encode, source, n));
    args.extend(
        cpu_encoder_params(encode, written_hdr10, n)
            .into_iter()
            .flatten(),
    );

    args
}

/// The filter that moves each frame `nanos` nanoseconds later. The move is
/// rounded to the nearest tick of the frames' time base. `setpts` would
/// drop the fraction of a tick instead. `None` for no move
fn first_frame_shift_filter(nanos: i64) -> Option<String> {
    if nanos == 0 {
        return None;
    }

    let seconds = decimal_seconds_text(nanos, 9);

    Some(format!("setpts=PTS+round({seconds}/TB)"))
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

/// The filter that takes static HDR10 side data off the frames of the
/// encode of `source`. An encode that `frames_lose_static_side_data` names
/// loses the mastering display and the light level alike, when a pass
/// gives its stream `written_hdr10`. Any other encode loses a display that
/// is not whole (`half_display_filter`)
fn static_side_data_filter(
    encode: VideoEncode,
    source: &VideoTrack,
    written_hdr10: Option<StaticHdr10>,
) -> Option<String> {
    if !frames_lose_static_side_data(encode) || written_hdr10.is_none() {
        return half_display_filter(source);
    }

    let deleted = ["MASTERING_DISPLAY_METADATA", "CONTENT_LIGHT_LEVEL"]
        .map(|side_data| format!("sidedata=mode=delete:type={side_data}"));

    Some(deleted.join(","))
}

/// Whether the frames of `encode` lose their static HDR10 side data when a
/// pass writes other values into its stream. A GPU's AV1 does. Its encoder
/// would write the frames' values into its av1C. That av1C would disagree
/// with the frames the pass writes. ffmpeg's track entry of the encode then
/// holds no light level
pub(crate) fn frames_lose_static_side_data(encode: VideoEncode) -> bool {
    encode.codec == VideoCodec::Av1 && encode.encoder.on_gpu()
}

/// The filter that takes the mastering display of `source` off the frames
/// of its encode when the display is not whole. ffmpeg hands an encoder a
/// display's primaries and its luminances apart. x265, SVT-AV1 and NVENC
/// take the display as it is, and write zeros in place of the half it
/// lacks. `None` for a source with a whole display or none
fn half_display_filter(source: &VideoTrack) -> Option<String> {
    let values = source.static_values()?;
    let luminance = values.min_luminance.is_some() || values.max_luminance.is_some();
    let display = luminance || values.mastering_primaries.is_some();
    let half = display && whole_mastering_display(values).is_none();

    half.then(|| "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA".to_owned())
}

/// The mastering display of the static values `values`, when ffmpeg would
/// hand it an encoder whole. ffmpeg reads a display's primaries from
/// Matroska only with every coordinate above 0, and its luminances only
/// with their floor, and their peak above it. `None` without such a
/// display
pub(crate) fn whole_mastering_display(values: Hdr10Info) -> Option<MasteringDisplay> {
    let primaries = values.mastering_primaries?;
    let (max_luminance, min_luminance) = (values.max_luminance?, values.min_luminance?);
    let whole = (min_luminance >= 0.0 && max_luminance > min_luminance)
        && primaries.coordinates().all(|coordinate| coordinate > 0.0);

    whole.then_some(MasteringDisplay {
        primaries,
        max_luminance,
        min_luminance,
    })
}

/// The crop filter of an encode of `source`, and the width and height the
/// encode scales the cropped picture to. Both are in pixels of the picture
/// as the container shows it. `None` for a crop or a scale the encode
/// leaves out
pub(super) fn crop_and_scale(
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
pub(super) fn crop_filter((width, height): (u32, u32), left: u32, top: u32) -> String {
    format!("crop={width}:{height}:{left}:{top}")
}

/// The chroma siting of `source` by ffprobe's name. `None` when it is
/// unknown or unspecified
pub(crate) fn known_siting(source: &VideoTrack) -> Option<&str> {
    (source.chroma_location.as_deref()).filter(|siting| is_known_siting(siting))
}

/// The chroma siting of `source` as H.265's `chroma_sample_loc_type`.
/// `None` when it is unknown or unspecified
pub(crate) fn h265_siting(source: &VideoTrack) -> Option<u8> {
    let siting = known_siting(source)?;
    let at = KNOWN_SITINGS.iter().position(|known| *known == siting)?;

    u8::try_from(at).ok()
}

/// The chroma siting of `source` as AV1's `chroma_sample_position`: 1 for
/// left, 2 for top-left. `None` for a siting AV1 has no value for, and
/// when it is unknown or unspecified
pub(super) fn av1_siting(source: &VideoTrack) -> Option<u8> {
    let siting = known_siting(source)?;
    let at = AV1_SITINGS.iter().position(|known| *known == siting)?;

    u8::try_from(at + 1).ok()
}

/// AV1's `chroma_sample_position` `position` by ffprobe's name. 0 is
/// unspecified, and 3 is reserved
pub(crate) fn av1_siting_name(position: u8) -> &'static str {
    match position {
        0 => "unspecified",
        _ => (AV1_SITINGS.get(usize::from(position) - 1)).map_or("reserved", |siting| siting),
    }
}

/// Whether `siting` names a chroma siting by ffprobe's name. `unknown` and
/// `unspecified` name none
pub(crate) fn is_known_siting(siting: &str) -> bool {
    KNOWN_SITINGS.contains(&siting)
}

/// The chroma siting the stream of an encode of `source` declares. Every
/// encode is given the source's siting. A frame a GPU decoded has lost
/// it. `None` when the source's siting is unknown. `None` too for an AV1
/// encode of a siting AV1 has no value for
pub(crate) fn encode_siting(encode: VideoEncode, source: &VideoTrack) -> Option<&str> {
    let siting = known_siting(source)?;

    match encode.codec {
        VideoCodec::Hevc => Some(siting),
        VideoCodec::Av1 => AV1_SITINGS.contains(&siting).then_some(siting),
    }
}

/// Whether ffmpeg decodes the picture of `source` as full range. The
/// decoded frame's own range wins over the container's, as in
/// `container_colour_filter`
pub(crate) fn decodes_full_range(source: &VideoTrack) -> bool {
    source.declared_colour(|colour| &colour.range) == Some("pc")
}

/// The filters on the picture that a measurement of `source` reads. They
/// are the filters of the track's `encode`, without a GPU encode's format
/// and upload. The measured picture is then the output's. A track without
/// an encode gets no filters. `container` is the file the track is in.
///
/// The feed of a Matroska track holds its crop, which ffmpeg's decode
/// takes off. The feed of an MP4 track holds none, as mkvmerge's copy of
/// the track holds none. ffmpeg's encode of an MP4 takes its container's
/// crop off the picture it reads. So the measurement of the encode takes it
/// off first, with the filter ffmpeg's command line puts there
/// (`ffmpeg_filter.c:1903-1912`)
pub(crate) fn measure_filters(
    encode: Option<VideoEncode>,
    source: &VideoTrack,
    container: &ContainerInfo,
) -> Vec<String> {
    let Some(encode) = encode else {
        return Vec::new();
    };
    let mp4_crop = source.cropping.filter(|_| container.is_mp4());
    let mut filters: Vec<String> = mp4_crop.map(container_crop_filter).into_iter().collect();
    filters.extend(video_filters(encode, source));

    filters
}

/// The filter by which ffmpeg's command line takes a container's crop
/// `crop` off a decoded picture
fn container_crop_filter(crop: ContainerCrop) -> String {
    let ContainerCrop {
        left,
        right,
        top,
        bottom,
    } = crop;

    format!("crop=w=iw-{left}-{right}:h=ih-{top}-{bottom}:x={left}:y={top}")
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
        .filter(|(_, _, frame)| known_colour(frame).is_none())
        .filter_map(|(param, container, _)| Some(format!("{param}={}", known_colour(container)?)))
        .collect();

    (!params.is_empty()).then(|| format!("setparams={}", params.join(":")))
}

/// The muxer of the file format an extraction of the encode `track` is
/// written in
pub(super) fn muxer(track: &EncodedTrack) -> &'static str {
    match track {
        EncodedTrack::Audio { encode, .. } => match encode.codec {
            AudioCodec::Flac => "flac",
            AudioCodec::Opus => "opus",
            AudioCodec::Aac => "adts",
            AudioCodec::Eac3 => "eac3",
            AudioCodec::Ac3 => "ac3",
        },
        EncodedTrack::Video { encode, .. } => video_muxer(encode.codec),
    }
}

/// The muxer of a bare stream of `codec`: Annex B for HEVC, IVF for AV1
pub(super) fn video_muxer(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "ivf",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Hdr10Info, Track};
    use crate::spec::{PictureCrop, Preset, ScaleToFit, VideoEncoder, X265Preset};
    use crate::static_hdr10::tests::{P3_1000, P3_1000_PROBED, P3_D65};

    pub(crate) fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    /// A probed audio track of `codec`
    pub(crate) fn source(codec: &str, channels: u32, layout: &str, sample_rate: u32) -> AudioTrack {
        let Track::Audio(mut audio) = crate::testing::audio(1) else {
            unreachable!()
        };
        audio.common.codec = codec.to_owned();
        audio.channels = Some(channels);
        audio.channel_layout = Some(layout.to_owned());
        audio.sample_rate = Some(sample_rate);
        audio
    }

    pub(crate) fn encoding(codec: AudioCodec, bitrate_kbps: Option<u32>) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        }
    }

    /// The encode of `source` as stream `stream`
    pub(crate) fn encoded(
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
    pub(crate) fn uhd_picture() -> VideoTrack {
        let Track::Video(video) = crate::testing::video(0) else {
            unreachable!()
        };

        VideoTrack {
            width: 3840,
            height: 2160,
            ..*video
        }
    }

    pub(crate) fn x265(crf: u8, preset: X265Preset) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            quality: crf,
            preset: Some(Preset::X265(preset)),
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        }
    }

    #[test]
    fn a_video_encode_keeps_each_frames_time_and_writes_no_dolby_vision() {
        let source = uhd_picture();
        let hevc = EncodedTrack::Video {
            stream: 0,
            encode: x265(18, X265Preset::Slow),
            source: &source,
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        };
        let outputs = [EncodeOutput::Scratch {
            path: Path::new("scratch.mkv"),
            offset_micros: 83_000,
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

    /// A 10-bit picture of 3840 by 2160 pixels with topleft chroma and
    /// declared colour
    fn topleft_picture() -> VideoTrack {
        VideoTrack {
            pix_fmt: Some("yuv420p10le".to_owned()),
            color: ColorInfo {
                primaries: Some("bt2020".to_owned()),
                transfer: Some("smpte2084".to_owned()),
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
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        };
        let outputs = [EncodeOutput::Scratch {
            path: Path::new("scratch.mkv"),
            offset_micros: 0,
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
        // the arguments hold no -filter_hw_device. The device arguments ahead
        // of them hold it, once for both uploading encodes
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
        let matroska = ContainerInfo {
            format: Some("matroska,webm".to_owned()),
            ..ContainerInfo::default()
        };
        assert_eq!(
            measure_filters(Some(vulkan), &source, &matroska),
            ["zscale=1920:1080:filter=spline36:chromalin=topleft:chromal=topleft"]
        );
        let unscaled = VideoEncode {
            scale: None,
            ..vulkan
        };
        assert!(measure_filters(Some(unscaled), &source, &matroska).is_empty());
    }

    /// ffmpeg's decode of a Matroska feed takes the track's crop off. An MP4
    /// track's feed holds no crop, and ffmpeg's encode of the MP4 takes it off.
    /// The measurement of the encode takes it off first, as ffmpeg's command
    /// line does
    #[test]
    fn the_measurement_of_an_mp4_encode_takes_the_containers_crop_off_first() {
        let mut source = topleft_picture();
        source.cropping = Some(ContainerCrop {
            left: 2,
            right: 4,
            top: 140,
            bottom: 140,
        });
        let in_format = |format: &str| ContainerInfo {
            format: Some(format.to_owned()),
            ..ContainerInfo::default()
        };
        let (mp4, matroska) = (
            in_format("mov,mp4,m4a,3gp,3g2,mj2"),
            in_format("matroska,webm"),
        );
        let encode = x265(18, X265Preset::Slow);

        let crop = "crop=w=iw-2-4:h=ih-140-140:x=2:y=140";
        assert_eq!(measure_filters(Some(encode), &source, &mp4), [crop]);
        assert!(measure_filters(Some(encode), &source, &matroska).is_empty());
        // a measurement of the track itself reads the picture mkvmerge's copy
        // of the MP4 shows, which holds no crop
        assert!(measure_filters(None, &source, &mp4).is_empty());
    }

    #[test]
    fn the_stream_of_every_encode_declares_the_sources_siting() {
        let source = topleft_picture();
        let x265 = x265(18, X265Preset::Slow);
        assert_eq!(encode_siting(x265, &source), Some("topleft"));

        // AV1 has no value for a center siting
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..x265
        };
        assert_eq!(encode_siting(av1, &source), Some("topleft"));
        let center = VideoTrack {
            chroma_location: Some("center".to_owned()),
            ..source
        };
        assert_eq!(encode_siting(av1, &center), None);
        assert_eq!(encode_siting(x265, &center), Some("center"));

        // an AV1 stream declares its siting by number
        let names = [0, 1, 2, 3].map(av1_siting_name);
        assert_eq!(names, ["unspecified", "left", "topleft", "reserved"]);
    }

    #[test]
    fn an_encode_takes_a_mastering_display_that_is_not_whole_off_its_frames() {
        let svt_av1 = VideoEncode {
            codec: VideoCodec::Av1,
            preset: Some(Preset::SvtAv1(4)),
            ..x265(30, X265Preset::Slow)
        };
        let source = |hdr10| VideoTrack {
            hdr10: Some(hdr10),
            ..topleft_picture()
        };
        let delete = "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA";

        let whole = source(P3_1000_PROBED);
        assert_eq!(whole_mastering_display(P3_1000_PROBED), Some(P3_1000));
        assert_eq!(half_display_filter(&whole), None);

        // ffmpeg reads no primaries with a coordinate of 0, and no luminance
        // without its floor or with its peak no higher than it
        let mut zeroed = P3_D65;
        zeroed.white_point.1 = 0.0;
        let halves = [
            Hdr10Info {
                mastering_primaries: None,
                ..P3_1000_PROBED
            },
            Hdr10Info {
                mastering_primaries: Some(zeroed),
                ..P3_1000_PROBED
            },
            Hdr10Info {
                min_luminance: None,
                ..P3_1000_PROBED
            },
            Hdr10Info {
                max_luminance: Some(0.005),
                ..P3_1000_PROBED
            },
        ];
        let encodes = [svt_av1, x265(18, X265Preset::Slow)];
        let cases = halves
            .into_iter()
            .flat_map(|half| encodes.map(|encode| (half, encode)));
        for (half, encode) in cases {
            assert_eq!(whole_mastering_display(half), None, "{half:?}");
            let half = source(half);
            let args = video_args(0, encode, &half, None, 0, "demux", 0);
            let filters = args.iter().position(|arg| arg == "-filter:v:0");
            assert_eq!(
                filters.map(|at| &args[at + 1][..]),
                Some(delete),
                "{encode:?}"
            );
        }

        // a source with a light level alone has no display to take off
        let unlit = Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            ..Hdr10Info::default()
        };
        assert_eq!(half_display_filter(&source(unlit)), None);
    }

    #[test]
    fn an_uncompressed_flac_frame_is_at_most_32_kib() {
        // stereo keeps ffmpeg's own size at 48 kHz
        assert_eq!(flac_block_size(2, 16), 4608);
        assert_eq!(flac_block_size(2, 24), 4608);
        assert_eq!(flac_block_size(6, 16), 2304);
        assert_eq!(flac_block_size(6, 24), 1152);
        assert_eq!(flac_block_size(8, 16), 1152);
        assert_eq!(flac_block_size(8, 24), 1152);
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
            parallelism: None,
        };
        let av1 = EncodedTrack::Video {
            stream: 0,
            encode: svt_av1,
            source: &picture,
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        };
        let flac = encoded(1, encoding(AudioCodec::Flac, None), &truehd);
        let ac3 = encoded(1, encoding(AudioCodec::Ac3, Some(640)), &truehd);

        let outputs = [
            EncodeOutput::Scratch {
                path: Path::new("scratch.mkv"),
                offset_micros: 0,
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
                "-map", "0:1", "-c:a:0", "flac", "-frame_size:a:0", "1152",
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
    fn an_av1_file_of_a_constant_frame_rate_counts_its_times_in_that_rate() {
        let time_base = |picture: &VideoTrack, encode: VideoEncode, extracted: bool| {
            let track = EncodedTrack::Video {
                stream: 0,
                encode,
                source: picture,
                written_hdr10: None,
                first_frame_shift_nanos: 0,
            };
            let output = match extracted {
                true => EncodeOutput::Extraction {
                    path: Path::new("out.ivf"),
                    track,
                },
                false => EncodeOutput::Scratch {
                    path: Path::new("scratch.mkv"),
                    offset_micros: 0,
                    tracks: vec![track],
                },
            };
            let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &[output]);
            let args = strs(&args);
            let at = (args.iter())
                .position(|arg| *arg == "-enc_time_base:v:0")
                .expect("every video encode has a time base");

            args[at + 1].to_owned()
        };
        let av1 = crate::testing::svt_av1_encode();
        let mut film = uhd_picture();
        film.frame_rate = Some(crate::probe::Rational {
            num: 24000,
            den: 1001,
        });
        film.common.frames = Some(1000);
        film.common.duration_secs = Some(41.708);
        assert_eq!(time_base(&film, av1, true), "1001/24000");

        // a Matroska scratch file and an HEVC stream hold no such count
        assert_eq!(time_base(&film, av1, false), "demux");
        let hevc = crate::testing::x265_encode();
        assert_eq!(time_base(&film, hevc, true), "demux");

        // without a frame count, a DefaultDuration of one frame says so
        let mut uncounted = film.clone();
        uncounted.common.frames = None;
        uncounted.header = None;
        assert_eq!(time_base(&uncounted, av1, true), "demux");
        uncounted.header = Some(crate::probe::TrackHeader {
            default_duration: Some(41_708_333),
            ..Default::default()
        });
        assert_eq!(time_base(&uncounted, av1, true), "1001/24000");

        // a variable frame rate's frames leave its steps half empty
        let variable = VideoTrack {
            frame_rate: Some(crate::probe::Rational { num: 50, den: 1 }),
            ..film.clone()
        };
        assert_eq!(time_base(&variable, av1, true), "demux");

        // a DefaultDuration of 42 ms is 23.976 fps rounded, and its frames
        // drift off the steps of its own rate
        let rounded = VideoTrack {
            frame_rate: Some(crate::probe::Rational { num: 500, den: 21 }),
            ..film
        };
        assert_eq!(time_base(&rounded, av1, true), "demux");
    }

    #[test]
    fn a_video_extraction_is_written_in_its_codecs_own_format() {
        let picture = uhd_picture();
        let extraction_of = |encode| {
            muxer(&EncodedTrack::Video {
                stream: 0,
                encode,
                source: &picture,
                written_hdr10: None,
                first_frame_shift_nanos: 0,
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
                offset_micros: 500_000,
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
                "-map", "0:1", "-c:a:0", "flac", "-frame_size:a:0", "1152",
                "-map_metadata", "-1", "-map_chapters", "-1",
                "-f", "flac", "file:-out.flac",
            ]
        );

        // an offset is written in whole microseconds, and an offset of 0
        // not at all
        let offset_of = |offset_micros| {
            let outputs = [EncodeOutput::Scratch {
                path: Path::new("scratch.mka"),
                offset_micros,
                tracks: vec![flac],
            }];
            let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &outputs);
            let args = strs(&args);
            let at = args.iter().position(|arg| *arg == "-output_ts_offset");
            at.map(|at| args[at + 1].to_owned())
        };
        assert_eq!(offset_of(0), None);
        assert_eq!(offset_of(21_333).as_deref(), Some("0.021333"));
        assert_eq!(offset_of(-83_417).as_deref(), Some("-0.083417"));
        assert_eq!(offset_of(-500_000).as_deref(), Some("-0.5"));
        assert_eq!(offset_of(2_000_000).as_deref(), Some("2"));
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
    fn quick_syncs_av1_on_stdout_is_written_as_nut_and_rewrapped_into_matroska() {
        let picture = uhd_picture();
        let qsv_av1 = crate::testing::qsv_av1_encode();
        let encoded = |encode| EncodedTrack::Video {
            stream: 0,
            encode,
            source: &picture,
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        };
        let outputs = [EncodeOutput::Stdout {
            tracks: vec![encoded(qsv_av1)],
        }];
        let args = strs(&encode_args(&EncodeInput::Feed, &outputs)).join(" ");
        assert!(
            args.ends_with(" -avoid_negative_ts disabled -f nut pipe:1"),
            "{args}"
        );
        // the stream's siting and colour are written before the rewrap
        assert!(args.contains("-bsf:v:0 av1_metadata="), "{args}");

        let rewrap = stdout_rewrap_args(&[encoded(qsv_av1)]).unwrap();
        assert_eq!(
            strs(&rewrap).join(" "),
            "-copyts -f nut -i pipe:0 -map 0 -c copy -map_metadata -1 -f matroska pipe:1"
        );
        // each other encoder writes its header when it opens
        let software = encoded(x265(18, X265Preset::Slow));
        assert_eq!(stdout_rewrap_args(&[software]), None);
        let qsv_hevc = VideoEncode {
            codec: VideoCodec::Hevc,
            ..qsv_av1
        };
        assert_eq!(stdout_rewrap_args(&[encoded(qsv_hevc)]), None);
        // a stream of two encodes is rewrapped when one of them needs it
        assert!(stdout_rewrap_args(&[software, encoded(qsv_av1)]).is_some());
    }

    #[test]
    fn each_encode_takes_what_its_encoder_and_its_source_need() {
        // the options of an encode after its codec and its rate
        let rules = |encode: AudioEncode, source: &AudioTrack| {
            let track = encoded(1, encode, source);
            let skipped = if encode.bitrate_kbps.is_some() { 6 } else { 4 };
            let output = EncodeOutput::Scratch {
                path: Path::new("scratch.mka"),
                offset_micros: 0,
                tracks: vec![track],
            };
            track_args(&track, 0, &output).split_off(skipped)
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
        assert_eq!(
            rules(surround, &truehd),
            ["-filter:a:0", &matrix("5.1"), "-frame_size:a:0", "1152"]
        );

        // the encoder's own, through the matrix too
        for codec in [AudioCodec::Eac3, AudioCodec::Ac3, AudioCodec::Aac] {
            let own = rules(encoding(codec, Some(640)), &truehd);
            assert_eq!(own, ["-filter:a:0", &matrix("5.1")], "{codec}");
        }

        // all eight channels as they are
        let opus = rules(encoding(AudioCodec::Opus, Some(512)), &truehd);
        assert_eq!(opus, ["-mapping_family:a:0", "1"]);
        // a FLAC frame is at most 32 KiB. Stereo keeps ffmpeg's own size
        let flac = encoding(AudioCodec::Flac, None);
        assert_eq!(rules(flac, &truehd), ["-frame_size:a:0", "1152"]);
        let stereo_16 = AudioTrack {
            bit_depth: Some(16),
            ..source("flac", 2, "stereo", 48_000)
        };
        assert_eq!(rules(flac, &stereo_16), ["-frame_size:a:0", "4608"]);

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
        assert_eq!(
            rules(flac, &eac3),
            ["-frame_size:a:0", "1152"],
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
}
