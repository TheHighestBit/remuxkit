mod audio_facts;
mod av1;
mod avi_head;
mod coded_headers;
pub(crate) mod colour_names;
mod convert;
pub mod details;
#[cfg(test)]
mod details_tests;
pub mod display;
#[cfg(test)]
mod end_tag_bytes_tests;
mod ffprobe_object;
mod first_packets;
mod irregular_text_line;
mod level;
mod matroska_identity;
mod mp4_answers;
mod mp4_covers;
#[cfg(test)]
mod mp4_first_frame_tests;
mod mp4_tracks;
#[cfg(test)]
mod mp4_tracks_tests;
mod mpeg_video_start;
#[cfg(test)]
mod mpeg_video_start_tests;
mod ogg_comments;
#[cfg(test)]
mod ogg_comments_tests;
mod ogg_pages;
#[cfg(test)]
mod ogg_pages_tests;
mod sound_file_extras;
#[cfg(test)]
mod sound_file_extras_tests;
mod source_chapters;
#[cfg(test)]
mod source_chapters_tests;
mod ssa_event_lines;
#[cfg(test)]
mod ssa_event_lines_tests;
mod subrip_timing_lines;
#[cfg(test)]
mod subrip_timing_lines_tests;
#[cfg(test)]
mod text_copy_facts_tests;
mod text_encoding;
#[cfg(test)]
mod text_encoding_tests;
mod text_for_ffmpeg;
#[cfg(test)]
mod text_for_ffmpeg_tests;
mod types;

pub(crate) use audio_facts::{
    ac3_channels, ac3_syncframe_bytes, dts_frame_bytes, starts_with_a_major_sync,
};
pub use coded_headers::CodedHeaders;
pub(crate) use coded_headers::some_values;
pub(crate) use ffprobe_object::member;
pub use ffprobe_object::{FfprobeMembers, FfprobeObject, FfprobeValue};
pub use irregular_text_line::{
    IrregularLine, IrregularTextLine, SubtitleText, WhyNothingIsWritten,
};
pub(crate) use level::CodedLevel;
pub use level::{Tier, VideoLevel};
pub(crate) use matroska_identity::font_media_type;
pub use mp4_answers::{LeftOut, Mp4Answer, Mp4Facts, Mp4Feature, Mp4Refusal, Uncarried};
pub(crate) use mp4_covers::{mp4_cover_images, mp4_cover_name};
pub use source_chapters::{ChapterNames, SourceChapter, SourceChapters, chapters_in_editions};
pub use types::*;

pub use crate::dovi::{hdr10plus_file, rpu_file};
use avi_head::read_avi_head;
pub(crate) use convert::pix_fmt_bit_depth;
use first_packets::read_first_packets;
use mp4_tracks::{FirstKeptBlock, Mp4TrackRead, attach_mp4_tracks, read_mp4};
use mpeg_video_start::read_mpeg_video_start;
pub(crate) use ogg_comments::{Comment, comments_of_header};
pub(crate) use ogg_pages::first_packets_of_file;
use ogg_pages::read_ogg_facts;
pub(crate) use sound_file_extras::end_tags_of_file;
use sound_file_extras::{
    has_correction_file, read_end_tag, read_end_tag_bytes, read_flac_rate_unstated,
};
use source_chapters::RawChapter;
use text_encoding::read_text_facts;
pub(crate) use text_encoding::subtitle_text_of;
pub(crate) use text_for_ffmpeg::text_for_ffmpeg;

use std::path::{Path, PathBuf};

use muxkit::Identity;
use serde::Deserialize;

use crate::backends::{ffmpeg, ffprobe};
use crate::dovi::{self, HevcStart, StreamFormat, frame_rate_fraction, whole_ivf_frames};
use crate::error::{Error, ProbeError};
use crate::mp4;
use crate::mux::VpxCodec;
use crate::spec::{PictureCrop, VideoCodec};
use crate::tools::Tools;

/// Top-level document shape of `ffprobe -print_format json` output
#[derive(Debug, serde::Deserialize)]
struct RawProbeOutput {
    #[serde(default)]
    streams: Vec<RawStream>,
    #[serde(default)]
    format: RawFormat,
    #[serde(default)]
    chapters: Vec<RawChapter>,
}

/// Ceiling for the best-effort enrichment probes
const SOFT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The reason of an MP4 file whose read runs past `SOFT_TIMEOUT`, or stops
/// short
const UNFINISHED_READ: &str = "the read did not finish";

