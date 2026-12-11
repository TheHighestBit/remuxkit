#[cfg(test)]
mod components_tests;
pub mod decode;
#[cfg(test)]
mod decode_tests;
#[cfg(not(target_os = "macos"))]
pub mod vulkan;

use std::ffi::{CString, OsStr, OsString, c_char, c_int};

/// The version of the linked ffmpeg, such as `9.1`
pub const FFMPEG_VERSION: &str = env!("REMUXKIT_FFMPEG_VERSION");

/// ffmpeg, the encoders linked beside it and the crates that write Dolby
/// Vision and HDR10+ metadata. Each comes with its version, as
/// `("x265", "4.3")`. ffmpeg is first
pub const LIBRARY_VERSIONS: &[(&str, &str)] =
    include!(concat!(env!("OUT_DIR"), "/library_versions.rs"));

/// The notices of remuxkit's binaries. The licence the binaries are
/// conveyed under comes first. The licences and notices of what they link
/// and embed follow
pub const NOTICES: &str = include_str!(concat!(env!("OUT_DIR"), "/notices.txt"));

/// The copyright and licence lines of the binaries, worded as the GNU
/// Coding Standards word them for `--version`
pub const LICENCE_LINES: &str = "Copyright (C) 2026 the remuxkit authors
License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>
This is free software: you are free to change and redistribute it.
There is NO WARRANTY, to the extent permitted by law.";

/// Each part of [`NOTICES`]: its title, then the byte range of its text
const NOTICE_PART_RANGES: &[(&str, usize, usize)] =
    include!(concat!(env!("OUT_DIR"), "/notice_parts.rs"));

/// A part of [`NOTICES`]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoticePart {
    /// The title on the part's banner
    pub title: &'static str,
    /// The part's text, without the blank lines around it
    pub text: &'static str,
}

/// The parts of [`NOTICES`], in order
pub fn notice_parts() -> Vec<NoticePart> {
    (NOTICE_PART_RANGES.iter())
        .map(|&(title, start, end)| NoticePart {
            title,
            text: &NOTICES[start..end],
        })
        .collect()
}

/// The path in `line` when `line` heads a file the notices quote, as
/// `--- <path> ---`
pub fn quoted_file(line: &str) -> Option<&str> {
    line.strip_prefix("--- ")?.strip_suffix(" ---")
}

/// The path of the bundle's `remuxkit-ffmpeg-tool`. It is a C program that
/// runs a `LinkedTool` on its selector. Test binaries have libtest's
/// `main`, so they cannot start themselves as a tool
pub const TEST_HELPER: &str = env!("REMUXKIT_FFMPEG_TEST_HELPER");

/// A tool a binary runs by starting itself again with the tool's selector
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkedTool {
    Ffmpeg,
    Ffprobe,
}

impl LinkedTool {
    /// The first argument that makes a binary run this tool
    pub const fn selector(self) -> &'static str {
        match self {
            LinkedTool::Ffmpeg => "--run-ffmpeg",
            LinkedTool::Ffprobe => "--run-ffprobe",
        }
    }

    fn selected_by(argument: &OsStr) -> Option<LinkedTool> {
        [LinkedTool::Ffmpeg, LinkedTool::Ffprobe]
            .into_iter()
            .find(|tool| argument == tool.selector())
    }

    /// The tool's value in `run_tool.h`
    fn c_value(self) -> c_int {
        match self {
            LinkedTool::Ffmpeg => 1,
            LinkedTool::Ffprobe => 2,
        }
    }
}

unsafe extern "C" {
    /// Defined in the bundle's `run_tool.c`. The process exits with the
    /// tool's exit code
    fn remuxkit_run_tool(tool: c_int, argc: c_int, argv: *mut *mut c_char) -> !;

    /// Defined in the bundle's `run_tool.c`
    fn remuxkit_prepare_process();
}

/// Sets up a remuxkit child that runs its own code, as
/// `remuxkit_run_tool` sets up a tool. On Windows a crash shows no dialog
/// and writes no report. On Windows the child counts as input-idle, so no
/// busy cursor shows. On Windows a child without standard handles takes
/// its parent's console. On other systems a write to a closed pipe ends the
/// process
// `#[inline]` compiles the body only into the crates that call it. A test
// binary that never calls it then links no ffmpeg
#[inline]
pub fn prepare_process() {
    // SAFETY: the function takes nothing and only sets process-wide modes
    unsafe { remuxkit_prepare_process() }
}

