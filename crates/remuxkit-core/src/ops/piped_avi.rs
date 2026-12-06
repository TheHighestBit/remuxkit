use super::remux_refusals::AviPictureRefusal;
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

/// The bytes of a BITMAPINFOHEADER. The entry of Video for Windows is made
/// of the stream format that starts with one
const BITMAPINFOHEADER_BYTES: u32 = 40;

/// The pic_order_cnt_type of H.264 that remuxkit's framer does not read
const ORDER_COUNT_TYPE_1: u8 = 1;

/// Whether `probe` is the probe of an AVI file
fn is_avi(probe: &MediaInfo) -> bool {
    let names = probe.container.format.as_deref().unwrap_or_default();

    names.split(',').any(|name| name == AVI)
}

/// Why the read does not take `common`, a track of the file of `probe`, by
/// what the probe read of the file's header list and of the track's first
/// chunks. `None` for a track it takes. Only a picture of an AVI file whose
/// codec `AVI_PICTURES` names is held to it.
///
/// The read takes a picture that the header states as a picture, with a
/// frame rate. It makes the entry of Video for Windows and of DivX 3 of the
/// stream format, which holds a BITMAPINFOHEADER at the least. remuxkit's
/// framer reads no SPS of picture order count type 1, and no picture coded
/// as a field. So the read takes no H.264 whose first SPS is of type 1, or
/// whose first picture is a field. An SPS that allows fields is no bar,
/// where the pictures are frames
pub(super) fn avi_picture_refusal(
    probe: &MediaInfo,
    common: &TrackCommon,
) -> Option<AviPictureRefusal> {
    let of_codec = AVI_PICTURES
        .iter()
        .find(|(codec, _)| *codec == common.codec);
    let video = matches!(
        probe.track(common.index.into()),
        Some((TrackKind::Video, _))
    );
    let (_, picture) = of_codec.filter(|_| video && is_avi(probe))?;
    let Some(streams) = probe.container.avi_streams.as_deref() else {
        return Some(AviPictureRefusal::HeaderListUnread);
    };
    let index = usize::try_from(common.index).ok();
    let Some(stream) = index.and_then(|index| streams.get(index)) else {
        return Some(AviPictureRefusal::NoStream);
    };
    if !stream.picture {
        return Some(AviPictureRefusal::NotAPicture);
    }
    if !stream.frame_rate {
        return Some(AviPictureRefusal::NoFrameRate);
    }

    match picture {
        AviPicture::VideoForWindows | AviPicture::DivX3 => (stream.format_bytes
            < BITMAPINFOHEADER_BYTES)
            .then_some(AviPictureRefusal::FormatShort {
                bytes: stream.format_bytes,
            }),
        AviPicture::H264 => {
            let h264 = stream.h264?;
            if h264.pic_order_cnt_type == Some(ORDER_COUNT_TYPE_1) {
                return Some(AviPictureRefusal::H264PictureOrderType1);
            }

            h264.first_picture_a_field
                .then_some(AviPictureRefusal::H264FirstPictureAField)
        }
    }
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