/// Probe `input` with specific tool executables.
///
/// ffprobe reads the streams and the format, and the probe fails without
/// it. The reads below are best-effort.
///
/// - Beside ffprobe: the first frame of the first video track, a Matroska
///   file's entries and attachments, and an MP4 file's covers and tracks.
///   remuxkit's own reader reads the MP4's tracks, and the start of each
///   HEVC and AV1 track's stream. A file it cannot read keeps ffprobe's
///   view, with the reader's reason on the container. A file without a
///   video track has no frame to stop the read of the first frame at. That
///   read is stopped once ffprobe tells the tracks.
/// - Then, beside each other: the first frames of each AC-3, E-AC-3,
///   TrueHD and DTS track and of a transport stream's AAC, the first frame
///   of each further video track, and the start of each video track
///   (`read_track_starts`). An MP4 video track whose first frame is not of
///   the reader's first block is read once more there, without its edit
///   list (`first_kept_frame`).
/// - A Blu-ray LPCM track that ffmpeg does not decode is read for the bits
///   of its samples, and a DTS track of a program stream for the bytes
///   ahead of its first frame (`read_first_packets`).
/// - An IVF file's frame times give its length and its bit rate. They give
///   its frame rate where its header holds a time base.
/// - A file of text subtitles is read for how its text is encoded, and a
///   script for the order of its events' fields. Both are read for the
///   first line that ffmpeg's reader reads unlike mkvmerge's.
/// - A FLAC or WavPack file is read for the tag it ends with. A WavPack
///   file's correction file is looked for beside it.
/// - A bare TrueHD or MLP file is read for whether it starts with an access
///   unit that has a major sync.
/// - A bare H.264 stream is read for what its first SPS says of its
///   pictures.
/// - An Ogg file's pages are read for its logical streams and for a missing
///   page, and its first stream's comments for chapters.
/// - A bare MPEG-1 or MPEG-2 video stream is read for whether it starts
///   with a sequence header and an I picture.
///
/// Must be called from within a tokio runtime.
pub async fn probe_with(tools: &Tools, input: &Path) -> Result<MediaInfo, Error> {
    const METADATA_ARGS: &[&str] = &[
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_streams",
        "-show_format",
        "-show_chapters",
        "-show_error",
    ];

    // ffprobe's own words for these are "Permission denied" and a
    // damaged file
    match tokio::fs::metadata(input).await {
        Ok(m) if m.is_dir() => return Err(ProbeError::Folder.at(input)),
        Ok(m) if m.len() == 0 => return Err(ProbeError::Empty.at(input)),
        _ => {}
    }

    let mut first_frame = Box::pin(frame_probe(tools, input, 0, None));
    let head = async {
        tokio::join!(
            ffprobe::run(tools, METADATA_ARGS, input),
            tokio::time::timeout(SOFT_TIMEOUT, read_entries_or_mp4(input.to_owned())),
        )
    };
    tokio::pin!(head);
    let mut first_read = None;
    let (metadata, container_read) = tokio::select! {
        read = &mut head => read,
        read = &mut first_frame => {
            first_read = Some(read);
            head.await
        }
    };

    let metadata = metadata.map_err(|e| e.at(input))?;
    let container_read = container_read.ok().flatten();
    let writing_app = writing_app(container_read.as_ref());
    let mut info = parse(&metadata, writing_app).map_err(|e| e.at(input))?;
    let mp4_starts = attach_container_read(&mut info, container_read);
    let audio_tracks = audio_fact_tracks(&info);
    let video_count = video_tracks(&info.tracks);
    // ffprobe reads a file without video to its end for a first frame. The
    // drop of its read kills it
    let first_read = match first_read {
        _ if video_count == 0 => {
            drop(first_frame);
            None
        }
        Some(read) => read,
        None => first_frame.await,
    };
    let first_block = |nth: usize| {
        (mp4_starts.iter())
            .find(|(place, _)| *place == nth)
            .and_then(|(_, start)| start.first_block)
    };
    let video_frames = async {
        let first = first_kept_frame(tools, input, 0, first_read, first_block(0)).await;
        let mut frames = vec![first];
        for nth in 1..video_count {
            let first_read = frame_probe(tools, input, nth, None).await;
            frames.push(first_kept_frame(tools, input, nth, first_read, first_block(nth)).await);
        }
        frames
    };
    let (audio_frames, video_frames, track_starts) = tokio::join!(
        ffmpeg::first_audio_frames(tools, input, &audio_tracks),
        video_frames,
        read_track_starts(input, &info)
    );

    let frames: Vec<Option<&[u8]>> = video_frames.iter().map(Option::as_deref).collect();
    enrich(&mut info, &frames, &audio_frames, &[]);
    read_first_packets(tools, input, &mut info).await;
    attach_track_starts(&mut info.tracks, track_starts);
    // the container read holds an MP4 track's start, which
    // `read_track_starts` does not read
    attach_track_starts(&mut info.tracks, mp4_starts);
    if info.container.is_ivf() {
        set_ivf_facts_from_its_frames(input, &mut info).await;
    }
    let text = read_text_facts(input, &info.container).await;
    info.container.text_encoding = text.encoding;
    info.container.text_read_from_a_copy = text.read_from_a_copy;
    info.container.irregular_text_line = text.irregular_line;
    info.container.end_tag = read_end_tag(input, &info.container).await;
    info.container.end_tag_bytes = read_end_tag_bytes(input, &info.container).await;
    info.container.correction_file = has_correction_file(input, &info.container).await;
    audio_facts::read_bare_truehd_start(&mut info, input).await;
    info.container.h264_first_sps = read_h264_first_sps(input, &info.container).await;
    info.container.avi_streams = read_avi_head(input, &info).await;
    info.container.flac_rate_unstated = read_flac_rate_unstated(input, &info.container).await;
    // the planner takes an Ogg file of one track alone
    if info.tracks.len() == 1 {
        info.container.ogg = read_ogg_facts(input, &info.container).await;
    }
    info.container.mpeg_video_starts_at_an_i_picture =
        read_mpeg_video_start(input, &info.container).await;

    Ok(info)
}

