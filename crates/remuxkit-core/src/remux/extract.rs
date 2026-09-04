use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::languages;
use crate::probe::TrackCommon;

use super::args::safe_path;
use super::spec::{Extraction, RemuxSpec, STAGING_SUFFIX, TrackFlag, TrackSelection};

/// `clip.eng.srt` is written as `clip.eng.remuxkit-tmp.srt` until the job
/// completes: the marker before the extension, since mkvextract derives
/// VobSub's `.sub` from the name it is given
pub(super) fn staging_path(path: &Path) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_owned();
    name.push(STAGING_SUFFIX);
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }

    path.with_file_name(name)
}

/// The files mkvextract writes for an extraction to `path`: the file, and
/// VobSub's `.sub` beside its `.idx`
pub(super) fn files_written(path: &Path) -> Vec<PathBuf> {
    let mut files = vec![path.to_owned()];
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("idx"))
    {
        files.push(path.with_extension("sub"));
    }

    files
}

/// mkvextract's command line for the extractions of mkvmerge file `source`:
/// the file, then `tracks` with one `id:path` item each; empty when the
/// source has none
pub fn to_mkvextract_args(spec: &RemuxSpec, source: usize) -> Vec<OsString> {
    let items: Vec<OsString> = spec
        .extracts
        .iter()
        .filter_map(|e| match e {
            Extraction::Track { track, path } if track.source == source => {
                let mut item = OsString::from(format!("{}:", track.id));
                item.push(path);
                Some(item)
            }
            Extraction::Track { .. } => None,
        })
        .collect();
    let Some(input) = spec.source_path(source).filter(|_| !items.is_empty()) else {
        return Vec::new();
    };

    let mut args = vec![safe_path(input), "tracks".into()];
    args.extend(items);
    args
}

/// Whether the probe reads the format back; `usf` and `textst` have no
/// demuxer in ffprobe
pub fn probeable(ext: &str) -> bool {
    !matches!(ext, "usf" | "textst")
}

/// The Matroska codec id the output would carry for `track`
pub fn effective_codec_id<'a>(
    track: &'a TrackCommon,
    _selection: Option<&TrackSelection>,
) -> Option<&'a str> {
    // TODO: a transform on the selection changes the id it carries
    track.codec_id.as_deref()
}

/// The extension of the file mkvextract writes for a codec id
pub fn extension(codec_id: &str) -> Option<&'static str> {
    let ext = match codec_id {
        "V_MPEG1" | "V_MPEG2" => "mpg",
        "V_MPEG4/ISO/AVC" => "h264",
        "V_MPEGH/ISO/HEVC" => "hevc",
        "V_VP8" | "V_VP9" | "V_AV1" => "ivf",
        "V_THEORA" | "A_VORBIS" | "S_KATE" => "ogg",
        "V_MS/VFW/FOURCC" => "avi",
        "A_AC3" => "ac3",
        "A_EAC3" => "eac3",
        "A_DTS" => "dts",
        "A_TRUEHD" => "thd",
        "A_MLP" => "mlp",
        "A_FLAC" => "flac",
        "A_OPUS" => "opus",
        "A_MPEG/L2" => "mp2",
        "A_MPEG/L3" => "mp3",
        "A_ALAC" => "caf",
        "A_TTA1" => "tta",
        "A_WAVPACK4" => "wv",
        "S_TEXT/UTF8" | "S_TEXT/ASCII" => "srt",
        "S_TEXT/ASS" => "ass",
        "S_TEXT/SSA" => "ssa",
        "S_TEXT/WEBVTT" => "vtt",
        "S_TEXT/USF" => "usf",
        "S_HDMV/PGS" => "sup",
        "S_HDMV/TEXTST" => "textst",
        "S_VOBSUB" => "idx",
        id if id.starts_with("A_AAC") => "aac",
        id if id.starts_with("A_PCM/") => "wav",
        _ => return None,
    };

    Some(ext)
}

/// `<stem>[.<lang>][.forced][.sdh].<ext>` When `taken` already
/// holds the name, the track's ref goes before the extension;
/// `None` for a codec mkvextract cannot write
pub fn file_name(
    stem: &str,
    track: &TrackCommon,
    selection: &TrackSelection,
    taken: &[impl AsRef<str>],
) -> Option<String> {
    let ext = extension(effective_codec_id(track, Some(selection))?)?;

    let mut base = stem.to_owned();
    if let Some(lang) = language(track, selection) {
        base.push('.');
        base.push_str(lang);
    }
    let flag = |flag: TrackFlag| selection.flag(flag).unwrap_or_else(|| flag.of(track));
    if flag(TrackFlag::Forced) {
        base.push_str(".forced");
    }
    if flag(TrackFlag::HearingImpaired) {
        base.push_str(".sdh");
    }

    // case does not tell files apart on the file systems the outputs land on
    let free = |name: &str| !taken.iter().any(|t| t.as_ref().eq_ignore_ascii_case(name));
    let plain = format!("{base}.{ext}");
    if free(&plain) {
        return Some(plain);
    }
    let id = selection.track_ref();
    let with_id = format!("{base}.{id}.{ext}");
    if free(&with_id) {
        return Some(with_id);
    }

    (2..)
        .map(|n| format!("{base}.{id}-{n}.{ext}"))
        .find(|name| free(name))
}

