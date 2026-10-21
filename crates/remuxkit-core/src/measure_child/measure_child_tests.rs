use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use super::child::run_child_work;
use super::parent::{
    ChildExit, ChildMeasured, ChildNamed, ChildRoute, ChildStopped, child_spec, finish_child,
    read_events, run_child,
};
use super::protocol::{ChildEvent, ChildFailure, ChildPhase, MeasuredTrack, PROTOCOL, read_spec};
use crate::backends::ffmpeg::hardware_decoder;
use crate::dovi::{Failure, StreamFormat};
use crate::hdr10plus_measure::command_line_measure_tests::measure_on_command_line;
use crate::hdr10plus_measure::{
    ChromaSiting, MeasuredFiles, MeasuredPicture, Measurement, measuring_gpu,
};
use crate::raw_frames::{FeedFailure, PictureCount, feed};
use crate::testing::{
    self, dev_tool, hardware_hevc_source, hevc_source, open_gop_cut_at_cra, run_mkvmerge,
    shared_vulkan_decoder,
};
use crate::tools::DecodeOn;

const NAME: &str = "video #0";

/// The measurement of `input`. Its JSON and L1 files go beside `input`,
/// named after `stem`
fn measurement(input: &Path, format: StreamFormat, stem: &str) -> Measurement {
    let file = |suffix: &str| input.with_file_name(format!("{stem}{suffix}"));

    Measurement {
        input: input.to_owned(),
        format,
        track: None,
        name: NAME.to_owned(),
        filters: Vec::new(),
        size: None,
        picture: MeasuredPicture {
            full_range: false,
            siting: ChromaSiting::TopLeft,
        },
        files: MeasuredFiles {
            json: file(".json"),
            level1: Some(file(".level1.json")),
        },
    }
}

/// Measures `measurement`'s track as a measuring child and its parent do,
/// with the child's work run in this process, on `route`. `named` receives
/// how the job names the decoder and the device that measures
fn measure_through_child(
    measurement: &Measurement,
    route: &ChildRoute<'_>,
    named: &mut dyn FnMut(ChildNamed),
) -> Result<ChildMeasured, ChildStopped> {
    run_through_child(measurement, route, named).0
}

/// `measure_through_child`, with whether the child's decoder and GPU kernel
/// shared the GPU's device
fn run_through_child(
    measurement: &Measurement,
    route: &ChildRoute<'_>,
    named: &mut dyn FnMut(ChildNamed),
) -> (Result<ChildMeasured, ChildStopped>, bool) {
    let track = measurement.decoded_track();
    let mut fed_bytes = Vec::new();
    let fed = feed(&track, &mut fed_bytes, &|_| {});

    let spec = child_spec(measurement, route);
    let mut events = Vec::new();
    let code = run_child_work(&spec, io::Cursor::new(fed_bytes), &mut events);
    let events = read_events(&events[..], named);
    let shared_gpu = events.shared_gpu();
    let exit = ChildExit {
        code: Some(code),
        lines: Vec::new(),
    };

    (finish_child(measurement, fed, events, exit), shared_gpu)
}

/// Asserts that the child's measurement of `input` writes the files and
/// the warnings of `measure_on_command_line`. `decode_on` picks the GPU
/// that measures, or the CPU
fn assert_measures_as_the_command_line(input: &Path, format: StreamFormat, decode_on: &DecodeOn) {
    let piped = measurement(input, format, "piped");
    let gpu = measuring_gpu(None, decode_on);
    let not_cancelled = AtomicBool::new(false);
    let ffmpeg = testing::ffmpeg();
    let measured_piped =
        measure_on_command_line(&piped, &ffmpeg, None, gpu.as_ref(), &|_| {}, &not_cancelled)
            .unwrap_or_else(|_| panic!("the piped measurement of {input:?} fails"));

    let child = measurement(input, format, "child");
    let measured = measure_through_child(
        &child,
        &ChildRoute::first_attempt(None, decode_on),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(measured.warnings, measured_piped.warnings, "{input:?}");
    let level1 = |files: &MeasuredFiles| fs::read(files.level1.as_ref().unwrap()).unwrap();
    // `assert!` keeps a failure from printing both JSONs whole
    assert!(
        fs::read(&child.files.json).unwrap() == fs::read(&piped.files.json).unwrap(),
        "{input:?}: the child's JSON differs from the piped one"
    );
    assert_eq!(level1(&child.files), level1(&piped.files), "{input:?}");
}

#[test]
fn a_child_measures_a_matroska_track_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    // x265 codes 122 by 70 as 128 by 72, with a conformance window
    let input = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &["crop=122:70:2:0"], &["-f", "matroska"], &input);

    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, &DecodeOn::Cpu);
}

