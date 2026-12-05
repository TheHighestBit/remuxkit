use crate::mux::AviPicture;
use crate::probe::{MediaInfo, TrackCommon, TrackKind};
use crate::spec::RemuxSpec;

/// ffprobe's name of an AVI file
const AVI: &str = "avi";

/// ffmpeg's filter that gives each packet of an AVI's picture the time of
/// its chunk's place. ffmpeg's AVI reader gives that place as the packet's
/// decode time and states no time the frame is shown at. ffmpeg's Matroska
/// muxer refuses a packet without that time. With `+genpts` the frames of
/// an AVI with B pictures lie up to four frames off mkvmerge's [measured]
const TIME_OF_THE_CHUNKS_PLACE: &str = "setts=pts=DTS";

/// How the read takes an AVI's picture, by ffprobe's name of its codec.
/// mkvmerge writes MPEG-4 part 2 and DivX 3 as Video for Windows
/// (`src/input/r_avi.cpp`). A frame of either is a keyframe where its
/// picture is an I picture, whatever the file's index flags. mkvmerge flags
/// the frames of DivX 3 that the index flags. The read takes H.264 under
/// every code as H.264. mkvmerge does so under a code that starts with
/// `avc`, `h264` or `x264` alone, and writes H.264 under another code as
/// Video for Windows (`is_avc_fourcc`, `src/common/avc/util.cpp`)
const AVI_PICTURES: [(&str, AviPicture); 3] = [
    ("mpeg4", AviPicture::VideoForWindows),
    ("msmpeg4v3", AviPicture::DivX3),
    ("h264", AviPicture::H264),
];

/// Whether `probe` is the probe of an AVI file
fn is_avi(probe: &MediaInfo) -> bool {
    let names = probe.container.format.as_deref().unwrap_or_default();

    names.split(',').any(|name| name == AVI)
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
