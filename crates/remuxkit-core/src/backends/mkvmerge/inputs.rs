use mp4ameta::ImgFmt;
use muxkit::identity::AttachedFile;

use crate::probe::RawStream;

/// The formats mkvmerge reads, by the name ffprobe gives the format. A
/// name ffprobe joins with commas names one when any of its parts is here
const READ_FORMATS: &[&str] = &[
    "matroska",
    "webm",
    "mov",
    "mp4",
    "avi",
    "flv",
    "wav",
    "w64",
    "ogg",
    "flac",
    "sup",
    "rm",
    "tta",
    "vc1",
    "wv",
    "ivf",
    "caf",
    "dirac",
    "webvtt",
    "srt",
    "ass",
    "vobsub",
    "h264",
    "hevc",
    "mp3",
    "ac3",
    "eac3",
    "aac",
    "loas",
    "dts",
    "dtshd",
    "mpegts",
    "mpeg",
    "obu",
    "truehd",
    "mpegvideo",
    "mlp",
];

/// The starts of the codec names of the audio mkvmerge reads in a WAV file
const WAV_CODECS: &[&str] = &["pcm_s", "pcm_u8", "pcm_f", "ac3", "eac3", "dts"];

/// Whether mkvmerge reads a file of `format`, the name ffprobe gives it,
/// with `streams`. `None` when ffprobe names no format. mkvmerge reads PCM,
/// AC-3 and DTS alone in a WAV file. It refuses an AVI file of DV type 1,
/// whose video has no codec tag
pub(crate) fn reads(format: Option<&str>, streams: &[RawStream]) -> Option<bool> {
    let names: Vec<&str> = format?.split(',').collect();
    let named = |wanted: &[&str]| names.iter().any(|name| wanted.contains(name));
    if !named(READ_FORMATS) {
        return Some(false);
    }

    let wav_codec = |stream: &RawStream| {
        let codec = stream.codec_name.as_deref().unwrap_or("");
        WAV_CODECS.iter().any(|start| codec.starts_with(start))
    };
    let dv_type_1 = |stream: &RawStream| {
        let codec = stream.codec_name.as_deref();
        codec == Some("dvvideo") && stream.codec_tag.as_deref() == Some("0x0000")
    };
    let refused = if named(&["wav", "w64"]) {
        !streams.iter().all(wav_codec)
    } else if named(&["avi"]) {
        streams.iter().any(dv_type_1)
    } else {
        false
    };

    Some(!refused)
}

/// The attachments of `files` that mkvmerge lists. It leaves out a file
/// without data or a media type. It leaves out a file whose UID an earlier
/// listed file has too
pub(crate) fn listed_attachments(files: &[AttachedFile]) -> Vec<&AttachedFile> {
    let mut listed: Vec<&AttachedFile> = Vec::new();
    for file in files {
        let has_data = file.size.is_some_and(|size| size > 0);
        let typed = file.media_type.as_deref().is_some_and(|t| !t.is_empty());
        let uid = file.uid.filter(|uid| *uid != 0);
        let repeated = uid.is_some() && listed.iter().any(|earlier| earlier.uid == uid);
        if has_data && typed && !repeated {
            listed.push(file);
        }
    }

    listed
}

/// `media_type` with a legacy font media type in its current name, as
/// mkvmerge names it
pub(crate) fn font_media_type(media_type: &str) -> &str {
    match media_type {
        "application/vnd.ms-opentype" | "application/x-font-otf" => "font/otf",
        "application/x-font-ttf" | "application/x-truetype-font" => "font/ttf",
        other => other,
    }
}

/// The file name and the media type mkvmerge gives an MP4 file's cover of
/// `format`
pub(crate) fn mp4_cover_name(format: ImgFmt) -> (&'static str, &'static str) {
    match format {
        ImgFmt::Bmp => ("cover.bmp", "image/bmp"),
        ImgFmt::Jpeg => ("cover.jpg", "image/jpeg"),
        ImgFmt::Png => ("cover.png", "image/png"),
    }
}
