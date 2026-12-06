use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use muxkit::ebml::Header;
use muxkit::id;

use super::child::run_child_work;
use super::parent::{
    ChildExit, ChildMeasured, ChildNamed, ChildRoute, ChildStopped, child_spec, finish_child,
    read_events, run_child,
};
use super::protocol::{ChildEvent, ChildFailure, ChildPhase, MeasuredTrack, PROTOCOL, read_spec};
use crate::backends::ffmpeg::{HardwareApi, av1_decoder_through, hardware_decoder};
use crate::dovi::{Failure, ObuBuf, SequenceHeader, StreamFormat, obus, shown_frame};
use crate::hdr10plus_measure::command_line_measure_tests::measure_on_command_line;
use crate::hdr10plus_measure::{
    ChromaSiting, MeasuredFiles, MeasuredPicture, Measurement, measuring_gpu,
};
use crate::raw_frames::{FeedFailure, PictureCount, feed};
use crate::spec::VideoCodec;
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DynamicHdrAv1Source, write_av1_track_with_new_frames,
};
use crate::testing::{
    self, Element, ffmpeg_to_file, gpu_av1_decoders, gpu_lock, hardware_hevc_source, hevc_source,
    lossless_hevc_twin, open_gop_cut_at_cra, set_track_entry_fields, shared_vulkan_decoder,
};
use crate::tools::DecodeOn;

const NAME: &str = "video #0";

/// The measurement of the track of `codec` in `input`. Its JSON and L1
/// files go beside `input`, named after `stem`
fn measurement(input: &Path, format: StreamFormat, codec: VideoCodec, stem: &str) -> Measurement {
    let file = |suffix: &str| input.with_file_name(format!("{stem}{suffix}"));

    Measurement {
        input: input.to_owned(),
        format,
        codec,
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

/// The JSON and the L1 values that `measurement` wrote
fn written_files(measurement: &Measurement) -> (Vec<u8>, Vec<u8>) {
    let files = &measurement.files;
    let level1 = files
        .level1
        .as_ref()
        .expect("the measurement writes L1 values");

    (fs::read(&files.json).unwrap(), fs::read(level1).unwrap())
}

/// Asserts that the child's measurement of the track of `codec` in `input`
/// writes the files and the warnings of `measure_on_command_line`.
/// `decode_on` picks the GPU that measures, or the CPU
fn assert_measures_as_the_command_line(
    input: &Path,
    format: StreamFormat,
    codec: VideoCodec,
    decode_on: &DecodeOn,
) {
    let piped = measurement(input, format, codec, "piped");
    let gpu = measuring_gpu(None, decode_on);
    let not_cancelled = AtomicBool::new(false);
    let ffmpeg = testing::ffmpeg();
    let measured_piped =
        measure_on_command_line(&piped, &ffmpeg, None, gpu.as_ref(), &|_| {}, &not_cancelled)
            .unwrap_or_else(|_| panic!("the piped measurement of {input:?} fails"));

    let child = measurement(input, format, codec, "child");
    let measured = measure_through_child(
        &child,
        &ChildRoute::first_attempt(None, decode_on),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(measured.warnings, measured_piped.warnings, "{input:?}");
    // `assert!` keeps a failure from printing both JSONs whole
    assert!(
        written_files(&child) == written_files(&piped),
        "{input:?}: the child's files differ from the piped ones"
    );
}

#[test]
fn a_child_measures_a_matroska_track_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    // x265 codes 122 by 70 as 128 by 72, with a conformance window
    let input = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &["crop=122:70:2:0"], &["-f", "matroska"], &input);

    let hevc = VideoCodec::Hevc;
    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, hevc, &DecodeOn::Cpu);
}

#[test]
fn a_child_measures_a_stream_cut_at_a_cra_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cut.hevc");
    open_gop_cut_at_cra(&ffmpeg, &input);

    let hevc = VideoCodec::Hevc;
    assert_measures_as_the_command_line(&input, StreamFormat::Raw, hevc, &DecodeOn::Cpu);
}

#[test]
fn a_child_takes_the_containers_crop_off_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cropped.mkv");
    hevc_source(&ffmpeg, &[], &["-f", "matroska"], &input);
    // odd on every side
    let crop = [
        (id::PIXEL_CROP_LEFT, 3),
        (id::PIXEL_CROP_TOP, 5),
        (id::PIXEL_CROP_RIGHT, 1),
        (id::PIXEL_CROP_BOTTOM, 7),
    ];
    let fields = crop.map(|(side, pixels)| (&[id::VIDEO][..], Element::uint(side, pixels)));
    set_track_entry_fields(&input, 1, &fields);

    let hevc = VideoCodec::Hevc;
    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, hevc, &DecodeOn::Cpu);
}

