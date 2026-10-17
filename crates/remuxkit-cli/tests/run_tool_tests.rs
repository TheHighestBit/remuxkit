use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use remuxkit_ffmpeg::LinkedTool;

const CLI: &str = env!("CARGO_BIN_EXE_remuxkit-cli");

fn tool_command(tool: LinkedTool) -> Command {
    let mut command = Command::new(CLI);
    command.arg(tool.selector()).stdin(Stdio::null());
    command
}

/// Writes a one-second test pattern to `path` with ffmpeg's native MPEG-4
/// encoder
fn write_clip(path: &Path) {
    let output = tool_command(LinkedTool::Ffmpeg)
        .args([
            "-hide_banner",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24",
        ])
        .args(["-t", "1", "-c:v", "mpeg4"])
        .arg(path)
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
}

#[test]
fn ffprobe_json_of_a_non_ascii_path_arrives_whole() {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("über 中文.mkv");
    write_clip(&clip);
    // Rust looks the name up without ffmpeg, so a name that ffmpeg mangled
    // would be missing
    assert!(clip.exists());

    let output = tool_command(LinkedTool::Ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(&clip)
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["format"]["filename"], clip.to_str().unwrap());
    assert_eq!(json["streams"][0]["codec_name"], "mpeg4");
}

#[test]
fn ffmpeg_exit_code_passes_through() {
    let output = tool_command(LinkedTool::Ffmpeg)
        .args(["-v", "quiet", "-i", "missing.mkv"])
        .output()
        .unwrap();

    // AVERROR(ENOENT). POSIX keeps the low 8 bits
    let expected = if cfg!(windows) { -2 } else { 254 };
    assert_eq!(output.status.code(), Some(expected));
}

#[test]
fn selector_counts_only_as_the_first_argument() {
    let output = Command::new(CLI)
        .args(["probe", LinkedTool::Ffprobe.selector(), "-version"])
        .output()
        .unwrap();

    // clap refuses the selector as an unexpected argument, with exit code 2
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(LinkedTool::Ffprobe.selector()), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("ffprobe version"));
}

#[test]
fn kill_ends_a_running_ffmpeg() {
    let mut child = tool_command(LinkedTool::Ffmpeg)
        .args(["-nostdin", "-re", "-f", "lavfi", "-i", "testsrc2"])
        .args(["-progress", "pipe:1", "-f", "null", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first_line = String::new();
    // Read before asserting, so a failed read still kills the endless child
    let read = BufReader::new(child.stdout.take().unwrap()).read_line(&mut first_line);

    child.kill().unwrap();

    let status = child.wait().unwrap();
    read.unwrap();
    assert!(!first_line.is_empty(), "ffmpeg wrote no progress");
    assert!(!status.success());
}

/// Threads that ffmpeg, x265 and SVT-AV1 start take the executable's stack
/// reserve. `run_tool.c` asks the linker for 2 MiB
#[cfg(windows)]
#[test]
fn stack_reserve_is_2_mib() {
    use object::read::pe::{ImageNtHeaders as _, ImageOptionalHeader as _, PeFile64};

    let image = std::fs::read(CLI).unwrap();
    let pe = PeFile64::parse(&*image).unwrap();

    let reserve = pe.nt_headers().optional_header().size_of_stack_reserve();
    assert_eq!(reserve, 2 * 1024 * 1024);
}
