use std::ffi::OsString;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use super::mkvmerge::safe_path;
use super::{Job, TOOL_TIMEOUT, command, output_within};
use crate::error::Error;
use crate::job::JobEvent;
use crate::probe::{Enhancement, RpuInfo};
use crate::pty;
use crate::tools::Tools;

/// The converter reads a Matroska file as well as a bare stream. From a
/// Matroska file it takes the first video track and no other
pub(crate) const READS_MATROSKA: bool = true;

/// The converted stream's extension. The codec stays HEVC, the only
/// one that carries an RPU
pub(crate) const EXTENSION: &str = "hevc";

/// `-m 2 convert --discard`: the RPUs rewritten for profile 8.1, the
/// enhancement layer dropped. On a Matroska `input` the converter takes
/// the first video track
pub fn args(input: &Path, output: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-m", "2", "convert", "--discard", "-i"]
        .map(OsString::from)
        .into();

    args.push(safe_path(input));
    args.push("-o".into());
    args.push(safe_path(output));
    args
}

/// The first RPU of `input`'s HEVC track `number` (the Matroska track
/// number): `extract-rpu --limit 1` into a temp file and `info --summary` on it.
pub(crate) async fn probe_rpu(tools: &Tools, input: &Path, number: Option<u64>) -> Option<RpuInfo> {
    let rpu = tempfile::Builder::new()
        .prefix("remuxkit-rpu-")
        .suffix(".bin")
        .tempfile()
        .ok()?
        .into_temp_path();

    let mut extract = command(&tools.dovi_tool);
    extract.args(["extract-rpu", "--limit", "1"]);
    if let Some(number) = number {
        extract.arg("--track-number").arg(number.to_string());
    }
    extract.arg("-i").arg(safe_path(input)).arg("-o").arg(&*rpu);
    let extracted = output_within(TOOL_TIMEOUT, &mut extract).await.ok()?.ok()?;
    if !extracted.status.success() {
        return None;
    }

    let mut info = command(&tools.dovi_tool);
    info.args(["info", "--summary", "-i"]).arg(&*rpu);
    let summary = output_within(TOOL_TIMEOUT, &mut info).await.ok()?.ok()?;
    if !summary.status.success() {
        return None;
    }

    parse_summary(&String::from_utf8_lossy(&summary.stdout))
}

/// `Profile: 7 (MEL)` and `DM version: 1 (CM v2.9)` out of the summary
pub(crate) fn parse_summary(summary: &str) -> Option<RpuInfo> {
    let field = |name: &str| {
        summary
            .lines()
            .find_map(|line| line.trim_start().strip_prefix(name))
    };

    let mut profile = field("Profile:")?.split_whitespace();
    let number = profile.next()?.parse().ok()?;
    let enhancement = match profile.next() {
        Some("(MEL)") => Some(Enhancement::Mel),
        Some("(FEL)") => Some(Enhancement::Fel),
        _ => None,
    };
    let dm_version = field("DM version:")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;

    Some(RpuInfo {
        profile: number,
        enhancement,
        dm_version,
    })
}

/// CSI (`ESC [ … final`) and OSC (`ESC ] … BEL` or `ESC \`) sequences
static VT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap()
});
static PERCENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)%").unwrap());

/// Spawn dovi_tool with `args` on a pseudo-terminal, the only place it
/// draws its progress. Must be called from within a tokio runtime
pub(crate) fn spawn(tools: &Tools, args: &[OsString]) -> Result<Job, Error> {
    pty::spawn(&tools.dovi_tool, "dovi_tool", args, event)
}

