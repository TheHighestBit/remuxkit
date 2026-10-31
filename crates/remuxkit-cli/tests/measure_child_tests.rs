use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use remuxkit_core::measure_child::SELECTOR;
use remuxkit_core::testing::{
    self, AV1_PATTERN_FRAMES, PQ_COLOUR, SVT_STATIC_HDR10_PARAMS, dev_tool,
    encode_av1_test_pattern, lossless_hevc_twin, run_mkvmerge, run_tool,
};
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
        r#"{{"protocol":{protocol},"name":"video #0","container":"raw","codec":"hevc","filters":[],"picture":{picture},"hardware":null,"decode_on":"Cpu","share_gpu":false}}"#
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
    let (events, code) = run_child(&spec(2), bare_stream());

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

/// Runs the linked ffmpeg with `args`, with errors alone in its log.
/// Panics unless it succeeds
fn run_ffmpeg(args: &[&str]) {
    run_tool(
        &testing::ffmpeg(),
        &[&["-v", "error", "-y"][..], args].concat(),
    );
}

/// `path` as an argument of the CLI's
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `0:` and `path`, as the CLI names a file of track 0
fn of_track_0(path: &Path) -> String {
    format!("0:{}", path.display())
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
    let pattern = ["-f", "lavfi", "-i", "testsrc2=size=128x72:rate=24"];
    let encoder = [
        "-pix_fmt",
        "yuv420p10le",
        "-c:v",
        "libx265",
        "-x265-params",
        x265,
    ];
    let written = ["-frames:v", "48", &text(&source)];
    run_ffmpeg(&[&pattern[..], &encoder, &written].concat());
    let json = dir.path().join("out.json");

    let extracted = Command::new(CLI)
        .arg("extract")
        .args(&tools)
        .arg(&source)
        .args(["--measure-hdr10plus", "0", "--extract-hdr10plus"])
        .arg(of_track_0(&json))
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(extracted.status.success(), "{extracted:?}");
    let measured: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
    assert_eq!(measured["SceneInfo"].as_array().unwrap().len(), 48);
}

/// An AV1 track and its HEVC twin, each in a file of its own
struct Av1Sources {
    /// `encode_av1_test_pattern`'s encode with `SVT_STATIC_HDR10_PARAMS`, in
    /// Matroska. Its GOPs hide frames and show them later
    matroska: PathBuf,
    /// The same units in IVF, as ffmpeg copies them
    ivf: PathBuf,
    /// The `lossless_hevc_twin` of the AV1 track
    hevc_twin: PathBuf,
}

impl Av1Sources {
    /// Writes `av1.mkv`, `av1.ivf` and `twin.mkv` into `dir`
    fn write(dir: &Path) -> Av1Sources {
        let sources = Av1Sources {
            matroska: dir.join("av1.mkv"),
            ivf: dir.join("av1.ivf"),
            hevc_twin: dir.join("twin.mkv"),
        };
        let ffmpeg = testing::ffmpeg();
        let static_values = Some(SVT_STATIC_HDR10_PARAMS);
        encode_av1_test_pattern(&ffmpeg, &sources.matroska, "matroska", static_values);
        let (matroska, ivf) = (text(&sources.matroska), text(&sources.ivf));
        run_ffmpeg(&["-i", &matroska, "-c", "copy", &ivf]);
        lossless_hevc_twin(&ffmpeg, &sources.matroska, &sources.hevc_twin);

        sources
    }
}