#[test]
fn a_child_measures_a_stream_cut_at_a_cra_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cut.hevc");
    open_gop_cut_at_cra(&ffmpeg, &input);

    assert_measures_as_the_command_line(&input, StreamFormat::Raw, &DecodeOn::Cpu);
}

#[test]
fn a_child_takes_the_containers_crop_off_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    hevc_source(&ffmpeg, &[], &["-f", "hevc"], &stream);
    let input = dir.path().join("cropped.mkv");
    let (to, from) = (input.to_str().unwrap(), stream.to_str().unwrap());
    // left, top, right and bottom, odd on every side
    run_mkvmerge(
        &mkvmerge,
        &["--quiet", "--cropping", "0:3,5,1,7", "-o", to, from],
    );

    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, &DecodeOn::Cpu);
}

#[test]
fn a_child_measures_on_the_gpu_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    // the decoder's rows of 122 samples are padded, so the GPU takes
    // strided planes
    let input = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &["crop=122:70:2:0"], &["-f", "matroska"], &input);

    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, &DecodeOn::Default);
}

#[test]
fn a_hardware_decode_in_the_child_measures_as_a_software_one() {
    let ffmpeg = testing::ffmpeg();
    let not_cancelled = AtomicBool::new(false);
    let Some(hardware) = hardware_decoder(&ffmpeg, &DecodeOn::Default, &not_cancelled).unwrap()
    else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hardware_hevc_source(&ffmpeg, &input);
    let software = measurement(&input, StreamFormat::Matroska, "software");
    measure_through_child(
        &software,
        &ChildRoute::first_attempt(None, &DecodeOn::Cpu),
        &mut |_| {},
    )
    .unwrap();

    let on_hardware = measurement(&input, StreamFormat::Matroska, "hardware");
    let mut decoders = Vec::new();
    let mut named = |name| {
        if let ChildNamed::Decoder(decoder) = name {
            decoders.push(decoder);
        }
    };
    let on_cpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Cpu);
    measure_through_child(&on_hardware, &on_cpu, &mut named).unwrap();

    // a GPU that cannot take the stream proves nothing here
    if decoders.contains(&hardware.fallback_name()) {
        return;
    }
    assert!(
        fs::read(&on_hardware.files.json).unwrap() == fs::read(&software.files.json).unwrap(),
        "{} measures otherwise",
        hardware.name
    );
}

#[test]
fn a_child_measures_alike_with_the_gpus_device_shared_or_not() {
    let Some((hardware, _)) = shared_vulkan_decoder() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hardware_hevc_source(&testing::ffmpeg(), &input);

    let shared = measurement(&input, StreamFormat::Matroska, "shared");
    let on_gpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Default);
    let (measured, shared_gpu) = run_through_child(&shared, &on_gpu, &mut |_| {});
    measured.unwrap();
    assert!(shared_gpu, "the child did not share {}", hardware.name);
    let apart = measurement(&input, StreamFormat::Matroska, "apart");
    let (measured, shared_gpu) = run_through_child(&apart, &on_gpu.unshared(), &mut |_| {});
    measured.unwrap();
    assert!(!shared_gpu);

    assert!(
        fs::read(&shared.files.json).unwrap() == fs::read(&apart.files.json).unwrap(),
        "{} measures otherwise on a shared device",
        hardware.name
    );
}

/// The events of the child's work on `input`, a Matroska stream. Returns
/// them with the child's exit code
fn child_events(input: Vec<u8>) -> (Vec<ChildEvent>, i32) {
    let dir = tempfile::tempdir().unwrap();
    let measurement = measurement(&dir.path().join("in"), StreamFormat::Matroska, "out");
    let spec = child_spec(
        &measurement,
        &ChildRoute::first_attempt(None, &DecodeOn::Cpu),
    );
    let mut events = Vec::new();
    let code = run_child_work(&spec, io::Cursor::new(input), &mut events);
    let events = (events.split(|&byte| byte == b'\n'))
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();

    (events, code)
}

