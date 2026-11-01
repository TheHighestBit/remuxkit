mod audio_facts;
mod av1;
mod convert;
pub mod display;
mod matroska_identity;
mod mp4_covers;
mod types;

pub use types::*;

pub use crate::dovi::{hdr10plus_file, rpu_file};
pub(crate) use convert::pix_fmt_bit_depth;

use std::path::{Path, PathBuf};

use crate::backends::{ffmpeg, ffprobe, mediainfo, mkvmerge};
use crate::dovi::{self, StreamFormat};
use crate::error::{Error, ProbeError};
use crate::matroska::{self, Identity};
use crate::spec::{PictureCrop, VideoCodec};
use crate::tools::Tools;

/// Top-level document shape of `ffprobe -print_format json` output
#[derive(Debug, serde::Deserialize)]
struct RawProbeOutput {
    #[serde(default)]
    streams: Vec<RawStream>,
    #[serde(default)]
    format: RawFormat,
}

/// Ceiling for the best-effort enrichment probes
const SOFT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Probe `input` with specific tool executables.
///
/// ffprobe reads the streams and the format, and the probe fails without
/// it. The reads below are best-effort.
///
/// - Beside ffprobe: the first frame of the first video track, a Matroska
///   file's entries and attachments, and an MP4 file's covers.
/// - Then: the first frame of each further video track, and the start of
///   each video track (`attach_track_starts`).
/// - An IVF file's frame times give its length and its bit rate.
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
        "-show_error",
    ];

    // ffprobe's own words for these are "Permission denied" and a
    // damaged file
    match tokio::fs::metadata(input).await {
        Ok(m) if m.is_dir() => return Err(ProbeError::Folder.at(input)),
        Ok(m) if m.len() == 0 => return Err(ProbeError::Empty.at(input)),
        _ => {}
    }

    let (metadata, frame, container_read, mi) = tokio::join!(
        ffprobe::run(tools, METADATA_ARGS, input),
        frame_probe(tools, input, 0),
        tokio::time::timeout(SOFT_TIMEOUT, read_entries_or_covers(input.to_owned())),
        tokio::time::timeout(SOFT_TIMEOUT, mediainfo::json(tools, input)),
    );

    let metadata = metadata.map_err(|e| e.at(input))?;
    let container_read = container_read.ok().flatten();
    let writing_app = writing_app(container_read.as_ref());
    let mut info = parse(&metadata, writing_app).map_err(|e| e.at(input))?;
    let mut frames = vec![frame];
    for nth in 1..video_tracks(&info.tracks) {
        frames.push(frame_probe(tools, input, nth).await);
    }
    let frames: Vec<Option<&[u8]>> = frames.iter().map(Option::as_deref).collect();

    let mediainfo = mi.ok().flatten();
    let mediainfo = mediainfo.as_deref();
    enrich(&mut info, &frames, container_read, mediainfo, &[]);
    attach_track_starts(input, &mut info).await;
    if info.container.is_ivf() {
        set_ivf_length_from_frame_times(input, &mut info).await;
    }

    Ok(info)
}

/// Gives the IVF file `input` the length its frames' times give, and the bit
/// rate its size has over that length. ffprobe counts the frames in steps of
/// the header's rate, which need not be the frames' own: ffmpeg's IVF of a
/// Matroska track has a header of 1000/1. A file that cannot be read keeps
/// ffprobe's values
async fn set_ivf_length_from_frame_times(input: &Path, info: &mut MediaInfo) {
    let frame_rate = (info.tracks.iter())
        .find_map(|track| match track {
            Track::Video(video) => Some(video.frame_rate),
            _ => None,
        })
        .flatten();
    let input = input.to_owned();
    let read = tokio::task::spawn_blocking(move || av1::ivf_duration_secs(&input, frame_rate));
    let Ok(Some(secs)) = read.await else {
        return;
    };

    let bit_rate =
        (info.container.size_bytes).map(|size| (size as f64 * 8.0 / secs).round() as u64);
    info.container.duration_secs = Some(secs);
    info.container.bit_rate = bit_rate.or(info.container.bit_rate);
    for track in &mut info.tracks {
        if let Track::Video(video) = track {
            video.common.duration_secs = Some(secs);
        }
    }
}

/// The crop that cuts the black bars off `video`, a track of `input`.
/// `None` when its picture has no bars. `duration_secs` is how long the
/// track runs. ffmpeg reads frames at 12 places of the track. That takes
/// about ten seconds on a film. Without `duration_secs`, ffmpeg reads the
/// start of the track alone.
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

