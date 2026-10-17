use std::process::{Command, Stdio};

use remuxkit_ffmpeg::{FFMPEG_VERSION, LinkedTool};

/// Only `main` can dispatch, so a tool's output proves that the GUI
/// dispatches before iced starts
#[test]
fn gui_binary_runs_ffprobe() {
    let output = Command::new(env!("CARGO_BIN_EXE_remuxkit"))
        .args([LinkedTool::Ffprobe.selector(), "-version"])
        .stdin(Stdio::null())
        .output()
        .expect("the GUI starts");

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("ffprobe version {FFMPEG_VERSION} ");
    assert!(stdout.starts_with(&expected), "{stdout}");
}