/// The language the output would carry, as the tag mkvmerge writes
fn language<'a>(track: &'a TrackCommon, selection: &'a TrackSelection) -> Option<&'a str> {
    let tag = selection
        .language
        .as_deref()
        .or(track.language_ietf.as_deref())
        .or(track.language.as_deref())
        .map(languages::tag_for)?;

    (!tag.is_empty() && !tag.eq_ignore_ascii_case("und")).then_some(tag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{common, subtitle};

    fn probed(codec_id: &str) -> (TrackCommon, TrackSelection) {
        let mut track = common(4);
        track.codec_id = Some(codec_id.to_owned());
        (track, TrackSelection::keeping(&subtitle(4)).unwrap())
    }

    #[test]
    fn staging_keeps_the_extension_last() {
        assert_eq!(
            staging_path(Path::new("a/clip.eng.srt")),
            Path::new("a/clip.eng.remuxkit-tmp.srt")
        );
        assert_eq!(
            staging_path(Path::new("noext")),
            Path::new("noext.remuxkit-tmp")
        );
        assert_eq!(
            files_written(Path::new("a/clip.remuxkit-tmp.idx")),
            [
                PathBuf::from("a/clip.remuxkit-tmp.idx"),
                PathBuf::from("a/clip.remuxkit-tmp.sub")
            ]
        );
        assert_eq!(
            files_written(Path::new("clip.srt")),
            [PathBuf::from("clip.srt")]
        );
    }

    #[test]
    fn extensions_follow_the_manual() {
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
            ("S_TEXT/UTF8", "srt"),
            ("S_TEXT/ASCII", "srt"),
            ("S_HDMV/PGS", "sup"),
            ("S_VOBSUB", "idx"),
        ] {
            assert_eq!(extension(id), Some(ext), "{id}");
        }
        for id in ["V_REAL/RV40", "A_REAL/COOK", "S_DVBSUB", "A_MS/ACM", ""] {
            assert_eq!(extension(id), None, "{id}");
        }

        // TODO add assertions here for invariants that the extensions must uphold.
    }

    #[test]
    fn name_carries_the_effective_language() {
        let none: &[&str] = &[];
        let (mut track, mut selection) = probed("S_TEXT/UTF8");
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.srt")
        );

        track.language = Some("eng".to_owned());
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.en.srt"),
            "the ISO code reads as its tag"
        );

        track.language_ietf = Some("en-US".to_owned());
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.en-US.srt"),
            "the IETF tag wins over the ISO code"
        );

        selection.language = Some("ger".to_owned());
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.de.srt"),
            "the edit wins over both"
        );

        selection.language = Some("und".to_owned());
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.srt"),
            "und is left out"
        );
    }

    #[test]
    fn name_carries_the_effective_flags() {
        let none: &[&str] = &[];
        let (mut track, mut selection) = probed("S_HDMV/PGS");
        track.language = Some("ja".to_owned());
        track.forced = true;
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.ja.forced.sup")
        );

        selection.forced = Some(false);
        selection.hearing_impaired = Some(true);
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.ja.sdh.sup"),
            "edits override the probed flags"
        );

        selection.forced = None;
        assert_eq!(
            file_name("clip", &track, &selection, none).as_deref(),
            Some("clip.ja.forced.sdh.sup"),
            "forced before sdh"
        );
    }

    #[test]
    fn taken_names_get_the_track_ref() {
        let (mut track, selection) = probed("S_TEXT/UTF8");
        track.language = Some("en".to_owned());

        assert_eq!(
            file_name("clip", &track, &selection, &["clip.en.srt"]).as_deref(),
            Some("clip.en.4.srt")
        );
        assert_eq!(
            file_name("clip", &track, &selection, &["CLIP.EN.SRT"]).as_deref(),
            Some("clip.en.4.srt"),
            "taken regardless of case"
        );
        assert_eq!(
            file_name(
                "clip",
                &track,
                &selection,
                &["clip.en.srt", "clip.en.4.srt"]
            )
            .as_deref(),
            Some("clip.en.4-2.srt"),
            "still free when the ref is taken too"
        );

        let borrowed = TrackSelection::keeping_from(1, &subtitle(4)).unwrap();
        assert_eq!(
            file_name("clip", &track, &borrowed, &["clip.en.srt"]).as_deref(),
            Some("clip.en.A4.srt"),
            "a borrowed track's ref carries its letter"
        );
    }

    #[test]
    fn no_name_without_an_output_format() {
        let none: &[&str] = &[];
        let (track, selection) = probed("S_DVBSUB");
        assert_eq!(file_name("clip", &track, &selection, none), None);

        let (mut track, selection) = probed("S_TEXT/UTF8");
        track.codec_id = None;
        assert_eq!(file_name("clip", &track, &selection, none), None);
    }
}
