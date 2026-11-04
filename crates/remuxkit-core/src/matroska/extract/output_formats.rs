use std::path::{Path, PathBuf};

/// The extension of the file a track of `codec_id` is extracted to. `None`
/// for a codec that is not extracted
pub fn extension(codec_id: &str) -> Option<&'static str> {
    let ext = match codec_id {
        "V_MPEG1" | "V_MPEG2" => "mpg",
        "V_MPEG4/ISO/AVC" => "h264",
        "V_MPEGH/ISO/HEVC" => "hevc",
        "V_VP8" | "V_VP9" | "V_AV1" => "ivf",
        "V_THEORA" | "A_VORBIS" => "ogg",
        "V_MS/VFW/FOURCC" => "avi",
        "A_AC3" => "ac3",
        "A_EAC3" => "eac3",
        "A_DTS" => "dts",
        "A_TRUEHD" => "thd",
        "A_MLP" => "mlp",
        "A_FLAC" => "flac",
        "A_OPUS" => "opus",
        "A_MPEG/L1" => "mp1",
        "A_MPEG/L2" => "mp2",
        "A_MPEG/L3" => "mp3",
        "A_ALAC" => "caf",
        "A_WAVPACK4" => "wv",
        "S_TEXT/UTF8" | "S_TEXT/ASCII" => "srt",
        "S_TEXT/ASS" | "S_ASS" => "ass",
        "S_TEXT/SSA" | "S_SSA" => "ssa",
        "S_TEXT/WEBVTT" => "vtt",
        "S_HDMV/PGS" => "sup",
        "S_VOBSUB" => "idx",
        id if id.starts_with("A_AAC") => "aac",
        "A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE" => "wav",
        _ => return None,
    };

    Some(ext)
}

/// Whether the file a track of `codec_id` is extracted to holds the times
/// of its frames. A bare stream and an audio file hold none
pub fn holds_times(codec_id: &str) -> bool {
    matches!(
        extension(codec_id),
        Some("ivf" | "srt" | "ass" | "ssa" | "vtt" | "sup" | "idx")
    )
}

/// What writes the file of an extracted track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    InProcess,
    /// ffmpeg copies the track into its muxer of this name
    Ffmpeg(&'static str),
}

/// What writes the file of a track of `codec_id`. `None` for a codec that
/// is not extracted
pub fn route(codec_id: &str) -> Option<Route> {
    extension(codec_id)?;

    Some(match codec_id {
        "A_WAVPACK4" => Route::Ffmpeg("wv"),
        "V_THEORA" => Route::Ffmpeg("ogg"),
        "V_MS/VFW/FOURCC" => Route::Ffmpeg("avi"),
        _ => Route::InProcess,
    })
}

/// The format a track of `codec_id` holds, when it is one remuxkit refuses
/// to extract
pub fn refused_format(codec_id: &str) -> Option<&'static str> {
    match codec_id {
        "S_KATE" => Some("Kate"),
        "S_TEXT/USF" => Some("USF"),
        "S_HDMV/TEXTST" => Some("TextST"),
        "A_TTA1" => Some("TTA"),
        _ => None,
    }
}

/// The files an extraction of a `codec_id` track to `path` writes. A VobSub
/// track writes an `.idx` and a `.sub` in place of the extension `path`
/// has. Any other track writes `path`
pub fn files_written(path: &Path, codec_id: Option<&str>) -> Vec<PathBuf> {
    match codec_id {
        Some("S_VOBSUB") => vec![path.with_extension("idx"), path.with_extension("sub")],
        _ => vec![path.to_owned()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_extracted_codec_has_an_extension_and_no_refused_one_does() {
        for (id, ext) in [
            ("V_MPEGH/ISO/HEVC", "hevc"),
            ("V_MPEG4/ISO/AVC", "h264"),
            ("V_AV1", "ivf"),
            ("A_AAC", "aac"),
            ("A_AAC/MPEG4/LC/SBR", "aac"),
            ("A_PCM/INT/LIT", "wav"),
            ("A_PCM/FLOAT/IEEE", "wav"),
            ("A_TRUEHD", "thd"),
            ("A_OPUS", "opus"),
            ("A_MPEG/L1", "mp1"),
            ("S_TEXT/UTF8", "srt"),
            ("S_ASS", "ass"),
            ("S_SSA", "ssa"),
            ("S_HDMV/PGS", "sup"),
            ("S_VOBSUB", "idx"),
        ] {
            assert_eq!(extension(id), Some(ext), "{id}");
        }

        for id in ["S_KATE", "S_TEXT/USF", "S_HDMV/TEXTST", "A_TTA1"] {
            assert_eq!(extension(id), None, "{id}");
            assert!(refused_format(id).is_some(), "{id}");
        }
        for id in ["V_REAL/RV40", "A_REAL/COOK", "S_DVBSUB", "A_MS/ACM", ""] {
            assert_eq!(extension(id), None, "{id}");
            assert_eq!(route(id), None, "{id}");
        }

        assert_eq!(route("V_MS/VFW/FOURCC"), Some(Route::Ffmpeg("avi")));
        assert_eq!(route("A_AC3"), Some(Route::InProcess));
    }

    #[test]
    fn vobsub_writes_a_pair_whatever_the_extension() {
        let vobsub = Some("S_VOBSUB");
        assert_eq!(
            files_written(Path::new("a/clip.remuxkit-tmp.idx"), vobsub),
            [
                PathBuf::from("a/clip.remuxkit-tmp.idx"),
                PathBuf::from("a/clip.remuxkit-tmp.sub")
            ]
        );
        assert_eq!(
            files_written(Path::new("clip.bin"), vobsub),
            [PathBuf::from("clip.idx"), PathBuf::from("clip.sub")],
            "the extension is replaced"
        );
        assert_eq!(
            files_written(Path::new("clip.idx"), Some("S_TEXT/UTF8")),
            [PathBuf::from("clip.idx")],
            "the pair is the codec's, not the extension's"
        );
        assert_eq!(
            files_written(Path::new("clip.srt"), None),
            [PathBuf::from("clip.srt")]
        );
    }
}