#[test]
fn a_child_measures_on_the_gpu_as_the_command_line() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    // the decoder's rows of 122 samples are padded, so the GPU takes
    // strided planes
    let input = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &["crop=122:70:2:0"], &["-f", "matroska"], &input);

    let hevc = VideoCodec::Hevc;
    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, hevc, &DecodeOn::Default);
}

/// The synthetic AV1 source's GOPs hide frames and show them later. The
/// child measures its track in Matroska and in IVF as the command line
/// does, on the CPU and on the GPU that measures. Matroska and IVF give the
/// same files
#[test]
fn a_child_measures_an_av1_track_in_matroska_and_in_ivf_as_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    for decode_on in [DecodeOn::Cpu, DecodeOn::Default] {
        for (input, format) in [
            (&source.matroska, StreamFormat::Matroska),
            (&source.ivf, StreamFormat::Ivf),
        ] {
            assert_measures_as_the_command_line(input, format, VideoCodec::Av1, &decode_on);
        }
    }

    let on_cpu = ChildRoute::first_attempt(None, &DecodeOn::Cpu);
    let av1 = VideoCodec::Av1;
    let of_matroska = measurement(&source.matroska, StreamFormat::Matroska, av1, "mkv");
    let of_ivf = measurement(&source.ivf, StreamFormat::Ivf, av1, "ivf");
    for measurement in [&of_matroska, &of_ivf] {
        measure_through_child(measurement, &on_cpu, &mut |_| {}).unwrap();
    }

    assert!(
        written_files(&of_matroska) == written_files(&of_ivf),
        "the IVF file measures otherwise than the Matroska file"
    );
}

/// libdav1d's decode of the synthetic AV1 source, coded by x265 without
/// loss, is an HEVC twin of the same frames. The child measures both to
/// the same files
#[test]
fn a_child_measures_an_av1_track_as_its_lossless_hevc_twin() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&ffmpeg, dir.path());
    let twin = dir.path().join("twin.mkv");
    lossless_hevc_twin(&ffmpeg, &source.matroska, &twin);

    let on_cpu = ChildRoute::first_attempt(None, &DecodeOn::Cpu);
    let matroska = StreamFormat::Matroska;
    let av1 = measurement(&source.matroska, matroska, VideoCodec::Av1, "av1");
    let hevc = measurement(&twin, matroska, VideoCodec::Hevc, "hevc");
    for measurement in [&av1, &hevc] {
        measure_through_child(measurement, &on_cpu, &mut |_| {}).unwrap();
    }

    assert!(
        written_files(&av1) == written_files(&hevc),
        "the AV1 track measures otherwise than its twin"
    );
}

/// The video of the Matroska file `matroska`, copied by ffmpeg into the MP4
/// file `name` beside it. `options` come after the copy's own
fn copied_into_mp4(matroska: &Path, options: &[&str], name: &str) -> PathBuf {
    let from = matroska.to_string_lossy();
    let copy = [&["-i", &from, "-map", "0:v:0", "-c", "copy"][..], options].concat();

    ffmpeg_to_file(matroska.parent().unwrap(), name, &copy)
}

