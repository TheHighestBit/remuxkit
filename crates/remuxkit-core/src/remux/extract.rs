use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::languages;
use crate::probe::{Attachment, MediaInfo, TrackCommon};

use super::args::safe_path;
use super::spec::{
    Destination, Extraction, RemuxSpec, STAGING_SUFFIX, TrackFlag, TrackRef, TrackSelection,
    same_path, selectable,
};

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

/// The files mkvextract writes for an extraction of a `codec_id` track
/// to `path`: for VobSub it strips the extension it is given and writes
/// the `.idx` and `.sub` pair, for anything else the file as named
pub(super) fn files_written(path: &Path, codec_id: Option<&str>) -> Vec<PathBuf> {
    if codec_id == Some("S_VOBSUB") {
        vec![path.with_extension("idx"), path.with_extension("sub")]
    } else {
        vec![path.to_owned()]
    }
}

/// The codec id of `track` as `probes` know it
pub(super) fn codec_id(probes: &[MediaInfo], track: TrackRef) -> Option<&str> {
    let probed = probes
        .get(track.source)?
        .tracks
        .iter()
        .find(|t| selectable(t).is_some_and(|(id, ..)| id == track.id))?;

    // TODO: the selection's transform, once one can change the id
    effective_codec_id(probed.common()?, None)
}

/// mkvextract's command line for the extractions of mkvmerge file `source`:
/// the file, then each mode it has items for, `tracks` and `attachments`,
/// with one `id:path` item each; empty when the source has none
pub fn to_mkvextract_args(spec: &RemuxSpec, source: usize) -> Vec<OsString> {
    let item = |id: u64, path: &Path| {
        let mut item = OsString::from(format!("{id}:"));
        item.push(path);
        item
    };
    let (mut tracks, mut attachments) = (Vec::new(), Vec::new());
    for e in &spec.extracts {
        match e {
            Extraction::Track { track, path } if track.source == source => {
                tracks.push(item(track.id, path));
            }
            Extraction::Attachment { id, path } if source == 0 => {
                attachments.push(item(*id, path));
            }
            Extraction::Track { .. } | Extraction::Attachment { .. } => {}
        }
    }
    let Some(input) = spec
        .source_path(source)
        .filter(|_| !tracks.is_empty() || !attachments.is_empty())
    else {
        return Vec::new();
    };

    let mut args = vec![safe_path(input)];
    for (mode, items) in [("tracks", tracks), ("attachments", attachments)] {
        if !items.is_empty() {
            args.push(mode.into());
            args.extend(items);
        }
    }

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

    Some(free_name(
        &base,
        ext,
        &selection.track_ref().to_string(),
        taken,
    ))
}

/// The attachment's own name, `attachment-<id>` when it has none; when
/// `taken` already holds the name, the id goes before the extension
pub fn attachment_file_name(a: &Attachment, taken: &[impl AsRef<str>]) -> String {
    let own = a
        .filename
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_name)
        .map_or_else(
            || format!("attachment-{}", a.id),
            |n| n.to_string_lossy().into_owned(),
        );
    let own = Path::new(&own);
    let base = own.file_stem().unwrap_or_default().to_string_lossy();
    let ext = own.extension().unwrap_or_default().to_string_lossy();

    free_name(&base, &ext, &a.id.to_string(), taken)
}

/// `base.ext` unless `taken` holds it, then with `id` before the
/// extension, then numbered
fn free_name(base: &str, ext: &str, id: &str, taken: &[impl AsRef<str>]) -> String {
    let free = |name: &str| !taken.iter().any(|t| t.as_ref().eq_ignore_ascii_case(name));
    let with = |infix: &str| {
        if ext.is_empty() {
            format!("{base}{infix}")
        } else {
            format!("{base}{infix}.{ext}")
        }
    };

    let plain = with("");
    if free(&plain) {
        return plain;
    }
    let with_id = with(&format!(".{id}"));
    if free(&with_id) {
        return with_id;
    }
    let mut n = 2;
    loop {
        let name = with(&format!(".{id}-{n}"));
        if free(&name) {
            return name;
        }
        n += 1;
    }
}

/// Where an extraction of `track` into `dir` goes when it doesn't get
/// an explicit path in `spec`
pub fn derived_path(
    spec: &RemuxSpec,
    dir: &Path,
    track: &TrackCommon,
    selection: &TrackSelection,
) -> Option<PathBuf> {
    let source = spec.source_path(selection.source)?;
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();

    Some(dir.join(file_name(&stem, track, selection, &taken(spec, dir))?))
}

/// Where an extraction of attachment `a` into `dir` goes when it doesn't
/// get an explicit path in `spec`
pub fn attachment_path(spec: &RemuxSpec, dir: &Path, a: &Attachment) -> PathBuf {
    dir.join(attachment_file_name(a, &taken(spec, dir)))
}

/// The names the job already writes or reads in `dir`: its extractions,
/// its output and every source it reads
fn taken(spec: &RemuxSpec, dir: &Path) -> Vec<String> {
    let output = match &spec.destination {
        Destination::NewFile { path } => Some(path.as_path()),
        Destination::InPlace | Destination::Untouched => None,
    };

    spec.extracts
        .iter()
        .map(Extraction::path)
        .chain(output)
        .chain(spec.read_sources())
        .filter(|path| same_path(path.parent().unwrap_or(Path::new("")), dir))
        .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .collect()
}

