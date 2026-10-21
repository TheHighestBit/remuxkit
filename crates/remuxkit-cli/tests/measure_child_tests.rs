use std::ffi::OsString;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::thread;

use remuxkit_core::measure_child::SELECTOR;
use remuxkit_core::testing::dev_tool;
use remuxkit_ffmpeg::LinkedTool;

const CLI: &str = env!("CARGO_BIN_EXE_remuxkit-cli");

/// Two seconds of a test pattern as a bare 10-bit HEVC stream, encoded by
/// the CLI's ffmpeg
fn bare_stream() -> Vec<u8> {
    let output = Command::new(CLI)
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-v", "error", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=128x72:rate=24", "-frames:v", "48"])
        .args(["-pix_fmt", "yuv420p10le", "-c:v", "libx265"])
        .args(["-x265-params", "log-level=error", "-f", "hevc", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    output.stdout
}

/// The spec of a measurement of a bare stream on the CPU, in `protocol`
fn spec(protocol: u32) -> String {
    let picture = r#"{"full_range":false,"siting":"TopLeft"}"#;
    format!(
        r#"{{"protocol":{protocol},"name":"video #0","container":"raw","filters":[],"picture":{picture},"hardware":null,"decode_on":"Cpu","share_gpu":false}}"#
    )
}

/// Runs a measuring child of `spec` that reads `input` on its stdin.
/// Returns its events and its exit code
fn run_child(spec: &str, input: Vec<u8>) -> (Vec<serde_json::Value>, Option<i32>) {
    let mut child = Command::new(CLI)
        .args([SELECTOR, spec])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // a child that refuses its spec reads none of its input
    let feeder = thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    let events = (stdout.lines())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("no event: {line}")))
        .collect();
    (events, output.status.code())
}

#[test]
fn a_measuring_child_measures_the_stream_on_its_stdin() {
    let (events, code) = run_child(&spec(1), bare_stream());

    assert_eq!(code, Some(0), "{events:?}");
    let decoder = (events.iter()).find_map(|event| event["decoder"].as_str());
    assert_eq!(decoder, Some("CPU"), "{events:?}");
    let measuring = (events.iter()).find_map(|event| event["measuring_device"]["name"].as_str());
    assert_eq!(measuring, Some("CPU"), "{events:?}");
    let ended = &events.last().unwrap()["ended"];
    assert_eq!(ended["frames"], 48, "{events:?}");
    assert!(!ended["scenes"].as_array().unwrap().is_empty());
}

#[test]
fn a_measuring_child_refuses_a_spec_of_another_protocol() {
    let (events, code) = run_child(&spec(0), bare_stream());

    assert_eq!(code, Some(1));
    let refusal = events[0]["failed"]["refused"].as_str().unwrap();
    assert!(refusal.contains("Restart remuxkit"), "{refusal}");
}

/// The CLI options that name the repository's own tools. `None` when one is
/// missing
fn dev_tool_options() -> Option<Vec<OsString>> {
    let mut options = Vec::new();
    for name in ["mkvmerge", "mkvextract", "mkvpropedit", "mediainfo"] {
        options.push(format!("--{name}").into());
        options.push(dev_tool(name)?.into_os_string());
    }

    Some(options)
}

#[test]
fn an_extraction_measures_in_a_measuring_child() {
    let Some(tools) = dev_tool_options() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    // PQ in BT.2020, which the measurement takes
    let x265 = "log-level=error:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc";
    let encoded = Command::new(CLI)
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-v", "error", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=128x72:rate=24", "-frames:v", "48"])
        .args([
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            x265,
        ])
        .arg(&source)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(encoded.status.success(), "{encoded:?}");
    let json = dir.path().join("out.json");
    let mut written = OsString::from("0:");
    written.push(&json);

    let extracted = Command::new(CLI)
        .arg("extract")
        .args(&tools)
        .arg(&source)
        .args(["--measure-hdr10plus", "0", "--extract-hdr10plus"])
        .arg(written)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(extracted.status.success(), "{extracted:?}");
    let measured: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
    assert_eq!(measured["SceneInfo"].as_array().unwrap().len(), 48);
}