/// ffmpeg copies a 10-bit HEVC track and the synthetic AV1 source from
/// Matroska into MP4. The HEVC copy is an `hvc1` track whose parameter
/// sets are in its `hvcC` alone. The child measures each MP4 track to the
/// files of its Matroska twin, on the CPU and on the GPU that measures. The
/// command line measures the MP4 track as the child does
#[test]
fn a_child_measures_an_mp4_track_as_its_matroska_twin() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let hevc = dir.path().join("hevc.mkv");
    hevc_source(&ffmpeg, &[], &["-f", "matroska"], &hevc);
    let av1 = DynamicHdrAv1Source::write(&ffmpeg, dir.path());
    // VPS, SPS and PPS out of every sample
    let sets_out_of_band = [
        "-bsf:v",
        "filter_units=remove_types=32|33|34",
        "-tag:v",
        "hvc1",
    ];

    for (matroska, codec, stem, options) in [
        (&hevc, VideoCodec::Hevc, "hevc", &sets_out_of_band[..]),
        (&av1.matroska, VideoCodec::Av1, "av1", &[][..]),
    ] {
        let mp4 = copied_into_mp4(matroska, options, &format!("{stem}.mp4"));
        assert_measures_as_the_command_line(&mp4, StreamFormat::Mp4, codec, &DecodeOn::Cpu);

        for (decode_on, measured_on) in [(DecodeOn::Cpu, "cpu"), (DecodeOn::Default, "gpu")] {
            let route = ChildRoute::first_attempt(None, &decode_on);
            let stem = format!("{stem}-{measured_on}");
            let of_matroska = measurement(matroska, StreamFormat::Matroska, codec, &stem);
            let of_mp4 = measurement(&mp4, StreamFormat::Mp4, codec, &format!("{stem}-mp4"));
            for each in [&of_matroska, &of_mp4] {
                measure_through_child(each, &route, &mut |_| {}).unwrap();
            }

            assert!(
                written_files(&of_mp4) == written_files(&of_matroska),
                "{stem}: the MP4 track measures otherwise than its Matroska twin"
            );
        }
    }
}

/// The synthetic AV1 source with its last unit's shown frame taken out
/// decodes a frame short. The measurement fails
#[test]
fn an_av1_unit_without_its_shown_frame_makes_the_decode_short() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let short = dir.path().join("short.mkv");
    let last = DYNAMIC_HDR_AV1_FRAMES - 1;
    write_av1_track_with_new_frames(&source.matroska, &short, None, |index, unit| {
        let found = obus(unit).unwrap();
        let shown = shown_frame(&found, SequenceHeader::default()).unwrap();
        let kept = (found.iter().enumerate())
            .filter(|&(at, _)| index != last || at != shown)
            .map(|(_, obu)| obu.bytes.to_vec());
        kept.collect::<Vec<ObuBuf>>().concat()
    });

    let short = measurement(&short, StreamFormat::Matroska, VideoCodec::Av1, "short");
    let on_cpu = ChildRoute::first_attempt(None, &DecodeOn::Cpu);
    let measured = measure_through_child(&short, &on_cpu, &mut |_| {});

    match measured {
        Err(ChildStopped::Pass(Failure::Stream(message))) => {
            assert_eq!(message, "the decode of video #0 returned 47 frames of 48");
        }
        measured => panic!("the short decode passed: {measured:?}"),
    }
}

/// Runs on a GPU. `REMUXKIT_GPU_AV1_DECODERS` names the hardware APIs that
/// decode AV1 on this machine. The child measures the synthetic AV1 source
/// decoded through each, on the GPU that measures. A Vulkan decode shares
/// that GPU's device, and then does not. Each measurement names the API's
/// decoder, and writes the files of a decode on the CPU
#[test]
#[ignore = "needs a GPU"]
fn gpu_an_av1_track_is_measured_through_each_api_that_decodes_it_as_on_the_cpu() {
    let apis = gpu_av1_decoders();
    if apis.is_empty() {
        eprintln!("REMUXKIT_GPU_AV1_DECODERS names no API, so nothing is measured");
        return;
    }
    let _gpu = gpu_lock();
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&ffmpeg, dir.path());
    let by_default = DecodeOn::Default;
    let on_cpu = measurement(
        &source.matroska,
        StreamFormat::Matroska,
        VideoCodec::Av1,
        "cpu",
    );
    let decoded_on_cpu = ChildRoute::first_attempt(None, &by_default);
    measure_through_child(&on_cpu, &decoded_on_cpu, &mut |_| {}).unwrap();

    for api in apis {
        let hardware = av1_decoder_through(&ffmpeg, api);
        let on_gpu = ChildRoute::first_attempt(Some(&hardware), &by_default);
        for route in [on_gpu.clone(), on_gpu.unshared()] {
            let case = format!("{api:?}, shared {}", route.share_gpu);
            let stem = format!("{api:?}-{}", route.share_gpu);
            let measurement = measurement(
                &source.matroska,
                StreamFormat::Matroska,
                VideoCodec::Av1,
                &stem,
            );
            let mut decoders = Vec::new();
            let mut named = |name| {
                if let ChildNamed::Decoder(decoder) = name {
                    decoders.push(decoder);
                }
            };
            let (measured, shared_gpu) = run_through_child(&measurement, &route, &mut named);
            measured.unwrap_or_else(|stopped| panic!("{case}: {stopped:?}"));

            assert_eq!(decoders, std::slice::from_ref(&hardware.name), "{case}");
            let shares = route.share_gpu && api == HardwareApi::Vulkan;
            assert_eq!(shared_gpu, shares, "{case}");
            assert!(
                written_files(&measurement) == written_files(&on_cpu),
                "{case}: the measurement differs from the CPU's"
            );
        }
    }
}