/// Runs the CLI with `args`, then the repository's tools in `tools`, and
/// `--decode-on cpu`. Panics unless it succeeds. A job whose output
/// diverges from its spec fails it
fn run_cli(args: &[&str], tools: &[OsString]) {
    let output = Command::new(CLI)
        .args(args)
        .args(tools)
        .args(["--decode-on", "cpu"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// The HDR10+ JSON that `extract` writes to `json` of the video of
/// `input`, measured from its picture when `measured` is set
fn extracted_hdr10plus(
    input: &Path,
    measured: bool,
    json: &Path,
    tools: &[OsString],
) -> serde_json::Value {
    let measure: &[&str] = match measured {
        true => &["--measure-hdr10plus", "0"],
        false => &[],
    };
    let (input, json_of_track_0) = (text(input), of_track_0(json));
    let extracted = ["--extract-hdr10plus", &json_of_track_0];
    run_cli(
        &[&["extract", &input][..], measure, &extracted].concat(),
        tools,
    );

    serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap()
}

/// The RPU file that `extract` writes to `rpus` of the video of `input`,
/// generated from its measured HDR10+ when `generated` is set
fn extracted_rpus(input: &Path, generated: bool, rpus: &Path, tools: &[OsString]) -> Vec<u8> {
    let generate: &[&str] = match generated {
        true => &["--dv-generate-measured", "0"],
        false => &[],
    };
    let (input, rpus_of_track_0) = (text(input), of_track_0(rpus));
    let extracted = ["--extract-rpu", &rpus_of_track_0];
    run_cli(
        &[&["extract", &input][..], generate, &extracted].concat(),
        tools,
    );

    std::fs::read(rpus).unwrap()
}

/// How many frames a video has, and how many of them carry each kind of
/// dynamic metadata
struct FramesWithMetadata {
    frames: usize,
    hdr10plus: usize,
    dolby_vision: usize,
}

/// The frames of the video of `file`, as the CLI's ffprobe decodes them
/// with `decoder`
fn frames_with_metadata(file: &Path, decoder: &str) -> FramesWithMetadata {
    let output = Command::new(CLI)
        .arg(LinkedTool::Ffprobe.selector())
        .args(["-v", "error", "-c:v", decoder, "-select_streams", "v:0"])
        .args(["-show_frames", "-of", "json"])
        .arg(file)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let shown: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let frames = shown["frames"].as_array().unwrap();
    let carrying = |side_data_type: &str| {
        let carries = |frame: &&serde_json::Value| {
            let side_data = frame["side_data_list"].as_array();
            (side_data.into_iter().flatten()).any(|entry| entry["side_data_type"] == side_data_type)
        };
        frames.iter().filter(carries).count()
    };

    FramesWithMetadata {
        frames: frames.len(),
        hdr10plus: carrying("HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"),
        dolby_vision: carrying("Dolby Vision Metadata"),
    }
}

/// The file header of the IVF file `file`, and its frames' times
fn ivf_header_and_times(file: &Path) -> (Vec<u8>, Vec<u64>) {
    let bytes = std::fs::read(file).unwrap();
    let mut times = Vec::new();
    let mut at = 32;
    while at < bytes.len() {
        let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        times.push(u64::from_le_bytes(
            bytes[at + 4..at + 12].try_into().unwrap(),
        ));
        at += 12 + size;
    }

    (bytes[..32].to_vec(), times)
}

/// The AV1 source's video beside a FLAC tone, in `with-tone.mkv` in `dir`
fn with_tone(sources: &Av1Sources, dir: &Path, mkvmerge: &Path) -> PathBuf {
    let muxed = dir.join("with-tone.mkv");
    let (tone, muxed_text) = (text(&dir.join("tone.flac")), text(&muxed));
    let sine = "sine=frequency=440:duration=2";
    run_ffmpeg(&["-f", "lavfi", "-i", sine, "-c:a", "flac", &tone]);
    let video = text(&sources.matroska);
    run_mkvmerge(mkvmerge, &["-q", "-o", &muxed_text, &video, &tone]);

    muxed
}

/// A route of a job that writes the AV1 source's video
struct Route<'a> {
    /// The name of the route's case
    case: &'static str,
    input: &'a Path,
    /// The route's own CLI options
    options: &'static [&'static str],
    /// ffprobe's decoder of the route's output
    decoder: &'static str,
}

/// The routes of a job that keeps the AV1 source's video in Matroska: the
/// copy, mkvmerge's route beside a synced tone, an encode to HEVC and one
/// to AV1
fn matroska_routes<'a>(sources: &'a Av1Sources, with_tone: &'a Path) -> [Route<'a>; 4] {
    let route = |case, input, options, decoder| Route {
        case,
        input,
        options,
        decoder,
    };

    [
        route("copy", &sources.matroska, &[], "libdav1d"),
        route("synced", with_tone, &["--sync", "1:100"], "libdav1d"),
        route(
            "hevc",
            &sources.matroska,
            &["--encode", "0:hevc,30,ultrafast"],
            "hevc",
        ),
        route(
            "av1",
            &sources.matroska,
            &["--encode", "0:av1,50,12"],
            "libdav1d",
        ),
    ]
}

/// Runs the CLI with `asked`, the CLI options of a measurement, on each
/// route of the AV1 source's video. `remux` runs each of `matroska_routes`
/// into `into-{case}.mkv` in `dir`. `extract` changes a copy of the IVF
/// file in `dir/ivf`. The changed file keeps the header and the frames'
/// times. `check` gets each route's case, its output and the decoder of
/// its frames
fn run_each_route(
    sources: &Av1Sources,
    dir: &Path,
    asked: &[&str],
    tools: &[OsString],
    check: &mut dyn FnMut(&str, &Path, &str),
) {
    let mkvmerge = dev_tool("mkvmerge").expect("the repository's tools are at hand");
    let with_tone = with_tone(sources, dir, &mkvmerge);
    for route in matroska_routes(sources, &with_tone) {
        let output = dir.join(format!("into-{}.mkv", route.case));
        let (input, written) = (text(route.input), text(&output));
        let remux = ["remux", &input, "-o", &written];
        run_cli(&[&remux[..], asked, route.options].concat(), tools);

        check(route.case, &output, route.decoder);
    }

    // `extract` writes a change of `in.ivf` into `in.0.ivf`
    let ivf_dir = dir.join("ivf");
    std::fs::create_dir(&ivf_dir).unwrap();
    let (input, output) = (ivf_dir.join("in.ivf"), ivf_dir.join("in.0.ivf"));
    std::fs::copy(&sources.ivf, &input).unwrap();
    run_cli(&[&["extract", &text(&input)][..], asked].concat(), tools);
    assert_eq!(ivf_header_and_times(&output), ivf_header_and_times(&input));

    check("ivf", &output, "libdav1d");
}