/// Gives the IVF file `input` the frame rate and the length its frames'
/// times give, and the bit rate its size has over that length. ffprobe
/// counts the frames in steps of the header's rate, which need not be the
/// frames' own: ffmpeg's IVF of a Matroska track has a header of 1000/1
/// (`av1::frame_rate_and_length`). A file of VP8 whose frames' times give
/// no frame rate gets the one of its frames that show a picture
/// (`av1::vp8_frame_rate_and_length`). A file whose frames' times do not
/// read keeps ffprobe's values. `ContainerInfo::ivf_frames_untimed` says
/// why they do not read.
///
/// The read of the frames tells on which frame remuxkit's IVF reader fails
/// for its time, at the frame rate given here
/// (`ContainerInfo::ivf_frame_out_of_order`,
/// `ContainerInfo::ivf_frame_time_too_large`). It tells too whether a file
/// of VP8 or VP9 states no picture size that the reader takes for certain
/// (`ContainerInfo::ivf_size_unstated`)
async fn set_ivf_facts_from_its_frames(input: &Path, info: &mut MediaInfo) {
    let video = info.tracks.iter().find_map(|track| match track {
        Track::Video(video) => Some(video),
        _ => None,
    });
    let probed = video.and_then(|video| video.frame_rate);
    let vpx = video.and_then(|video| VpxCodec::of(&video.common.codec));
    let path = input.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let (header, frames) =
            whole_ivf_frames(&path).map_err(|_| IvfFramesUntimed::NoWholeFrame)?;
        if frames.is_empty() {
            return Err(IvfFramesUntimed::NoWholeFrame);
        }
        let steps: Vec<u64> = frames.iter().map(|frame| frame.time).collect();
        // with a frame to time, the read fails where the header states a
        // rate of 0
        let read = av1::frame_rate_and_length(header, &steps, probed)
            .ok_or(IvfFramesUntimed::NoFrameRate)?;
        let shown = (vpx == Some(VpxCodec::Vp8) && read.0.is_none())
            .then(|| av1::vp8_frame_rate_and_length(&path, header, &frames, probed))
            .flatten()
            .filter(|(frame_rate, _)| frame_rate.is_some());

        Ok((header, frames, shown.unwrap_or(read)))
    });
    let (header, frames, (frame_rate, secs)) = match read.await {
        Ok(Ok(read)) => read,
        Ok(Err(untimed)) => {
            info.container.ivf_frames_untimed = Some(untimed);
            return;
        }
        Err(_) => {
            info.container.ivf_frames_untimed = Some(IvfFramesUntimed::NoWholeFrame);
            return;
        }
    };

    let bit_rate =
        (info.container.size_bytes).map(|size| (size as f64 * 8.0 / secs).round() as u64);
    info.container.duration_secs = Some(secs);
    info.container.bit_rate = bit_rate.or(info.container.bit_rate);
    for track in &mut info.tracks {
        if let Track::Video(video) = track {
            video.frame_rate = frame_rate;
            video.common.duration_secs = Some(secs);
        }
    }

    // the plan gives the reader the track's frame rate as this fraction
    let video = info.tracks.iter().find_map(|track| match track {
        Track::Video(video) => Some(video),
        _ => None,
    });
    let frame_rate = video.and_then(|video| frame_rate_fraction(video));
    let path = input.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let out_of_order = av1::ivf_frame_out_of_order(&path, vpx, header, &frames, frame_rate);
        let too_large = av1::ivf_frame_time_too_large(header, &frames, frame_rate);
        let unstated = vpx
            .is_some_and(|codec| av1::vpx_ivf_size_unstated(&path, codec, header, frames.first()));

        (out_of_order, too_large, unstated)
    });
    if let Ok((out_of_order, too_large, unstated)) = read.await {
        info.container.ivf_frame_out_of_order = out_of_order;
        info.container.ivf_frame_time_too_large = too_large;
        info.container.ivf_size_unstated = unstated;
    }
}

/// What the first SPS of `input`, a bare H.264 stream, says of its
/// pictures, read on the blocking pool. `None` for a file of another kind,
/// and for a stream whose head holds no SPS that reads
async fn read_h264_first_sps(input: &Path, container: &ContainerInfo) -> Option<H264FirstSps> {
    if !container.is_h264_stream() {
        return None;
    }

    let input = input.to_owned();
    let read = tokio::task::spawn_blocking(move || crate::mux::read_first_sps(&input));

    read.await.ok().flatten()
}

/// The crop that cuts the black bars off `video`, a track of `input`.
/// `None` when its picture has no bars. `duration_secs` is how long the
/// track runs. ffmpeg reads frames at 12 places of the track, several at
/// once. That takes about five seconds on a film. Without `duration_secs`,
/// ffmpeg reads the start of the track alone.
///
/// The crop leaves the area that holds every picture found. A film with
/// scenes of a taller picture keeps them whole.
///
/// Must be called from within a tokio runtime.
pub async fn detect_crop(
    tools: &Tools,
    input: &Path,
    video: &VideoTrack,
    duration_secs: Option<f64>,
) -> Result<Option<PictureCrop>, Error> {
    // ffmpeg would turn the picture it measures, and the crop counts the
    // picture as it is stored
    if video.turned_by_container {
        return Err(Error::CropDetection {
            path: input.to_owned(),
            reason: "the container rotates or flips the picture".to_owned(),
        });
    }
    let (stream, shown_size) = (video.common.index, video.shown_size());

    ffmpeg::detect_crop(tools, input, stream, shown_size, duration_secs).await
}

/// What the start of each video track's stream says, by the track's place
/// among the video tracks. The tracks are read in parallel on the blocking
/// pool.
///
/// - Every HEVC and AV1 track gets its first RPU.
/// - An AV1 track gets what it carries in its own stream, and whether it
///   is scalable. One read of its first unit gives all three. In a
///   Matroska file, the read needs the track's number from its entry.
/// - An HEVC track gets the level, the tier and the colour of its first SPS,
///   and the static values of its first access unit's SEI. An AV1 track
///   gets those of its sequence header and of its first unit's metadata
///   OBUs.
/// - A bare HEVC stream gets its frame duration from its first SPS.
///
/// An MP4 file's tracks get none here. The probe reads their starts with
/// the file's movie, in the container read
async fn read_track_starts(input: &Path, info: &MediaInfo) -> Vec<(usize, TrackStart)> {
    let format = match StreamFormat::of(&info.container) {
        Some(StreamFormat::Mp4) | None => return Vec::new(),
        Some(format) => format,
    };
    let videos = info.tracks.iter().filter_map(|t| match t {
        Track::Video(v) => Some(v),
        _ => None,
    });

    let mut probes = tokio::task::JoinSet::new();
    for (nth, v) in videos.enumerate() {
        let Some(codec) = VideoCodec::of(v) else {
            continue;
        };
        let (input, number) = (input.to_owned(), v.common.number);
        probes.spawn_blocking(move || {
            let read = match (codec, format, number) {
                (VideoCodec::Av1, StreamFormat::Matroska, Some(number)) => {
                    av1::read_matroska_track_start(&input, number)
                }
                (VideoCodec::Av1, StreamFormat::Matroska, None) => TrackStart::default(),
                (VideoCodec::Av1, StreamFormat::Ivf, _) => av1::read_ivf_track_start(&input),
                // a bare stream of this format is HEVC. An MP4 file is read
                // with its movie
                (VideoCodec::Av1, StreamFormat::Raw | StreamFormat::Mp4, _) => {
                    TrackStart::default()
                }
                (VideoCodec::Hevc, format, number) => {
                    let start = TrackStart::from(dovi::hevc_track_start(&input, format, number));
                    // without its number, a Matroska track's read is of the
                    // file's first HEVC track, which need not be this one.
                    // Its RPU says what it always said: a file of one HEVC
                    // track is the usual case
                    let own = format != StreamFormat::Matroska || number.is_some();
                    TrackStart {
                        level: start.level.filter(|_| own),
                        coded: start.coded.filter(|_| own),
                        ..start
                    }
                }
            };
            (nth, read)
        });
    }

    let mut starts = Vec::new();
    while let Some(joined) = probes.join_next().await {
        starts.extend(joined.ok());
    }

    starts
}