#[test]
fn a_hardware_decode_in_the_child_measures_as_a_software_one() {
    let ffmpeg = testing::ffmpeg();
    let not_cancelled = AtomicBool::new(false);
    let hevc = [VideoCodec::Hevc];
    let Some(hardware) =
        hardware_decoder(&ffmpeg, &DecodeOn::Default, &hevc, &not_cancelled).unwrap()
    else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hardware_hevc_source(&ffmpeg, &input);
    let software = measurement(&input, StreamFormat::Matroska, VideoCodec::Hevc, "software");
    measure_through_child(
        &software,
        &ChildRoute::first_attempt(None, &DecodeOn::Cpu),
        &mut |_| {},
    )
    .unwrap();

    let on_hardware = measurement(&input, StreamFormat::Matroska, VideoCodec::Hevc, "hardware");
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

    // the track copied into MP4 goes to the decoder as the reader feeds it
    let mp4 = copied_into_mp4(&input, &[], "in.mp4");
    let of_mp4 = measurement(&mp4, StreamFormat::Mp4, VideoCodec::Hevc, "hardware-mp4");
    measure_through_child(&of_mp4, &on_cpu, &mut |_| {}).unwrap();
    assert!(
        fs::read(&of_mp4.files.json).unwrap() == fs::read(&software.files.json).unwrap(),
        "{} measures an MP4 track otherwise",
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

    let shared = measurement(&input, StreamFormat::Matroska, VideoCodec::Hevc, "shared");
    let on_gpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Default);
    let (measured, shared_gpu) = run_through_child(&shared, &on_gpu, &mut |_| {});
    measured.unwrap();
    assert!(shared_gpu, "the child did not share {}", hardware.name);
    let apart = measurement(&input, StreamFormat::Matroska, VideoCodec::Hevc, "apart");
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
    let measurement = measurement(
        &dir.path().join("in"),
        StreamFormat::Matroska,
        VideoCodec::Hevc,
        "out",
    );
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
    let measurement = measurement(
        Path::new("in.mkv"),
        StreamFormat::Matroska,
        VideoCodec::Hevc,
        "out",
    );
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
    let measurement = measurement(
        &dir.path().join("in.mkv"),
        StreamFormat::Matroska,
        VideoCodec::Hevc,
        "out",
    );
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
    let measurement = measurement(
        &dir.path().join("in.mkv"),
        StreamFormat::Matroska,
        VideoCodec::Hevc,
        "out",
    );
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

/// A source that ends inside a block is measured up to that block, in a
/// child as on the command line. The measurement warns of the end of the
/// file. matroska-demuxer failed the measurement [measured]
#[test]
fn a_matroska_track_cut_inside_its_last_block_is_measured_up_to_it_with_a_warning() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &[], &["-f", "matroska"], &input);
    // ffmpeg writes the Cues behind the last cluster
    let whole = fs::read(&input).unwrap();
    let last_cluster = (whole.windows(4))
        .rposition(|bytes| bytes == [0x1F, 0x43, 0xB6, 0x75])
        .unwrap();
    let header = Header::parse(&whole[last_cluster..]).unwrap();
    let cluster_end = last_cluster + header.len() + header.size.unwrap() as usize;
    fs::write(&input, &whole[..cluster_end - 2]).unwrap();

    let hevc = VideoCodec::Hevc;
    assert_measures_as_the_command_line(&input, StreamFormat::Matroska, hevc, &DecodeOn::Cpu);
    let cut = measurement(&input, StreamFormat::Matroska, hevc, "cut");
    let route = ChildRoute::first_attempt(None, &DecodeOn::Cpu);
    let measured = measure_through_child(&cut, &route, &mut |_| {}).unwrap();
    assert_eq!(measured.warnings.len(), 1, "{:?}", measured.warnings);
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
    let measurement = measurement(&input, StreamFormat::Matroska, VideoCodec::Hevc, "out");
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