/// The synthetic AV1 track's GOPs hide frames and show them later. The CLI
/// measures it out of Matroska and out of IVF to the HDR10+ JSON of its
/// HEVC twin, the same frames coded without loss. It measures it into the
/// copy, mkvmerge's route, an encode to HEVC and one to AV1, and into IVF.
/// Each job verifies clean. Each output's frames carry the measured HDR10+,
/// which reads back as the JSON measured alone
#[test]
fn a_measurement_of_an_av1_track_goes_into_each_route() {
    let Some(tools) = dev_tool_options() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let sources = Av1Sources::write(dir.path());
    let measured = extracted_hdr10plus(&sources.matroska, true, &at("measured.json"), &tools);
    let scenes = measured["SceneInfo"].as_array().unwrap();
    assert_eq!(scenes.len(), AV1_PATTERN_FRAMES);
    let of_ivf = extracted_hdr10plus(&sources.ivf, true, &at("ivf-measured.json"), &tools);
    assert!(of_ivf == measured, "the IVF file measures otherwise");
    let twin = extracted_hdr10plus(&sources.hevc_twin, true, &at("twin.json"), &tools);
    assert!(twin == measured, "the HEVC twin measures otherwise");

    let asked = ["--measure-hdr10plus", "0"];
    run_each_route(
        &sources,
        dir.path(),
        &asked,
        &tools,
        &mut |case, output, decoder| {
            let read_back =
                extracted_hdr10plus(output, false, &at(&format!("{case}.json")), &tools);
            assert!(
                read_back == measured,
                "{case}: the HDR10+ read back differs"
            );
            let shown = frames_with_metadata(output, decoder);
            assert_eq!(shown.frames, AV1_PATTERN_FRAMES, "{case}");
            assert_eq!(shown.hdr10plus, AV1_PATTERN_FRAMES, "{case}");
        },
    );
}