/// The folder every extraction of the spec sits in; `None` while there
/// are none, or they are spread over several
pub fn shared_folder(spec: &RemuxSpec) -> Option<&Path> {
    let mut folders = spec
        .extracts
        .iter()
        .map(|e| e.path().parent().unwrap_or(Path::new("")));
    let first = folders.next()?;

    folders.all(|f| same_path(f, first)).then_some(first)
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
    use super::super::spec::TrackRef;
    use super::*;
    use crate::testing::{attachment, common, info, subtitle};

    fn probed(codec_id: &str) -> (TrackCommon, TrackSelection) {
        let mut track = common(4);
        track.codec_id = Some(codec_id.to_owned());
        (track, TrackSelection::keeping(&subtitle(4)).unwrap())
    }

    #[test]
    fn derived_paths_step_aside_within_their_folder() {
        let (track, selection) = probed("S_TEXT/UTF8");
        let mut spec = RemuxSpec::keeping_all(&info(vec![subtitle(4)]), "movies/in.mkv", "out.mkv");
        assert_eq!(shared_folder(&spec), None, "nothing extracted yet");

        let dir = Path::new("movies");
        let first = derived_path(&spec, dir, &track, &selection).unwrap();
        assert_eq!(first, Path::new("movies/in.srt"));
        spec.extracts
            .push(Extraction::track(selection.track_ref(), first));
        assert_eq!(shared_folder(&spec), Some(dir));

        assert_eq!(
            derived_path(&spec, dir, &track, &selection).unwrap(),
            Path::new("movies/in.4.srt"),
            "the name is taken in that folder"
        );
        assert_eq!(
            derived_path(&spec, Path::new("subs"), &track, &selection).unwrap(),
            Path::new("subs/in.srt"),
            "and free in another"
        );

        spec.extracts
            .push(Extraction::track(selection.track_ref(), "subs/in.srt"));
        assert_eq!(shared_folder(&spec), None, "spread over two folders");
    }

    #[test]
    fn what_the_job_reads_or_writes_holds_its_name() {
        let (track, selection) = probed("S_TEXT/UTF8");
        let dir = Path::new("movies");

        // a borrowed file under the derived name
        let mut spec = RemuxSpec::keeping_all(&info(vec![subtitle(4)]), "movies/in.mkv", "out.mkv");
        spec.extras.push("movies/in.srt".into());
        let mut borrowed = TrackSelection::keeping(&subtitle(0)).unwrap();
        borrowed.source = 1;
        spec.tracks.push(borrowed);
        assert_eq!(
            derived_path(&spec, dir, &track, &selection).unwrap(),
            Path::new("movies/in.4.srt")
        );

        // an extra nothing reads is not in the way
        spec.tracks.pop();
        assert_eq!(
            derived_path(&spec, dir, &track, &selection).unwrap(),
            Path::new("movies/in.srt")
        );

        // the output
        spec.destination = Destination::new_file("movies/in.srt");
        assert_eq!(
            derived_path(&spec, dir, &track, &selection).unwrap(),
            Path::new("movies/in.4.srt")
        );
    }

    #[test]
    fn attachments_keep_their_own_names() {
        let named = |id: u64, name: &str| {
            let mut a = attachment(id);
            a.filename = Some(name.to_owned());
            a
        };
        let none: &[&str] = &[];
        assert_eq!(
            attachment_file_name(&named(1, "cover.jpg"), none),
            "cover.jpg"
        );
        assert_eq!(
            attachment_file_name(&named(1, "cover.jpg"), &["Cover.JPG"]),
            "cover.1.jpg"
        );
        assert_eq!(
            attachment_file_name(&named(1, "cover.jpg"), &["cover.jpg", "cover.1.jpg"]),
            "cover.1-2.jpg"
        );
        assert_eq!(
            attachment_file_name(&named(2, "fonts/a.ttf"), none),
            "a.ttf",
            "a stored path keeps its last part"
        );
        assert_eq!(
            attachment_file_name(&named(3, "README"), &["README"]),
            "README.3"
        );
        assert_eq!(attachment_file_name(&attachment(4), none), "attachment-4");

        let mut spec = RemuxSpec::keeping_all(&info(Vec::new()), "movies/in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::attachment(1, "movies/cover.jpg"));
        assert_eq!(
            attachment_path(&spec, Path::new("movies"), &named(2, "cover.jpg")),
            Path::new("movies/cover.2.jpg")
        );
        assert_eq!(shared_folder(&spec), Some(Path::new("movies")));
    }

    #[test]
    fn args_carry_each_mode_the_source_has_items_for() {
        let mut spec = RemuxSpec::keeping_all(&info(Vec::new()), "in.mkv", "out.mkv");
        spec.extras.push("extra.mkv".into());
        assert!(to_mkvextract_args(&spec, 0).is_empty());

        spec.extracts = vec![
            Extraction::attachment(1, "cover.jpg"),
            Extraction::track(TrackRef::input(2), "in.ac3"),
            Extraction::track(TrackRef { source: 1, id: 0 }, "extra.ac3"),
        ];
        assert_eq!(
            to_mkvextract_args(&spec, 0),
            ["in.mkv", "tracks", "2:in.ac3", "attachments", "1:cover.jpg"].map(OsString::from)
        );
        assert_eq!(
            to_mkvextract_args(&spec, 1),
            ["extra.mkv", "tracks", "0:extra.ac3"].map(OsString::from),
            "attachments are the input's alone"
        );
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
            "mkvextract replaces the extension it is given"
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
