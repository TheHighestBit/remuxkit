use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::mkvmerge::safe_path;
use super::mkvtoolnix;
use super::{Job, TOOL_TIMEOUT, command};
use crate::error::Error;
use crate::job::JobError;
use crate::spec::{Extraction, RemuxSpec, TrackRef};
use crate::tools::Tools;

/// mkvextract's command line for the extractions from file `source`.
/// Empty when there is nothing to extract. The tracks in `skipped` are
/// left out: a conversion or an encode writes their files
pub fn args(spec: &RemuxSpec, source: usize, skipped: &[TrackRef]) -> Vec<OsString> {
    let (mut tracks, mut attachments) = (Vec::new(), Vec::new());
    for e in &spec.extracts {
        match e {
            Extraction::Track { track, path }
                if track.source == source && !skipped.contains(track) =>
            {
                tracks.push(item(track.id, path));
            }
            Extraction::Attachment { id, path } if source == 0 => {
                attachments.push(item(*id, path));
            }
            Extraction::Track { .. }
            | Extraction::Attachment { .. }
            | Extraction::Rpu { .. }
            | Extraction::Hdr10Plus { .. } => {}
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

/// mkvextract's command line that writes tracks of `file` to files of
/// their own. Each of `tracks` is a track's mkvextract id in `file`,
/// counted from 0, and the path it is written to
pub(crate) fn track_args(file: &Path, tracks: &[(u64, &Path)]) -> Vec<OsString> {
    let items = tracks.iter().map(|(id, path)| item(*id, path));

    [safe_path(file), "tracks".into()]
        .into_iter()
        .chain(items)
        .collect()
}

/// One `id:path` item of a mode
fn item(id: u64, path: &Path) -> OsString {
    let mut item = OsString::from(format!("{id}:"));
    item.push(path);
    item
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
        // mkvextract writes no float PCM
        "A_PCM/INT/LIT" | "A_PCM/INT/BIG" => "wav",
        _ => return None,
    };

    Some(ext)
}

/// The files mkvextract writes for an extraction of a `codec_id` track
/// to `path`: for VobSub it strips the extension it is given and writes
/// the `.idx` and `.sub` pair, for anything else the file as named
pub(crate) fn files_written(path: &Path, codec_id: Option<&str>) -> Vec<PathBuf> {
    if codec_id == Some("S_VOBSUB") {
        vec![path.with_extension("idx"), path.with_extension("sub")]
    } else {
        vec![path.to_owned()]
    }
}

/// Spawn mkvextract with `args`; it speaks mkvmerge's `--gui-mode` protocol.
/// Must be called from within a tokio runtime
pub(crate) fn spawn(tools: &Tools, args: &[OsString]) -> Result<Job, Error> {
    mkvtoolnix::spawn(command(&tools.mkvextract), "mkvextract", args)
}

/// Write the attachment `id` of `input` to `dest`, waiting for the tool
pub async fn extract_attachment(
    tools: &Tools,
    input: &Path,
    id: u64,
    dest: &Path,
) -> Result<(), Error> {
    let args = [safe_path(input), "attachments".into(), item(id, dest)];
    let mut job = spawn(tools, &args)?;
    tokio::time::timeout(TOOL_TIMEOUT, async {
        while job.events.recv().await.is_some() {}
        job.handle.wait().await
    })
    .await
    // dropping the handle kills the child
    .unwrap_or_else(|_| Err(JobError::Io(std::io::ErrorKind::TimedOut.into())))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::info;

    #[test]
    fn args_carry_each_mode_the_source_has_items_for() {
        let mut spec = RemuxSpec::keeping_all(&info(Vec::new()), "in.mkv", "out.mkv");
        spec.extras.push("extra.mkv".into());
        assert!(args(&spec, 0, &[]).is_empty());

        spec.extracts = vec![
            Extraction::attachment(1, "cover.jpg"),
            Extraction::track(TrackRef::input(2), "in.ac3"),
            Extraction::track(TrackRef::new(1, 0), "extra.ac3"),
        ];
        assert_eq!(
            args(&spec, 0, &[]),
            ["in.mkv", "tracks", "2:in.ac3", "attachments", "1:cover.jpg"].map(OsString::from)
        );
        assert_eq!(
            args(&spec, 1, &[]),
            ["extra.mkv", "tracks", "0:extra.ac3"].map(OsString::from),
            "attachments are the input's alone"
        );

        // the converted track's item leaves
        assert_eq!(
            args(&spec, 0, &[TrackRef::input(2)]),
            ["in.mkv", "attachments", "1:cover.jpg"].map(OsString::from)
        );
        // an extra's track of the same id is another track
        assert_eq!(args(&spec, 0, &[TrackRef::new(1, 2)]), args(&spec, 0, &[]));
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
            ("A_PCM/INT/BIG", "wav"),
            ("A_TRUEHD", "thd"),
            ("A_OPUS", "opus"),
            ("S_TEXT/UTF8", "srt"),
            ("S_TEXT/ASCII", "srt"),
            ("S_HDMV/PGS", "sup"),
            ("S_VOBSUB", "idx"),
        ] {
            assert_eq!(extension(id), Some(ext), "{id}");
        }
        for id in [
            "V_REAL/RV40",
            "A_REAL/COOK",
            "S_DVBSUB",
            "A_MS/ACM",
            "A_PCM/FLOAT/IEEE",
            "",
        ] {
            assert_eq!(extension(id), None, "{id}");
        }

        // TODO add assertions here for invariants that the extensions must uphold.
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

    #[tokio::test]
    async fn extract_reports_a_missing_tool() {
        let tools = Tools {
            mkvextract: "definitely-not-a-real-mkvextract".into(),
            ..Default::default()
        };
        let dest = std::env::temp_dir().join("remuxkit-extract-test.bin");

        match extract_attachment(&tools, Path::new("x.mkv"), 1, &dest).await {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvextract"),
            other => panic!("expected JobSpawn, got: {other:?}"),
        }
    }
}