/// One chunk of the pty stream, a line or a redraw of the progress bar,
/// as an event: an `Error:` line is the failure, the last percentage is
/// progress, anything else is nothing
pub(crate) fn event(chunk: &str) -> Option<JobEvent> {
    let plain = VT.replace_all(chunk, "");
    let plain = plain.trim();

    if let Some(message) = plain.strip_prefix("Error:") {
        return Some(JobEvent::Error(message.trim().to_owned()));
    }

    let percent: f32 = PERCENT.captures_iter(plain).last()?[1].parse().ok()?;
    Some(JobEvent::Progress((percent / 100.0).clamp(0.0, 1.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_name_the_mode_and_the_files() {
        assert_eq!(
            args(Path::new("in.mkv"), Path::new("out.hevc")),
            [
                "-m",
                "2",
                "convert",
                "--discard",
                "-i",
                "in.mkv",
                "-o",
                "out.hevc"
            ]
            .map(OsString::from)
        );

        // a name the converter would read as an option reaches it absolute
        let weird = args(Path::new("-weird.mkv"), Path::new("out.hevc"));
        assert!(Path::new(&weird[5]).is_absolute(), "got {:?}", weird[5]);
    }

    #[test]
    fn the_summary_names_the_profile_its_layer_and_the_dm_version() {
        let summary = |profile: &str, dm: &str| {
            format!(
                "Parsing RPU file...\n\nSummary:\n  Frames: 1\n  Profile: {profile}\n  DM version: {dm}\n  Scene/shot count: 0\n"
            )
        };
        let rpu = |profile, enhancement, dm_version| RpuInfo {
            profile,
            enhancement,
            dm_version,
        };

        assert_eq!(
            parse_summary(&summary("7 (MEL)", "1 (CM v2.9)")),
            Some(rpu(7, Some(Enhancement::Mel), 1))
        );
        assert_eq!(
            parse_summary(&summary("7 (FEL)", "1 (CM v2.9)")),
            Some(rpu(7, Some(Enhancement::Fel), 1))
        );
        assert_eq!(
            parse_summary(&summary("8", "2 (CM v4.0)")),
            Some(rpu(8, None, 2))
        );
        for broken in [
            "",
            "Error: No RPU was found in input file",
            "Profile: 7 (MEL)",
        ] {
            assert_eq!(parse_summary(broken), None, "summary: {broken:?}");
        }
    }

    #[test]
    fn a_chunk_gives_its_last_percentage_or_its_error_line() {
        // captured under winpty: the note, the bar, the failure
        assert_eq!(event("Converter: Matroska input is experimental!"), None);
        assert_eq!(
            event("[00:00:00] ████████████████████████████████████████████████████████████ 100%"),
            Some(JobEvent::Progress(1.0))
        );
        assert_eq!(
            event("Error: Input file doesn't exist."),
            Some(JobEvent::Error("Input file doesn't exist.".to_owned()))
        );

        // captured under ConPTY: the title on start, the bar in colour,
        // padded to the width, the cursor put back (bar and padding
        // shortened here), modes reset in front of a line, the exit
        assert_eq!(event("\x1b[m\x1b]0;dovi_tool.exe\x07\x1b[?25h"), None);
        assert_eq!(
            event("[00:00:00] \x1b[36m████████ \x1b[m100%        \x1b[1;325H"),
            Some(JobEvent::Progress(1.0))
        );
        assert_eq!(
            event("\x1b[?9001l\x1b[?1004lError: boom "),
            Some(JobEvent::Error("boom".to_owned()))
        );
        assert_eq!(event("\x1b[?25l\x1b[?9001l\x1b[?1004l\x1b[H"), None);

        // a title with the string terminator, the form ConPTY does not use
        assert_eq!(
            event("\x1b]0;dovi_tool\x1b\\Error: boom\x1b[0m"),
            Some(JobEvent::Error("boom".to_owned()))
        );

        // a chunk carrying two redraws reports the later one
        assert_eq!(event("… 42%\r… 43%"), Some(JobEvent::Progress(0.43)));
        for chunk in ["", "%", "100", "[00:00:07]", "\x1b[2K"] {
            assert_eq!(event(chunk), None, "chunk: {chunk:?}");
        }
    }
}