/// `starts` holds what `read_track_starts` read
fn attach_track_starts(tracks: &mut [Track], starts: Vec<(usize, TrackStart)>) {
    for (nth, start) in starts {
        if let Some(rpu) = start.rpu {
            convert::attach_rpu(tracks, nth, rpu);
        }
        if let Some(in_band) = start.in_band {
            convert::attach_av1_in_band(tracks, nth, in_band);
        }
        if start.scalable {
            convert::mark_av1_scalable(tracks, nth);
        }
        if let Some(nanoseconds) = start.frame_duration {
            convert::attach_frame_duration(tracks, nth, nanoseconds);
        }
        if let Some(level) = start.level {
            convert::attach_coded_level(tracks, nth, level);
        }
        if let Some(coded) = start.coded {
            convert::attach_coded_headers(tracks, nth, coded);
        }
    }
}

/// What the probe reads of the start of a video track: where an MP4
/// track's first kept block lies, its first RPU, its level, and what an AV1
/// track's first unit and av1C say
#[derive(Debug, Default, PartialEq)]
struct TrackStart {
    /// Where the first block an MP4 track's edit keeps lies. `None` for a
    /// track of another container, and for one without an edit list
    first_block: Option<FirstKeptBlock>,
    rpu: Option<RpuInfo>,
    /// What an AV1 track of a Matroska or an MP4 file carries in its own
    /// stream
    in_band: Option<Av1InBand>,
    /// Whether an AV1 track's first unit belongs to a scalable stream
    scalable: bool,
    /// Nanoseconds a frame of a bare HEVC stream lasts, by its first SPS
    frame_duration: Option<u64>,
    /// The level and the tier that the stream's own headers code
    level: Option<CodedLevel>,
    /// What the stream's own headers code of its colour and its static
    /// HDR10 values
    coded: Option<CodedHeaders>,
}

impl From<HevcStart> for TrackStart {
    fn from(start: HevcStart) -> TrackStart {
        let HevcStart {
            rpu,
            frame_duration,
            level,
            coded,
        } = start;

        TrackStart {
            rpu,
            frame_duration,
            level,
            coded,
            ..TrackStart::default()
        }
    }
}

/// What the probe reads of a container itself, beside ffprobe
#[derive(Debug)]
enum ContainerRead {
    /// A Matroska file's entries and attachments
    Matroska(Identity),
    /// An MP4 file's covers, as attachments, and its tracks and chapters as
    /// remuxkit's reader reads them. `covers` is `None` when they cannot be
    /// read. `tracks` fails with the reader's reason, and `chapters` is
    /// then empty
    Mp4 {
        covers: Option<Vec<Attachment>>,
        tracks: Result<Vec<Mp4TrackRead>, String>,
        chapters: Vec<mp4::Chapter>,
    },
}

/// The Matroska entries, attachments and chapters of `input`, else its MP4
/// covers, tracks and chapters, read on the blocking pool. A file that is
/// neither gives an `Mp4` read whose tracks fail. `None` when the read
/// stops short
async fn read_entries_or_mp4(input: PathBuf) -> Option<ContainerRead> {
    let read = tokio::task::spawn_blocking(move || match muxkit::identify(&input) {
        Ok(identity) => ContainerRead::Matroska(identity),
        Err(_) => {
            let covers = mp4_covers::covers(&input);
            let (tracks, chapters) = match read_mp4(&input) {
                Ok(read) => (Ok(read.tracks), read.chapters),
                Err(error) => (Err(error.to_string()), Vec::new()),
            };
            ContainerRead::Mp4 {
                covers,
                tracks,
                chapters,
            }
        }
    });

    read.await.ok()
}

/// Each audio track's index and codec name, by its place among the audio
/// tracks. A track is `None` when its codec has no facts to read. It is
/// `None` too when ffprobe gives it no sample rate or no channels. ffmpeg's
/// raw muxer refuses such a track before any packet, and the whole run
/// fails with it.
///
/// The start of AAC is read in a transport stream alone. There ffmpeg's
/// stream of AAC that starts inside a frame has a part of a frame first
fn audio_fact_tracks(info: &MediaInfo) -> Vec<Option<(u32, &'static str)>> {
    let audios = info.tracks.iter().filter_map(|t| match t {
        Track::Audio(a) => Some(a),
        _ => None,
    });
    let transport_stream = info.container.format.as_deref() == Some("mpegts");

    (audios.map(|audio| {
        let codec = audio_facts::AudioFactsCodec::from_codec_name(&audio.common.codec)?;
        let known = |value: Option<u32>| value.is_some_and(|value| value > 0);
        let parameters = known(audio.sample_rate) && known(audio.channels);
        let read = codec != audio_facts::AudioFactsCodec::Aac || transport_stream;
        (parameters && read).then_some((audio.common.index, codec.codec_name()))
    }))
    .collect()
}

/// The ffprobe options that read every sample of an MP4 track. ffmpeg
/// otherwise reads a track by its edit list
const MP4_EDIT_LISTS_IGNORED: &[&str] = &["-ignore_editlist", "1"];