/// Runs a linked tool when the first argument is its selector. The tool
/// gets the arguments after the selector. The process exits with the
/// tool's exit code. Without a selector the call returns.
///
/// Call it at the top of `main`, not from a static constructor. A tool
/// needs every static initialiser to have run, x265's among them. The
/// tool's exit does not flush Rust's stdout
// `#[inline]` compiles the body only into the crates that call it. Debug
// builds share generic code between crates, such as `Vec`'s drop. A test
// binary that takes such code from this crate's own object would link all
// of ffmpeg
#[inline]
pub fn run_tool_if_selected() {
    let mut arguments = std::env::args_os();
    let program = arguments.next().unwrap_or_default();
    let Some(tool) = arguments
        .next()
        .as_deref()
        .and_then(LinkedTool::selected_by)
    else {
        return;
    };

    let c_arguments: Vec<CString> = std::iter::once(program)
        .chain(arguments)
        .map(c_argument)
        .collect();
    let argc = c_int::try_from(c_arguments.len()).expect("the argument count fits a C int");
    let mut argv: Vec<*mut c_char> = c_arguments
        .iter()
        .map(|argument| argument.as_ptr().cast_mut())
        .collect();
    argv.push(std::ptr::null_mut());
    // SAFETY: `argv` holds `argc` pointers into `c_arguments` and a null.
    // `remuxkit_run_tool` never returns, so `c_arguments` outlives every use
    unsafe { remuxkit_run_tool(tool.c_value(), argc, argv.as_mut_ptr()) }
}

/// fftools take UTF-8 on Windows. An unpaired surrogate becomes U+FFFD, as
/// in ffmpeg's own conversion
#[cfg(windows)]
fn c_argument(argument: OsString) -> CString {
    CString::new(argument.to_string_lossy().into_owned()).expect("an argument holds no NUL")
}

#[cfg(unix)]
fn c_argument(argument: OsString) -> CString {
    use std::os::unix::ffi::OsStringExt as _;

    CString::new(argument.into_vec()).expect("an argument holds no NUL")
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn test_helper_runs_the_pinned_ffprobe() {
        let output = Command::new(TEST_HELPER)
            .args([LinkedTool::Ffprobe.selector(), "-version"])
            .output()
            .expect("the bundle has its helper");

        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = format!("ffprobe version {FFMPEG_VERSION} ");
        assert!(stdout.starts_with(&expected), "{stdout}");
    }

    #[test]
    fn library_versions_start_with_the_linked_ffmpeg() {
        assert_eq!(LIBRARY_VERSIONS[0], ("ffmpeg", FFMPEG_VERSION));
        for (name, version) in LIBRARY_VERSIONS {
            let numbers = version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
            assert!(numbers, "{name} {version}");
        }
    }

    /// The crates' part is there only after ci/notices/crates.sh has run
    #[test]
    fn notices_hold_every_part_but_the_crates() {
        let parts = [
            "GNU GENERAL PUBLIC LICENSE",
            "--- x265/COPYING ---",
            "--- ffmpeg/MODIFIED.txt ---",
            "--- permissive-notices.txt ---",
            "--- crates/remuxkit/fonts/OFL.txt ---",
            "Cantarell",
            "Lucide Icons and Contributors",
        ];
        for part in parts {
            assert!(NOTICES.contains(part), "the notices lack {part}");
        }
    }

    #[test]
    fn notices_part_at_each_banner() {
        let parts = notice_parts();
        let titles: Vec<&str> = parts.iter().map(|part| part.title).collect();
        assert_eq!(
            titles,
            [
                "The GNU General Public License, version 3",
                "ffmpeg and the libraries it links",
                "Rust crates",
                "Fonts",
            ]
        );

        let gpl = parts[0].text.trim_start();
        assert!(
            gpl.starts_with("GNU GENERAL PUBLIC LICENSE"),
            "{:?}",
            gpl.lines().next()
        );
        for part in &parts {
            let trimmed = !part.text.starts_with('\n') && !part.text.ends_with('\n');
            assert!(trimmed, "{}", part.title);
        }
    }
}
