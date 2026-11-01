use std::path::Path;

use crate::probe;
use crate::testing::{self, dev_tool, run_tool};

/// Writes `name` into `dir` with ffmpeg: `source` through `output`
fn written(dir: &Path, name: &str, source: &[&str], output: &[&str]) -> String {
    let path = dir.join(name).to_string_lossy().into_owned();
    let args = [
        &["-v", "error", "-y", "-f", "lavfi", "-i"][..],
        source,
        output,
        &[&path],
    ];
    run_tool(&testing::ffmpeg(), &args.concat());

    path
}

/// A DTS-HD file: the core of `dts`, a bare DTS stream, behind a DTSHDHDR
/// chunk and in a STRMDATA chunk
fn dtshd_of(dts: &str, to: &Path) -> String {
    let core = std::fs::read(dts).unwrap();
    let mut bytes = b"DTSHDHDR".to_vec();
    bytes.extend(8u64.to_be_bytes());
    bytes.extend([0; 8]);
    bytes.extend(b"STRMDATA");
    bytes.extend((core.len() as u64).to_be_bytes());
    bytes.extend(core);
    std::fs::write(to, bytes).unwrap();

    to.to_string_lossy().into_owned()
}

/// Whether mkvmerge recognizes the file at `path` and supports it
fn mkvmerge_reads(mkvmerge: &Path, path: &str) -> bool {
    let output = std::process::Command::new(mkvmerge)
        .args(["-J", path])
        .output()
        .unwrap();
    let identified: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let container = &identified["container"];

    container["recognized"] == true && container["supported"] == true
}

/// Whether the probe takes the file at `path` for one mkvmerge reads
fn probe_says_mkvmerge_reads(path: &str) -> Option<bool> {
    let shown = ["-show_streams", "-show_format", path];
    let args = [&["-v", "error", "-print_format", "json"][..], &shown].concat();
    let (metadata, _) = run_tool(&testing::ffprobe(), &args);
    let info = probe::assemble(metadata.as_bytes(), &[], None, None, &[]).unwrap();

    info.container.mkvmerge_reads
}

#[test]
fn the_formats_mkvmerge_reads_are_the_ones_it_takes() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let sine = ["sine=duration=0.2:sample_rate=48000"];
    let audio: &[(&str, &[&str], bool)] = &[
        ("pcm.wav", &["-c:a", "pcm_s16le"], true),
        ("adpcm.wav", &["-c:a", "adpcm_ms"], false),
        ("aac.latm", &["-c:a", "aac", "-f", "latm"], true),
        ("flac.mka", &["-c:a", "flac"], true),
        ("flac.nut", &["-c:a", "flac"], false),
    ];
    let mut files: Vec<(String, bool)> = (audio.iter())
        .map(|(name, options, read)| (written(dir.path(), name, &sine, options), *read))
        .collect();

    let picture = ["testsrc=size=720x576:rate=25"];
    let dv = ["-frames:v", "2", "-pix_fmt", "yuv420p", "-c:v", "dvvideo"];
    files.push((written(dir.path(), "pal.dv", &picture, &dv), false));
    let dca = ["-c:a", "dca", "-strict", "-2", "-ac", "2"];
    let dts = written(dir.path(), "core.dts", &sine, &dca);
    files.push((dtshd_of(&dts, &dir.path().join("core.dtshd")), true));
    files.push((dts, true));

    for (file, read) in files {
        assert_eq!(mkvmerge_reads(&mkvmerge, &file), read, "mkvmerge on {file}");
        assert_eq!(probe_says_mkvmerge_reads(&file), Some(read), "{file}");
    }
}