/// The first frame of the `nth` video track, for bitstream analysis.
/// `unedited` is a block of an MP4 track. With it, ffprobe reads the track
/// without its edit list. The read starts at the key sample at or before
/// the block
async fn frame_probe(
    tools: &Tools,
    input: &Path,
    nth: usize,
    unedited: Option<FirstKeptBlock>,
) -> Option<Vec<u8>> {
    // uppercase: first video stream that is not an attached picture
    let selector = format!("V:{nth}");
    let interval = match unedited.and_then(|block| block.middle_in_media_nanos) {
        Some(nanos) => format!("{}%+#1", ffmpeg::seconds_text(nanos / 1000)),
        None => "%+#1".to_owned(),
    };
    let edit_lists = if unedited.is_some() {
        MP4_EDIT_LISTS_IGNORED
    } else {
        &[]
    };
    let args = [
        "-v",
        "error",
        "-print_format",
        "json",
        "-select_streams",
        &selector,
        "-read_intervals",
        &interval,
        "-show_frames",
        "-show_error",
    ];
    let args = [edit_lists, &args].concat();

    tokio::time::timeout(SOFT_TIMEOUT, ffprobe::run(tools, &args, input))
        .await
        .ok()?
        .ok()
}

/// The frame of the first block remuxkit's MP4 reader keeps of the `nth`
/// video track. `first_read` is the first frame `frame_probe` read of the
/// track. `first_block` is where the reader's first block lies.
///
/// ffmpeg can start an MP4 track at another sample than the reader does.
/// ffmpeg starts an edit at the key sample at or before its media time.
/// ffmpeg drops the frames the edit leaves out. A cut then gives no frame.
/// A media edit at a later key sample gives that key sample's frame. The
/// reader keeps the track's first sample in both.
///
/// A second read without the edit list reads the block itself. Its frame
/// is kept when its packet is the block. `first_read` stays when its own
/// packet is the block, when the second read gives another frame, and
/// without `first_block`
async fn first_kept_frame(
    tools: &Tools,
    input: &Path,
    nth: usize,
    first_read: Option<Vec<u8>>,
    first_block: Option<FirstKeptBlock>,
) -> Option<Vec<u8>> {
    // a read that failed would fail again
    let (Some(document), Some(block)) = (first_read.as_deref(), first_block) else {
        return first_read;
    };
    if packet_offset(document) == Some(block.offset) {
        return first_read;
    }

    let unedited = frame_probe(tools, input, nth, Some(block)).await;
    if unedited.as_deref().and_then(packet_offset) == Some(block.offset) {
        return unedited;
    }

    first_read
}

/// Where the packet of the first frame of ffprobe's `json` starts in the
/// file. `None` without a frame
fn packet_offset(json: &[u8]) -> Option<u64> {
    parse_first_frame(json)?.pkt_pos
}

/// How many video tracks the frame probes address
fn video_tracks(tracks: &[Track]) -> usize {
    tracks
        .iter()
        .filter(|t| matches!(t, Track::Video(_)))
        .count()
}

/// Builds a [`MediaInfo`] from raw tool outputs. `frames[n]` is the
/// first-frame document of the `n`th video track, `rpus[n]` its first
/// RPU NAL. `identity` is what a Matroska file says of itself, as JSON.
/// `audio_frames[n]` holds the first frames of the `n`th audio track
pub fn assemble(
    metadata: &[u8],
    frames: &[Option<&[u8]>],
    identity: Option<&[u8]>,
    audio_frames: &[Option<Vec<u8>>],
    rpus: &[Option<&[u8]>],
) -> Result<MediaInfo, ProbeError> {
    let container_read = identity
        .and_then(|json| serde_json::from_slice(json).ok())
        .map(ContainerRead::Matroska);
    let mut info = parse(metadata, writing_app(container_read.as_ref()))?;
    attach_container_read(&mut info, container_read);
    enrich(&mut info, frames, audio_frames, rpus);
    Ok(info)
}