/// Gives each video track what the start of its stream says. The tracks
/// are read in parallel on the blocking pool.
///
/// - Every HEVC and AV1 track gets its first RPU.
/// - An AV1 track gets what it carries in its own stream, and whether it
///   is scalable. One read of its first unit gives all three. In a
///   Matroska file, the read needs the track's number from its entry.
/// - A bare HEVC stream gets its frame duration from its first SPS.
async fn attach_track_starts(input: &Path, info: &mut MediaInfo) {
    let Some(format) = StreamFormat::of(&info.container) else {
        return;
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
                (VideoCodec::Hevc, StreamFormat::Raw, _) => {
                    let start = dovi::bare_hevc_start(&input);
                    TrackStart {
                        rpu: start.rpu,
                        frame_duration: start.frame_duration,
                        ..TrackStart::default()
                    }
                }
                _ => TrackStart {
                    rpu: dovi::first_rpu(&input, format, codec, number),
                    ..TrackStart::default()
                },
            };
            (nth, read)
        });
    }

    while let Some(joined) = probes.join_next().await {
        let Ok((nth, start)) = joined else {
            continue;
        };
        if let Some(rpu) = start.rpu {
            convert::attach_rpu(&mut info.tracks, nth, rpu);
        }
        if let Some(in_band) = start.in_band {
            convert::attach_av1_in_band(&mut info.tracks, nth, in_band);
        }
        if start.scalable {
            convert::mark_av1_scalable(&mut info.tracks, nth);
        }
        if let Some(nanoseconds) = start.frame_duration {
            convert::attach_frame_duration(&mut info.tracks, nth, nanoseconds);
        }
    }
}

/// What the probe reads of the start of a video track: its first RPU, and
/// what an AV1 track's first unit and av1C say
#[derive(Debug, Default, PartialEq)]
struct TrackStart {
    rpu: Option<RpuInfo>,
    /// What an AV1 track of a Matroska file carries in its own stream
    in_band: Option<Av1InBand>,
    /// Whether an AV1 track's first unit belongs to a scalable stream
    scalable: bool,
    /// Nanoseconds a frame of a bare HEVC stream lasts, by its first SPS
    frame_duration: Option<u64>,
}

/// What the probe reads of a container itself, beside ffprobe
#[derive(Debug)]
enum ContainerRead {
    /// A Matroska file's entries and attachments
    Matroska(Identity),
    /// An MP4 file's covers, as attachments
    Mp4Covers(Vec<Attachment>),
}

/// The Matroska entries and attachments of `input`, or its MP4 covers,
/// read on the blocking pool. `None` for a file that is neither Matroska
/// nor MP4, and for one that cannot be read
async fn read_entries_or_covers(input: PathBuf) -> Option<ContainerRead> {
    let read = tokio::task::spawn_blocking(move || match matroska::identify(&input) {
        Ok(identity) => Some(ContainerRead::Matroska(identity)),
        Err(_) => mp4_covers::covers(&input).map(ContainerRead::Mp4Covers),
    });

    read.await.ok().flatten()
}