/// The validation messages the test mutes. None of them comes from
/// remuxkit's code. ffmpeg's come with ffmpeg's own device too. naga's come
/// with any Vulkan device
const UPSTREAM_MESSAGES: [&str; 4] = [
    // ffmpeg gives decoded images usages and flags that the driver lists for
    // no video format
    "VUID-VkImageCreateInfo-pNext-06811",
    // ffmpeg leaves the DPB usage out of its views of reference pictures
    // TODO: unmute it once the bundle's ffmpeg is 9.0, which fixes it
    "VUID-VkVideoBeginCodingInfoKHR-slotIndex-07245",
    // ffmpeg keeps each reference picture in an image of its own. NVIDIA's
    // driver supports no separate reference images
    "VUID-VkVideoBeginCodingInfoKHR-flags-07244",
    // naga 27 writes relaxed atomics with storage class semantics
    // TODO: unmute it once iced moves to wgpu 28, whose naga writes none
    "VUID-StandaloneSpirv-MemorySemantics-10871",
];

/// The extraction's measurement on a GPU that decodes HEVC on Vulkan and
/// measures, run under Vulkan's validation layer with its synchronization
/// checks. The decoder and the GPU kernel share the GPU's device there. The
/// layer must report nothing but `UPSTREAM_MESSAGES`. It needs the Vulkan
/// SDK's layer, and a discrete GPU that decodes on Vulkan. Run it by name
/// with `--ignored`
#[test]
#[ignore = "needs the Vulkan SDK's validation layer"]
fn the_shared_gpu_passes_vulkans_validation() {
    let tools = dev_tool_options().expect("the repository's tools are at hand");
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    // PQ in BT.2020, larger than the smallest picture a hardware decoder
    // takes. The decoder has fewer images than the frames, so it waits on
    // the copies before it writes an image again
    let x265 = "log-level=error:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc";
    let encoded = Command::new(CLI)
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-v", "error", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=384x216:rate=24", "-frames:v", "96"])
        .args([
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            x265,
        ])
        .arg(&source)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(encoded.status.success(), "{encoded:?}");
    let json = dir.path().join("out.json");
    let mut written = OsString::from("0:");
    written.push(&json);
    let report = dir.path().join("validation.txt");

    let extracted = Command::new(CLI)
        .arg("extract")
        .args(&tools)
        .arg(&source)
        .args(["--measure-hdr10plus", "0", "--extract-hdr10plus"])
        .arg(written)
        .env("VK_INSTANCE_LAYERS", "VK_LAYER_KHRONOS_validation")
        .env("VK_KHRONOS_VALIDATION_VALIDATE_SYNC", "true")
        .env("VK_KHRONOS_VALIDATION_REPORT_FLAGS", "error,warn")
        .env(
            "VK_KHRONOS_VALIDATION_DEBUG_ACTION",
            "VK_DBG_LAYER_ACTION_LOG_MSG",
        )
        .env("VK_KHRONOS_VALIDATION_LOG_FILENAME", &report)
        .env(
            "VK_KHRONOS_VALIDATION_MESSAGE_ID_FILTER",
            UPSTREAM_MESSAGES.join(","),
        )
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(extracted.status.success(), "{extracted:?}");
    let shown = String::from_utf8_lossy(&extracted.stdout);
    let decoding = (shown.lines())
        .find_map(|line| line.trim().strip_prefix("decoding: "))
        .unwrap_or_default();
    assert!(
        decoding.ends_with("(Vulkan)"),
        "the GPU does not decode on Vulkan: {shown}"
    );
    let measuring = (shown.lines())
        .filter_map(|line| line.trim().strip_prefix("measuring: "))
        .next_back()
        .unwrap_or_default();
    assert!(
        !measuring.is_empty() && !measuring.starts_with("CPU"),
        "the GPU does not measure: {shown}"
    );
    // a rerun's child would write a report of its own, without sharing
    let warned = String::from_utf8_lossy(&extracted.stderr);
    assert!(
        !shown.contains("ran again") && !warned.contains("ran again"),
        "the measurement ran again: {shown}{warned}"
    );
    // the layer opens its report as it loads. Ubuntu 24.04's layer, 1.3.275,
    // loads but ignores the VK_KHRONOS_VALIDATION_* variables
    let found = std::fs::read_to_string(&report)
        .expect("the validation layer loaded, and read the VK_KHRONOS_VALIDATION_* variables");
    assert!(found.trim().is_empty(), "{found}");
}