#[test]
fn a_spec_of_another_protocol_and_shape_is_refused_for_its_protocol() {
    let spec = format!(r#"{{"protocol":{},"another":"shape"}}"#, PROTOCOL + 1);

    let refusal = read_spec(&spec).unwrap_err();

    assert!(refusal.contains("Restart remuxkit"), "{refusal}");
}

/// The protocol's lines, which an old parent and a new child must read
/// alike. A change to them takes a new `PROTOCOL`
#[test]
fn the_protocols_lines_keep_their_shape() {
    let measurement = measurement(Path::new("in.mkv"), StreamFormat::Matroska, "out");
    let spec = child_spec(
        &measurement,
        &ChildRoute::first_attempt(None, &DecodeOn::Default),
    );
    let events = [
        ChildEvent::Decoder("CPU".to_owned()),
        ChildEvent::MeasuringDevice {
            name: "CPU".to_owned(),
            on_gpu: false,
        },
        ChildEvent::Phase(ChildPhase::SharingGpu),
        ChildEvent::SharedGpu,
        ChildEvent::Phase(ChildPhase::OpeningKernel),
        ChildEvent::Frames(100),
        ChildEvent::Warning("video #0: a warning".to_owned()),
        ChildEvent::Ended(MeasuredTrack {
            frames: 0,
            scenes: Vec::new(),
            concealed: 0,
        }),
        ChildEvent::Failed(ChildFailure::Read {
            message: "gone".to_owned(),
            code: Some(32),
        }),
        ChildEvent::Failed(ChildFailure::GpuLost("lost".to_owned())),
    ];
    let lines: Vec<String> = std::iter::once(serde_json::to_string(&spec).unwrap())
        .chain(
            events
                .iter()
                .map(|event| serde_json::to_string(event).unwrap()),
        )
        .collect();

    insta::assert_snapshot!(lines.join("\n"));
}

#[test]
fn bytes_that_are_no_matroska_fail_the_decode_with_ffmpegs_error() {
    let (events, code) = child_events(vec![7; 4096]);

    assert_eq!(code, 1);
    match events.last() {
        Some(ChildEvent::Failed(ChildFailure::Decode { message, .. })) => {
            assert!(message.contains("Invalid data"), "{message}");
        }
        last => panic!("the decode did not fail: {last:?}"),
    }
}

#[test]
fn a_child_that_ends_without_its_end_event_reports_how_far_it_got() {
    let dir = tempfile::tempdir().unwrap();
    let measurement = measurement(&dir.path().join("in.mkv"), StreamFormat::Matroska, "out");
    // the CPU kernel took over from the GPU kernel before the crash
    let events = br#"{"measuring_device":{"name":"GPU X","on_gpu":true}}
{"phase":"measuring"}
{"frames":300}
{"measuring_device":{"name":"CPU (GPU failed)","on_gpu":false}}
not an event
"#;
    let events = read_events(&events[..], &mut |_| {});
    let exit = ChildExit {
        code: Some(3),
        lines: vec!["a driver's last words".to_owned()],
    };

    let stopped = finish_child(&measurement, Err(FeedFailure::Write), events, exit);

    match stopped {
        Err(ChildStopped::Crashed {
            code: Some(3),
            phase: Some(ChildPhase::Measuring),
            shared_gpu: false,
            gpu_measured: Some(true),
            frames: 300,
            lines,
        }) => assert_eq!(lines, ["a driver's last words", "not an event"]),
        stopped => panic!("the child's end was not reported: {stopped:?}"),
    }
    assert!(!measurement.files.json.exists());
}

#[test]
fn a_child_short_of_frames_fails_the_measurement() {
    let dir = tempfile::tempdir().unwrap();
    let measurement = measurement(&dir.path().join("in.mkv"), StreamFormat::Matroska, "out");
    let ended = br#"{"ended":{"frames":47,"scenes":[],"concealed":0}}"#;
    let events = read_events(&ended[..], &mut |_| {});
    let mut fed = PictureCount::default();
    fed.pictures = 48;
    let exit = ChildExit {
        code: Some(0),
        lines: Vec::new(),
    };

    let stopped = finish_child(&measurement, Ok(fed), events, exit);

    match stopped {
        Err(ChildStopped::Pass(Failure::Stream(message))) => {
            assert_eq!(message, "the decode of video #0 returned 47 frames of 48");
        }
        stopped => panic!("the short count passed: {stopped:?}"),
    }
}

/// A child that sleeps until it is killed, and reads none of its feed
fn sleeping_child() -> Command {
    #[cfg(windows)]
    let (program, args) = (
        "powershell",
        ["-NoProfile", "-Command", "Start-Sleep -Seconds 30"],
    );
    #[cfg(not(windows))]
    let (program, args) = ("sh", ["-c", "exec sleep 30", "sleeping-child"]);

    let mut command = Command::new(program);
    command.args(args);
    command
}

#[test]
fn a_cancel_kills_the_child_and_leaves_no_json() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &[], &["-f", "matroska"], &input);
    let measurement = measurement(&input, StreamFormat::Matroska, "out");
    let cancel = AtomicBool::new(false);
    let started = Instant::now();

    let stopped = thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(300));
            cancel.store(true, Relaxed);
        });
        run_child(
            sleeping_child(),
            &measurement,
            &mut |_| {},
            &|_| {},
            &cancel,
        )
    });

    assert!(
        matches!(stopped, Err(ChildStopped::Pass(Failure::Cancelled))),
        "{stopped:?}"
    );
    // the child sleeps 30 s unless it is killed
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!measurement.files.json.exists());
}
