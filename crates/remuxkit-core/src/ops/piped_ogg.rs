use crate::languages;
use crate::probe::{FfprobeValue, MediaInfo, OggFacts, TrackCommon, member};

/// What the probe reads of an Ogg file of one logical stream that has each
/// of its pages, and whose comments name no chapter. The stream holds any
/// count of packets
const ONE_WHOLE_STREAM: OggFacts = OggFacts {
    streams: 1,
    missing_page: false,
    chapter_comments: false,
    opus_rate_unspecified: false,
    packets: 0,
};

/// The value of the LANGUAGE comment of `common`, a track of an Ogg file,
/// as ffprobe prints it among the track's tags. ffmpeg keeps a comment's
/// name as the file has it
fn language_comment(common: &TrackCommon) -> Option<String> {
    let tags = match member(common.ffprobe.as_deref()?, "tags")? {
        FfprobeValue::Object(tags) => tags,
        FfprobeValue::Scalar(_) | FfprobeValue::Array(_) => return None,
    };
    let (_, value) = (tags.iter()).find(|(name, _)| name.eq_ignore_ascii_case("language"))?;

    match value {
        FfprobeValue::Scalar(value) => Some(value.as_str().unwrap_or_default().to_owned()),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => Some(String::new()),
    }
}

/// Whether ffmpeg's pipe carries the Ogg file of `probe` into the muxer.
///
/// The file holds one logical stream, which no other follows, and no page
/// of it is missing (`OggFacts`). An Ogg file of more than one stream, a
/// chained file, and a file with a hole keep mkvmerge.
///
/// An Opus stream's header states its input sample rate. mkvmerge writes a
/// rate of 0 as the track's SamplingFrequency, which RFC 9559,
/// 5.1.4.1.29.1, has above 0.
///
/// No comment of the stream names a chapter. mkvmerge writes chapters of
/// such comments without an end, in English. ffmpeg's stream has them with
/// an end, in no language.
///
/// The file starts at 0. A file whose first page's granule position says
/// that samples came before it starts later, as mkvmerge writes it. The
/// muxer counts the samples from 0.
///
/// No picture of the file's comments is listed as a stream. mkvmerge writes
/// each such picture as an attachment.
///
/// A LANGUAGE comment is a code of ISO 639 in lowercase, which mkvmerge and
/// the muxer read the same. ffmpeg writes the comment as the track's
/// language as it is, and mkvmerge looks it up as a code or a name
// TODO: the cover pictures of an Ogg file, once the muxer attaches a picture
// of a METADATA_BLOCK_PICTURE comment as mkvmerge does
pub(super) fn ogg_file_carried(probe: &MediaInfo) -> bool {
    let container = &probe.container;
    let [track] = &probe.tracks[..] else {
        return false;
    };
    let language_read_alike = |value: String| {
        let lowercase = value.bytes().all(|byte| byte.is_ascii_lowercase());
        lowercase && languages::find(&value).is_some()
    };
    let language = track.common().and_then(language_comment);
    let one_whole_stream = |ogg: OggFacts| OggFacts { packets: 0, ..ogg } == ONE_WHOLE_STREAM;

    container.ogg.is_some_and(one_whole_stream)
        && container.start_secs == Some(0.0)
        && !container.attached_pictures
        && language.is_none_or(language_read_alike)
}
