use crate::mux::AviPicture;
use crate::probe::{FfprobeValue, MediaInfo, TrackCommon, TrackKind, member};
use crate::spec::RemuxSpec;

/// ffprobe's name of an AVI file
const AVI: &str = "avi";

/// ffmpeg's filter that gives each packet of an AVI's picture the time of
/// its chunk's place. ffmpeg's AVI reader gives that place as the packet's
/// decode time and states no time the frame is shown at. ffmpeg's Matroska
/// muxer refuses a packet without that time. With `+genpts` the frames of
/// an AVI with B pictures lie up to four frames off mkvmerge's [measured]
const TIME_OF_THE_CHUNKS_PLACE: &str = "setts=pts=DTS";

/// ffprobe's name of H.264
const H264: &str = "h264";

/// How the read takes an AVI's picture, by ffprobe's name of its codec.
/// mkvmerge writes MPEG-4 part 2 as Video for Windows, and H.264 as H.264
/// (`src/input/r_avi.cpp`)
// TODO: DivX 3 (`msmpeg4v3`) as Video for Windows, once the owner takes it
const AVI_PICTURES: [(&str, AviPicture); 2] = [
    ("mpeg4", AviPicture::VideoForWindows),
    (H264, AviPicture::H264),
];

/// The starts of the four-character codes under which mkvmerge reads an
/// AVI's H.264 as H.264, in any case (`is_avc_fourcc`,
/// `src/common/avc/util.cpp`). mkvmerge writes H.264 under another code as
/// Video for Windows. ffmpeg's Matroska muxer writes no such track
const H264_CODES: [&str; 3] = ["avc", "h264", "x264"];

/// Whether `probe` is the probe of an AVI file
fn is_avi(probe: &MediaInfo) -> bool {
    let names = probe.container.format.as_deref().unwrap_or_default();

    names.split(',').any(|name| name == AVI)
}

/// Whether the rules of an AVI's pictures let ffmpeg's pipe carry `common`,
/// a track of the file of `probe`. An AVI's H.264 is carried under a code
/// that mkvmerge reads as H.264 alone, as ffprobe prints the code. Every
/// other track is
pub(super) fn avi_picture_carried(probe: &MediaInfo, common: &TrackCommon) -> bool {
    if !is_avi(probe) || common.codec != H264 {
        return true;
    }

    let printed = common.ffprobe.as_deref();
    let code = printed.and_then(|printed| match member(printed, "codec_tag_string")? {
        FfprobeValue::Scalar(value) => value.as_str(),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => None,
    });
    let code = code.unwrap_or_default().to_ascii_lowercase();

    H264_CODES.iter().any(|start| code.starts_with(start))
}

/// The picture streams that `spec` keeps of file `source`, an AVI file
/// whose probe is `probe`, each with how the read takes it. Empty for a
/// file of another kind
pub(super) fn avi_pictures(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
) -> Vec<(u64, AviPicture)> {
    if !is_avi(probe) {
        return Vec::new();
    }

    let picture_of = |common: &TrackCommon| {
        let mut pictures = AVI_PICTURES.iter();
        let of_codec = pictures.find(|(codec, _)| *codec == common.codec);
        of_codec.map(|(_, picture)| (u64::from(common.index), *picture))
    };
    let kept = spec.tracks.iter().filter(|track| track.source == source);
    let pictures = kept.filter_map(|track| match probe.track(track.id)? {
        (TrackKind::Video, common) => picture_of(common),
        _ => None,
    });

    pictures.collect()
}

/// The filter of each picture stream of an AVI file that `spec` keeps of
/// file `source`, whose probe is `probe`, by the stream's index
pub(super) fn avi_filters(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
) -> Vec<(u64, &'static str)> {
    let pictures = avi_pictures(spec, probe, source).into_iter();

    pictures
        .map(|(stream, _)| (stream, TIME_OF_THE_CHUNKS_PLACE))
        .collect()
}