/// The first frame of the `nth` video track, for bitstream analysis
async fn frame_probe(tools: &Tools, input: &Path, nth: usize) -> Option<Vec<u8>> {
    // uppercase: first video stream that is not an attached picture
    let selector = format!("V:{nth}");
    let args = [
        "-v",
        "error",
        "-print_format",
        "json",
        "-select_streams",
        &selector,
        "-read_intervals",
        "%+#1",
        "-show_frames",
        "-show_error",
    ];

    tokio::time::timeout(SOFT_TIMEOUT, ffprobe::run(tools, &args, input))
        .await
        .ok()?
        .ok()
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
/// RPU NAL. `identity` is what a Matroska file says of itself, as JSON
pub fn assemble(
    metadata: &[u8],
    frames: &[Option<&[u8]>],
    identity: Option<&[u8]>,
    mediainfo: Option<&[u8]>,
    rpus: &[Option<&[u8]>],
) -> Result<MediaInfo, ProbeError> {
    let container_read = identity
        .and_then(|json| serde_json::from_slice(json).ok())
        .map(ContainerRead::Matroska);
    let mut info = parse(metadata, writing_app(container_read.as_ref()))?;
    enrich(&mut info, frames, container_read, mediainfo, rpus);
    Ok(info)
}

fn enrich(
    info: &mut MediaInfo,
    frames: &[Option<&[u8]>],
    container_read: Option<ContainerRead>,
    mediainfo: Option<&[u8]>,
    rpus: &[Option<&[u8]>],
) {
    for (nth, doc) in frames.iter().enumerate() {
        if let Some(frame) = doc.and_then(parse_first_frame) {
            convert::attach_bitstream(&mut info.tracks, nth, frame);
        }
    }
    match container_read {
        Some(ContainerRead::Matroska(identity)) if info.container.is_matroska() => {
            matroska_identity::attach_matroska_identity(info, &identity);
        }
        Some(ContainerRead::Mp4Covers(covers)) if info.container.is_mp4() => {
            info.attachments = covers;
        }
        _ => {}
    }
    if let Some(raw) = mediainfo.and_then(parse_mediainfo) {
        convert::attach_mediainfo(&mut info.tracks, raw);
    }
    for (nth, nal) in rpus.iter().enumerate() {
        if let Some(rpu) = nal.and_then(dovi::rpu_info) {
            convert::attach_rpu(&mut info.tracks, nth, rpu);
        }
    }
}

fn parse_mediainfo(json: &[u8]) -> Option<RawMediaInfo> {
    serde_json::from_slice(json).ok()
}

/// The Matroska file's writing application
fn writing_app(container_read: Option<&ContainerRead>) -> Option<&str> {
    match container_read? {
        ContainerRead::Matroska(identity) => identity.writing_app.as_deref(),
        ContainerRead::Mp4Covers(_) => None,
    }
}

fn parse_first_frame(json: &[u8]) -> Option<RawFrame> {
    #[derive(serde::Deserialize)]
    struct Doc {
        #[serde(default)]
        frames: Vec<RawFrame>,
    }

    serde_json::from_slice::<Doc>(json)
        .ok()?
        .frames
        .into_iter()
        .next()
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
    let mkvmerge_reads = mkvmerge::reads(raw.format.format_name.as_deref(), &raw.streams);

    Ok(MediaInfo {
        container: ContainerInfo {
            mkvmerge_reads,
            ..raw.format.into()
        },
        // ffprobe presents attachments as streams, so we throw those away.
        // The container's own read picks attachments up later.
        tracks: raw
            .streams
            .into_iter()
            .filter(|s| s.codec_type != "attachment" && s.disposition.attached_pic == 0)
            .map(Track::from)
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

        let info = assemble(metadata, &[Some(rpu), Some(plain)], None, None, &[]).unwrap();
        assert_eq!(info.tracks.len(), 3, "the cover is not a track");
        assert_eq!(video_tracks(&info.tracks), 2);

        let bitstream = |i: usize| match &info.tracks[i] {
            Track::Video(v) => v.bitstream.as_ref(),
            _ => panic!("expected video track"),
        };
        assert!(bitstream(0).is_some_and(|b| b.dv_rpu));
        assert!(bitstream(2).is_some_and(|b| b.interlaced && !b.dv_rpu));

        // a failed first probe does not shift the second
        let info = assemble(metadata, &[None, Some(plain)], None, None, &[]).unwrap();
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

        let info = assemble(metadata, &[], None, None, &[None, Some(&rpu)]).unwrap();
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
        let info = assemble(metadata, &[], None, None, &rpus).unwrap();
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

    #[test]
    fn parses_mediainfo() {
        let json = r#"{
            "creatingLibrary": {"name": "MediaInfoLib", "version": "26.05"},
            "media": {
                "@ref": "x.mkv",
                "track": [
                    {"@type": "General", "Format": "Matroska"},
                    {"@type": "Audio", "@typeorder": "1", "StreamOrder": "1",
                     "Format": "MLP FBA",
                     "Format_Commercial_IfAny": "Dolby TrueHD with Dolby Atmos",
                     "Format_AdditionalFeatures": "16-ch",
                     "extra": {"NumberOfDynamicObjects": "11", "BedChannelCount": "1",
                               "BedChannelConfiguration": "LFE"}},
                    {"@type": "Audio", "StreamOrder": "0-1",
                     "Format_Commercial_IfAny": "DTS-HD Master Audio"}
                ]
            }
        }"#;

        let mi = parse_mediainfo(json.as_bytes()).expect("parses");
        assert_eq!(mi.media.tracks.len(), 3);

        // composite TS-style StreamOrder degrades one field, not the document
        let ts = &mi.media.tracks[2];
        assert_eq!(ts.stream_order, None);
        assert_eq!(ts.format_commercial.as_deref(), Some("DTS-HD Master Audio"));

        let a = &mi.media.tracks[1];
        assert_eq!(a.track_type.as_deref(), Some("Audio"));
        assert_eq!(a.stream_order, Some(1));
        assert_eq!(
            a.format_commercial.as_deref(),
            Some("Dolby TrueHD with Dolby Atmos")
        );
        assert_eq!(a.extra.dynamic_objects, Some(11));
        assert_eq!(a.extra.bed_channels.as_deref(), Some("LFE"));

        assert!(parse_mediainfo(b"garbage").is_none());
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
