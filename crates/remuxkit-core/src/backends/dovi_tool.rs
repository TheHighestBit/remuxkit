use std::ffi::OsString;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use super::mkvmerge::safe_path;
use crate::job::JobEvent;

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

/// CSI (`ESC [ … final`) and OSC (`ESC ] … BEL` or `ESC \`) sequences
static VT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap()
});
static PERCENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)%").unwrap());

/// One chunk of the pty stream, a line or a redraw of the progress bar,
/// as an event: an `Error:` line is the failure, the last percentage is
/// progress, anything else is nothing
// TODO: the pty reader feeds it
#[allow(dead_code)]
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