/// A Matroska file's entries, attachments and chapters, or an MP4 file's
/// covers, tracks and chapters. `None` is a read that stopped short. A Matroska file without its
/// entries is marked so (`ContainerInfo::matroska_entries_unread`). Returns
/// what the reader read of the start of each video track of an MP4 file, by
/// the track's place among the video tracks
fn attach_container_read(
    info: &mut MediaInfo,
    container_read: Option<ContainerRead>,
) -> Vec<(usize, TrackStart)> {
    match container_read {
        Some(ContainerRead::Matroska(identity)) if info.container.is_matroska() => {
            matroska_identity::attach_matroska_identity(info, &identity);
            Vec::new()
        }
        Some(ContainerRead::Mp4 {
            covers,
            tracks,
            chapters,
        }) if info.container.is_mp4() => {
            if let Some(covers) = covers {
                info.attachments = covers;
            }
            info.chapters = SourceChapters::of_mp4(&chapters);

            attach_mp4_tracks(info, tracks)
        }
        None if info.container.is_mp4() => attach_mp4_tracks(info, Err(UNFINISHED_READ.to_owned())),
        _ if info.container.is_matroska() => {
            info.container.matroska_entries_unread = true;
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn enrich(
    info: &mut MediaInfo,
    frames: &[Option<&[u8]>],
    audio_frames: &[Option<Vec<u8>>],
    rpus: &[Option<&[u8]>],
) {
    for (nth, doc) in frames.iter().enumerate() {
        if let Some(frame) = doc.and_then(parse_first_frame) {
            convert::attach_bitstream(&mut info.tracks, nth, frame);
        }
    }
    for (nth, frames) in audio_frames.iter().enumerate() {
        if let Some(frames) = frames {
            convert::attach_audio_facts(&mut info.tracks, nth, frames);
        }
    }
    for (nth, nal) in rpus.iter().enumerate() {
        if let Some(rpu) = nal.and_then(dovi::rpu_info) {
            convert::attach_rpu(&mut info.tracks, nth, rpu);
        }
    }
}

/// The Matroska file's writing application
fn writing_app(container_read: Option<&ContainerRead>) -> Option<&str> {
    match container_read? {
        ContainerRead::Matroska(identity) => identity.writing_app.as_deref(),
        ContainerRead::Mp4 { .. } => None,
    }
}

/// The first frame of ffprobe's `json`. Its `object` is the frame as
/// ffprobe printed it
fn parse_first_frame(json: &[u8]) -> Option<RawFrame> {
    #[derive(serde::Deserialize)]
    struct Doc {
        #[serde(default)]
        frames: Vec<FfprobeValue>,
    }

    let first = serde_json::from_slice::<Doc>(json)
        .ok()?
        .frames
        .into_iter()
        .next()?;
    let frame = RawFrame::deserialize(&first.to_json()).ok()?;

    Some(RawFrame {
        object: object_of(first),
        ..frame
    })
}

/// Each stream of ffprobe's `json` as ffprobe printed it, in the order of
/// the streams. Empty for a document that cannot be read
fn stream_objects(json: &[u8]) -> Vec<Option<FfprobeObject>> {
    #[derive(serde::Deserialize)]
    struct Doc {
        #[serde(default)]
        streams: Vec<FfprobeValue>,
    }

    match serde_json::from_slice::<Doc>(json) {
        Ok(doc) => doc.streams.into_iter().map(object_of).collect(),
        Err(_) => Vec::new(),
    }
}

/// `value` when it is an object
fn object_of(value: FfprobeValue) -> Option<FfprobeObject> {
    match value {
        FfprobeValue::Object(members) => Some(std::sync::Arc::new(members)),
        FfprobeValue::Scalar(_) | FfprobeValue::Array(_) => None,
    }
}

/// The streams and the format of ffprobe's `json`. `writing_app` is the
/// file's writing application, which the statistics tags are checked
/// against
fn parse(json: &[u8], writing_app: Option<&str>) -> Result<MediaInfo, ProbeError> {
    let mut de = serde_json::Deserializer::from_slice(json);
    let mut raw: RawProbeOutput =
        serde_path_to_error::deserialize(&mut de).map_err(ProbeError::Parse)?;
    let duration = raw.format.duration;
    raw.streams
        .iter_mut()
        .filter(|s| convert::statistics_stale(s, duration, writing_app))
        .for_each(convert::drop_statistics);
    let attached_pictures = raw.streams.iter().any(|s| s.disposition.attached_pic != 0);
    let mut objects = stream_objects(json).into_iter();
    let streams = raw
        .streams
        .into_iter()
        .map(|s| (s, objects.next().flatten()));

    let container = ContainerInfo {
        attached_pictures,
        ..raw.format.into()
    };
    let chapters = match crate::ops::takes_its_chapters_of_ffmpeg(&container) {
        true => SourceChapters::of_ffprobe(&raw.chapters),
        false => SourceChapters::None,
    };

    Ok(MediaInfo {
        container,
        chapters,
        // ffprobe presents attachments as streams, so we throw those away.
        // The container's own read picks attachments up later.
        tracks: streams
            .filter(|(s, _)| s.codec_type != "attachment" && s.disposition.attached_pic == 0)
            .map(|(s, object)| {
                let mut track = Track::from(s);
                if let Some(common) = track.common_mut() {
                    common.ffprobe = object;
                }
                track
            })
            .collect(),
        attachments: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_document() {
        let json = r#"{
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
                 "chroma_location": "topleft",
                 "side_data_list": [
                    {"side_data_type": "Content light level metadata", "max_content": 1114, "max_average": 109},
                    {"side_data_type": "Mastering display metadata", "red_x": "11408507/16777216", "min_luminance": "50/10000", "max_luminance": "4000/1"},
                    {"side_data_type": "DOVI configuration record", "dv_profile": 8, "dv_level": 10, "rpu_present_flag": 1, "el_present_flag": 0, "bl_present_flag": 1, "dv_bl_signal_compatibility_id": 1},
                    {"side_data_type": "Frame Cropping", "crop_top": 280, "crop_bottom": 280, "crop_left": 0, "crop_right": 0}
                 ]},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6}
            ],
            "format": {
                "filename": "x.mkv",
                "format_name": "matroska,webm",
                "duration": "8971.463000",
                "size": "34215479539",
                "bit_rate": "24189987",
                "tags": {"title": "Some Movie"}
            }
        }"#;

        let info = parse(json.as_bytes(), None).unwrap();
        assert_eq!(info.tracks.len(), 2);
        assert!(matches!(&info.tracks[1], Track::Audio(a) if a.channels == Some(6)));

        let Track::Video(v) = &info.tracks[0] else {
            panic!("expected video track")
        };
        assert_eq!(v.width, 3840);
        assert_eq!(v.shown_size(), (3840, 1600));
        assert_eq!(v.chroma_location.as_deref(), Some("topleft"));
        assert!(matches!(v.hdr, HdrFormat::DolbyVision(_)));
        let h = v.hdr10.expect("hdr10 info parsed from side data");
        assert_eq!(h.max_cll, Some(1114));
        assert_eq!(h.max_fall, Some(109));
        assert_eq!(h.max_luminance, Some(4000.0));

        let c = &info.container;
        assert_eq!(c.format.as_deref(), Some("matroska,webm"));
        assert_eq!(c.duration_secs, Some(8971.463));
        assert_eq!(c.size_bytes, Some(34_215_479_539));
        assert_eq!(c.bit_rate, Some(24_189_987));
        assert_eq!(c.title.as_deref(), Some("Some Movie"));
    }

    #[test]
    fn only_the_stale_track_loses_its_statistics() {
        let json = r#"{
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
                 "tags": {"_STATISTICS_WRITING_APP-eng": "remuxkit 0.0.0",
                          "NUMBER_OF_BYTES-eng": "25000000", "BPS-eng": "20000000"}},
                {"index": 1, "codec_type": "audio", "codec_name": "dts",
                 "tags": {"_STATISTICS_WRITING_APP-eng": "mkvmerge v101.0",
                          "NUMBER_OF_BYTES-eng": "1700000000", "BPS-eng": "2000000"}}
            ],
            "format": {"duration": "10.000000", "size": "26000000"}
        }"#;

        let info = parse(json.as_bytes(), Some("remuxkit 0.0.0")).unwrap();
        let size = |track: &Track| track.common().and_then(|c| c.size_bytes);
        assert_eq!(size(&info.tracks[0]), Some(25_000_000));
        assert_eq!(size(&info.tracks[1]), None, "counted from a 6800 s film");
    }

    #[test]
    fn parses_document_without_format() {
        let info = parse(br#"{"streams": []}"#, None).unwrap();
        assert!(info.tracks.is_empty());
        assert_eq!(info.container.format, None);
        assert_eq!(info.container.duration_secs, None);
    }

    #[test]
    fn parses_first_frame() {
        let json = r#"{
            "frames": [
                {"pict_type": "I", "interlaced_frame": 0,
                 "color_primaries": "bt2020", "color_transfer": "smpte2084",
                 "side_data_list": [
                    {"side_data_type": "Dolby Vision RPU Data"},
                    {"side_data_type": "Mastering display metadata", "max_luminance": "4000/1"}
                 ]},
                {"pict_type": "P"}
            ]
        }"#;

        let f = parse_first_frame(json.as_bytes()).expect("first frame");
        assert_eq!(f.pict_type.as_deref(), Some("I"));
        assert_eq!(f.color_transfer.as_deref(), Some("smpte2084"));
        assert_eq!(f.side_data_list.len(), 2);

        assert!(parse_first_frame(br#"{"frames": []}"#).is_none());
        assert!(parse_first_frame(b"garbage").is_none());
    }

    #[test]
    fn each_video_track_gets_its_own_frame() {
        // the cover at stream 0 is not a track; `V:` and the vec agree on
        // which video is the nth
        let metadata = br#"{"streams": [
            {"index": 0, "codec_type": "video", "codec_name": "mjpeg", "width": 600, "height": 900,
             "disposition": {"attached_pic": 1}},
            {"index": 1, "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080},
            {"index": 2, "codec_type": "audio", "codec_name": "ac3"},
            {"index": 3, "codec_type": "video", "codec_name": "h264", "width": 1280, "height": 720}
        ]}"#;
        let rpu =
            br#"{"frames": [{"side_data_list": [{"side_data_type": "Dolby Vision RPU Data"}]}]}"#;
        let plain = br#"{"frames": [{"interlaced_frame": 1}]}"#;

        let info = assemble(metadata, &[Some(rpu), Some(plain)], None, &[], &[]).unwrap();
        assert_eq!(info.tracks.len(), 3, "the cover is not a track");
        assert_eq!(video_tracks(&info.tracks), 2);

        let bitstream = |i: usize| match &info.tracks[i] {
            Track::Video(v) => v.bitstream.as_ref(),
            _ => panic!("expected video track"),
        };
        assert!(bitstream(0).is_some_and(|b| b.dv_rpu));
        assert!(bitstream(2).is_some_and(|b| b.interlaced && !b.dv_rpu));

        // a failed first probe does not shift the second
        let info = assemble(metadata, &[None, Some(plain)], None, &[], &[]).unwrap();
        let Track::Video(v) = &info.tracks[2] else {
            panic!("expected video track")
        };
        assert!(v.bitstream.as_ref().is_some_and(|b| b.interlaced));
    }

    #[test]
    fn the_rpu_follows_its_video_track_and_names_a_profile_no_record_does() {
        let metadata = br#"{"streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1280, "height": 720},
            {"index": 1, "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080}
        ]}"#;
        let rpu = crate::testing::rpu_nal("transformers");

        let info = assemble(metadata, &[], None, &[], &[None, Some(&rpu)]).unwrap();
        let video = |i: usize| match &info.tracks[i] {
            Track::Video(v) => (v.rpu, v.hdr),
            _ => panic!("expected video track"),
        };
        assert_eq!(video(0), (None, HdrFormat::Sdr));
        assert_eq!(
            video(1),
            (
                Some(RpuInfo {
                    profile: 7,
                    enhancement: Some(Enhancement::Fel),
                    dm_version: 1,
                    active_area: Some([0, 0, 280, 280]),
                    level6: Some(Level6 {
                        max_display_mastering_luminance: 4000,
                        min_display_mastering_luminance: 50,
                        max_content_light_level: 5183,
                        max_frame_average_light_level: 1180,
                    }),
                    mapped: true,
                    el_units: false,
                    rpus_in_access_unit: 1,
                }),
                HdrFormat::DolbyVision(DvProfile::P7)
            )
        );
    }

    #[test]
    fn an_av1_track_without_a_record_is_profile_10_whatever_its_rpus_say() {
        let metadata = br#"{"streams": [
            {"index": 0, "codec_type": "video", "codec_name": "av1", "width": 3840, "height": 2160,
             "color_primaries": "bt2020", "color_space": "bt2020nc", "color_transfer": "smpte2084"},
            {"index": 1, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
             "color_primaries": "bt2020", "color_space": "bt2020nc", "color_transfer": "smpte2084"}
        ]}"#;
        // a profile 8 RPU
        let rpu = crate::testing::rpu_nal("pianist");

        let rpus = [Some(&rpu[..]); 2];
        let info = assemble(metadata, &[], None, &[], &rpus).unwrap();
        let video = |i: usize| match &info.tracks[i] {
            Track::Video(v) => (v.rpu.map(|rpu| rpu.profile), v.hdr),
            _ => panic!("expected video track"),
        };
        // without a record, neither names a compatibility id
        let unrecorded = |number| HdrFormat::DolbyVision(DvProfile::Other(number));
        assert_eq!(video(0), (Some(8), unrecorded(10)));
        assert_eq!(video(1), (Some(8), unrecorded(8)));
    }

    #[test]
    fn attachment_shaped_streams_are_not_tracks() {
        let json = br#"{"streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080},
            {"index": 1, "codec_type": "attachment", "codec_name": "ttf"},
            {"index": 2, "codec_type": "video", "codec_name": "mjpeg", "width": 600, "height": 900,
             "disposition": {"attached_pic": 1}}
        ]}"#;

        let info = parse(json, None).unwrap();
        assert_eq!(info.tracks.len(), 1);
        assert!(matches!(&info.tracks[0], Track::Video(_)));
        assert!(
            info.attachments.is_empty(),
            "the collection comes from the container's own read, not ffprobe"
        );
    }

    /// The facts run reads an AC-3 track's dialnorm and Surround EX out of
    /// Matroska, MP4 and MPEG-TS
    #[tokio::test]
    async fn reads_the_audio_facts_in_each_container() {
        let tools = crate::testing::dev_tools();
        let dir = tempfile::tempdir().unwrap();
        let tone = "sine=frequency=440:duration=2:sample_rate=48000";
        let ac3 = ["-ch_layout", "5.1(side)", "-c:a", "ac3", "-dialnorm", "-20"];
        let surround_ex = ["-dsurex_mode", "on"];
        for name in ["tone.mkv", "tone.mp4", "tone.ts"] {
            let path = dir.path().join(name);
            let output = path.to_str().unwrap();
            let args = [
                &["-v", "error", "-f", "lavfi", "-i", tone],
                &ac3[..],
                &surround_ex,
                &[output],
            ];
            crate::testing::run_tool(&tools.ffmpeg, &args.concat());

            let info = probe_with(&tools, &path).await.unwrap();
            let Track::Audio(audio) = &info.tracks[0] else {
                panic!("{name}: expected an audio track")
            };
            let facts = (audio.dialnorm, audio.extended_surround);
            assert_eq!(
                facts,
                (Some(-20), Some(ExtendedSurround::SurroundEx)),
                "{name}"
            );
        }
    }

    /// The probe reads the first frame of a file's first video track. A file
    /// without one is probed as well, without that read
    #[tokio::test]
    async fn the_first_frame_of_a_video_track_is_read_and_a_file_without_one_needs_none() {
        let tools = crate::testing::dev_tools();
        let dir = tempfile::tempdir().unwrap();
        let picture = "testsrc2=size=64x48:rate=25:duration=1";
        let tone = "sine=frequency=440:sample_rate=48000:duration=1";
        let film = dir.path().join("film.mkv");
        let args = [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            picture,
            "-f",
            "lavfi",
            "-i",
            tone,
            "-c:v",
            "mpeg4",
            "-c:a",
            "ac3",
            film.to_str().unwrap(),
        ];
        crate::testing::run_tool(&tools.ffmpeg, &args);
        let sound = dir.path().join("sound.ac3");
        let args = [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            tone,
            "-c:a",
            "ac3",
            sound.to_str().unwrap(),
        ];
        crate::testing::run_tool(&tools.ffmpeg, &args);

        let info = probe_with(&tools, &film).await.unwrap();
        let Track::Video(video) = &info.tracks[0] else {
            panic!("expected a video track")
        };
        assert!(video.bitstream.is_some(), "the first frame is read");

        let info = probe_with(&tools, &sound).await.unwrap();
        assert_eq!(info.container.format.as_deref(), Some("ac3"));
        assert!(matches!(&info.tracks[..], [Track::Audio(_)]));
    }

    /// The probe reads the first SPS of a file that ffprobe names a bare
    /// H.264 stream, and of no other, though the file holds an SPS behind a
    /// start code
    #[tokio::test]
    async fn the_probe_reads_the_first_sps_of_a_bare_h264_stream_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.bin");
        let sps = crate::testing::H264Sps::default().nal();
        std::fs::write(&path, [&[0, 0, 0, 1][..], &sps].concat()).unwrap();
        let read = |format: &str| {
            let container = ContainerInfo {
                format: Some(format.to_owned()),
                ..ContainerInfo::default()
            };
            let path = path.clone();
            async move { read_h264_first_sps(&path, &container).await }
        };

        let facts = H264FirstSps {
            pic_order_cnt_type: 0,
            frames_alone: true,
        };
        assert_eq!(read("h264").await, Some(facts));
        assert_eq!(read("avi").await, None);
        assert_eq!(read("hevc").await, None);
    }

    /// The probe says why it could not time the frames of an IVF file: its
    /// header states a frame rate of 0, or it holds no whole frame. It says
    /// nothing of a file whose frames it times
    #[tokio::test]
    async fn the_probe_says_why_the_frames_of_an_ivf_file_have_no_times() {
        use crate::testing::{vp8_key_frame, vpx_ivf};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.ivf");
        let frames = [(0, vp8_key_frame((64, 48))), (1, vp8_key_frame((64, 48)))];
        let untimed = |file: Vec<u8>| {
            std::fs::write(&path, file).unwrap();
            let path = path.clone();
            async move {
                let mut info = crate::testing::info(vec![crate::testing::video(0)]);
                info.tracks[0].common_mut().unwrap().codec = "vp8".to_owned();
                set_ivf_facts_from_its_frames(&path, &mut info).await;

                info.container.ivf_frames_untimed
            }
        };

        let timed = vpx_ivf(b"VP80", (64, 48), (25, 1), &frames);
        assert_eq!(untimed(timed).await, None);
        let no_rate = vpx_ivf(b"VP80", (64, 48), (0, 1), &frames);
        assert_eq!(untimed(no_rate).await, Some(IvfFramesUntimed::NoFrameRate));
        let no_frame = vpx_ivf(b"VP80", (64, 48), (25, 1), &[]);
        assert_eq!(
            untimed(no_frame).await,
            Some(IvfFramesUntimed::NoWholeFrame)
        );
    }

    #[test]
    fn parse_error_reports_json_path() {
        let json = r#"{"streams": [{"index": 0, "codec_type": "video", "width": "huge"}]}"#;

        match parse(json.as_bytes(), None) {
            Err(ProbeError::Parse(e)) => {
                assert_eq!(e.path().to_string(), "streams[0].width")
            }
            other => panic!("expected a parse error, got: {other:?}"),
        }
    }
}