/// The CLI generates RPUs from a measurement of the synthetic AV1 track
/// into the copy, mkvmerge's route, an encode to HEVC and one to AV1, and
/// into IVF. Each job verifies clean, which checks the record and the RPUs'
/// profile. Each output's frames carry an RPU, and its RPUs read back as
/// those generated from the HEVC twin
#[test]
fn rpus_generated_from_a_measurement_of_an_av1_track_go_into_each_route() {
    let Some(tools) = dev_tool_options() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let sources = Av1Sources::write(dir.path());
    let twin = extracted_rpus(&sources.hevc_twin, true, &at("twin.rpu.bin"), &tools);

    let asked = ["--dv-generate-measured", "0"];
    run_each_route(
        &sources,
        dir.path(),
        &asked,
        &tools,
        &mut |case, output, decoder| {
            let read_back = extracted_rpus(output, false, &at(&format!("{case}.rpu.bin")), &tools);
            assert!(read_back == twin, "{case}: the RPUs read back differ");
            let shown = frames_with_metadata(output, decoder);
            assert_eq!(shown.frames, AV1_PATTERN_FRAMES, "{case}");
            assert_eq!(shown.dolby_vision, AV1_PATTERN_FRAMES, "{case}");
        },
    );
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

/// The extraction's measurement of an HEVC track and of an AV1 track on a
/// GPU that decodes both on Vulkan and measures, run under Vulkan's
/// validation layer with its synchronization checks. The decoder and the
/// GPU kernel share the GPU's device there. The layer must report nothing
/// but `UPSTREAM_MESSAGES`, and for the AV1 track at most the one false
/// report of `is_av1_first_reference_barrier`. It needs the Vulkan SDK's
/// layer, and a discrete GPU that decodes both on Vulkan. Run it by name
/// with `--ignored`
#[test]
#[ignore = "needs the Vulkan SDK's validation layer"]
fn the_shared_gpu_passes_vulkans_validation() {
    let tools = dev_tool_options().expect("the repository's tools are at hand");
    let dir = tempfile::tempdir().unwrap();
    // PQ in BT.2020, larger than the smallest picture a hardware decoder
    // takes. The decoder has fewer images than the frames, so it waits on
    // the copies before it writes an image again
    let pattern = format!("testsrc2=size=384x216:rate=24,format=yuv420p10le,{PQ_COLOUR}");
    let picture = ["-f", "lavfi", "-i", &pattern, "-frames:v", "96"];
    let hevc = ["-c:v", "libx265", "-x265-params", "log-level=error"];
    let av1 = ["-c:v", "libsvtav1", "-preset", "12"];
    let av1_allowed: fn(&str) -> bool = is_av1_first_reference_barrier;
    for (codec, encoder, allowed) in [("hevc", hevc, None), ("av1", av1, Some(av1_allowed))] {
        let source = dir.path().join(format!("{codec}.mkv"));
        let written = source.to_string_lossy();
        run_ffmpeg(&[&picture[..], &encoder, &[&written]].concat());

        assert_measures_under_vulkans_validation(&source, dir.path(), codec, allowed, &tools);
    }
}

/// Asserts that the extraction's measurement of `source` decodes on Vulkan
/// and measures on the GPU, under Vulkan's validation layer. The layer
/// reports nothing but `UPSTREAM_MESSAGES`, and at most one report that
/// `allowed` takes. Its files go into `dir`, named after `case`
fn assert_measures_under_vulkans_validation(
    source: &Path,
    dir: &Path,
    case: &str,
    allowed: Option<fn(&str) -> bool>,
    tools: &[OsString],
) {
    let json = dir.join(format!("{case}.json"));
    let report = dir.join(format!("{case}-validation.txt"));

    let extracted = Command::new(CLI)
        .arg("extract")
        .args(tools)
        .arg(source)
        .args(["--measure-hdr10plus", "0", "--extract-hdr10plus"])
        .arg(of_track_0(&json))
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

    assert!(extracted.status.success(), "{case}: {extracted:?}");
    let shown = String::from_utf8_lossy(&extracted.stdout);
    let decoding = (shown.lines())
        .find_map(|line| line.trim().strip_prefix("decoding: "))
        .unwrap_or_default();
    assert!(
        decoding.ends_with("(Vulkan)"),
        "{case}: the GPU does not decode on Vulkan: {shown}"
    );
    let measuring = (shown.lines())
        .filter_map(|line| line.trim().strip_prefix("measuring: "))
        .next_back()
        .unwrap_or_default();
    assert!(
        !measuring.is_empty() && !measuring.starts_with("CPU"),
        "{case}: the GPU does not measure: {shown}"
    );
    // a rerun's child would write a report of its own, without sharing
    let warned = String::from_utf8_lossy(&extracted.stderr);
    assert!(
        !shown.contains("ran again") && !warned.contains("ran again"),
        "{case}: the measurement ran again: {shown}{warned}"
    );
    // the layer opens its report as it loads. Ubuntu 24.04's layer, 1.3.275,
    // loads but ignores the VK_KHRONOS_VALIDATION_* variables
    let found = std::fs::read_to_string(&report)
        .expect("the validation layer loaded, and read the VK_KHRONOS_VALIDATION_* variables");
    let reports = validation_reports(&found);
    let is_allowed = |report: &&String| allowed.is_some_and(|allowed| allowed(report));
    let (excused, reported): (Vec<&String>, Vec<&String>) = reports.iter().partition(is_allowed);
    assert!(excused.len() <= 1, "{case}: {excused:#?}");
    assert!(reported.is_empty(), "{case}: {reported:#?}");
}

/// The reports of the validation layer's log `log`. Each starts on a line
/// that starts with `Validation `, an error or a warning
fn validation_reports(log: &str) -> Vec<String> {
    let mut reports: Vec<String> = Vec::new();
    for line in log.lines() {
        match reports.last_mut() {
            Some(report) if !line.starts_with("Validation ") => {
                report.push('\n');
                report.push_str(line);
            }
            _ if line.trim().is_empty() => {}
            _ => reports.push(line.to_owned()),
        }
    }

    reports
}

/// Whether `message` is the one false report of the layer that an AV1
/// track's measurement draws. The child copies the first frame before the
/// decoder decodes on. The copy on wgpu's queue waits on the decode's
/// timeline semaphore, then signals it. The next decode waits on that
/// signal. Its barrier then takes the image back as a reference. The layer
/// does not follow the semaphore from the decode through the copy's queue
/// back to the next decode. ffmpeg's HEVC decoder has decoded on before it
/// hands out the first frame
fn is_av1_first_reference_barrier(message: &str) -> bool {
    message.contains("SYNC-HAZARD-WRITE-AFTER-WRITE")
        && message.contains("vkCmdPipelineBarrier2")
        && message.contains("previously written by vkCmdDecodeVideoKHR")
        && message.contains("srcAccessMask = VkAccessFlags2(0)")
        && message.contains("dstAccessMask = VK_ACCESS_2_VIDEO_DECODE_READ_BIT_KHR")
}
