use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};
use std::thread;

use super::{ComposedTrack, compose_track};
use crate::backends::blocking_spawn_child;
use crate::backends::ffmpeg::{
    HardwareDecoding, Log, StepEncoder, fed_command, leading_frames_warning, read_log_blocking,
    step_encoder,
};
use crate::backends::mkvmerge;
use crate::dovi::{Failure, StreamFormat};
use crate::hdr10plus_measure::{
    FrameMeasurement, GpuMeasuring, MeasuredFiles, MeasuredPicture, write_measured_scenes,
};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::raw_frames::{
    self, DecodeFailure, DecodedTrack, DecodedWork, DecodingStep, FrameFormat, FramesFailure,
    frame_reader, kill_at_cancel, kill_running, lock_child, receive_frames_off_stdout,
    set_frame_stdout,
};
use crate::spec::{CodecEncoder, VideoEncoder};
use crate::tools::{DecodeOn, ToolProgram};

/// What a bake reads and writes. A bake composes the frames of a profile 7
/// track and encodes them as one layer
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Bake {
    /// The Matroska file the track is in
    pub(crate) input: PathBuf,
    /// The track's number there. `None` is the file's first HEVC video
    /// track
    pub(crate) track: Option<u64>,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The width and height of the track's whole coded picture
    pub(crate) size: (usize, usize),
    /// The encode's arguments after ffmpeg's global ones. The encode reads
    /// the composed frames on stdin and writes a bare stream. A measured
    /// bake's encode also writes the dithered picture's frames on stdout
    pub(crate) encode_args: Vec<OsString>,
    /// The file of the encoded frames' times the bake writes, for mkvmerge
    pub(crate) timestamps: PathBuf,
    /// The nanoseconds one frame of the track lasts. `None` when the track
    /// declares no frame rate
    pub(crate) frame_duration: Option<u64>,
    /// How the bake measures the HDR10+ of the dithered picture, and where
    /// it writes it. `None` when it measures none
    pub(crate) hdr10plus_measurement: Option<BakeMeasurement>,
    /// What encodes the composed picture
    pub(crate) encoder: CodecEncoder,
}

/// The HDR10+ a bake measures on the picture it encodes
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BakeMeasurement {
    pub(crate) picture: MeasuredPicture,
    pub(crate) files: MeasuredFiles,
}

/// The bake's work and errors, as a job names them
const BAKING: DecodingStep = DecodingStep {
    work: "bake",
    failed: |errors| JobError::Encode { errors },
    io: JobError::EncodeIo,
    measures: false,
};

/// `bake_track` as a job's work, on the decoder that `run_on_decoder` picks
/// by `decode_on`. The bake's encoder is resolved first, on the GPU
/// `encode_gpus` names for it. The job is sent the encoder's name
pub(crate) fn run(
    bake: &Bake,
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    let resolved = step_encoder(ffmpeg, encode_gpus, bake.encoder, sink.cancel())?;
    sink.encoder(resolved.name.clone());

    let progress = |p| sink.progress(p);
    let step = DecodingStep {
        measures: bake.hdr10plus_measurement.is_some(),
        ..BAKING
    };
    raw_frames::run_on_decoder(
        ffmpeg,
        decode_on,
        step,
        &bake.name,
        sink,
        |hardware, gpu| {
            bake_track(
                bake,
                ffmpeg,
                &resolved,
                hardware,
                gpu,
                &progress,
                sink.cancel(),
            )
        },
    )
}

/// Composes the frames of `bake`'s track and encodes them. The encode runs
/// on `encoder`, the bake's resolved encoder. `hardware` decodes both
/// layers when it is set. `gpu` measures when it is set, else the CPU does.
/// `progress` receives the share of the source the BL's decode read. Once
/// `cancel` is set, the decodes and the encode are killed. A measured bake
/// measures the dithered frames the encode writes on stdout. The
/// measurement and the file of the frames' times are written once the
/// encode has ended
fn bake_track(
    bake: &Bake,
    ffmpeg: &ToolProgram,
    encoder: &StepEncoder,
    hardware: Option<HardwareDecoding<'_>>,
    gpu: Option<GpuMeasuring<'_>>,
    progress: &(dyn Fn(f32) + Sync),
    cancel: &AtomicBool,
) -> Result<DecodedWork, DecodeFailure> {
    let track = DecodedTrack {
        input: &bake.input,
        format: StreamFormat::Matroska,
        track: bake.track,
        name: &bake.name,
        uncropped: true,
        size: None,
    };
    let encode_args = encoder.with_vulkan_quality_level(&bake.encode_args);
    let mut command = fed_command(ffmpeg, &encoder.device_args, &encode_args);
    let pipe_read_end = match bake.hdr10plus_measurement {
        Some(_) => set_frame_stdout(&mut command)?,
        None => {
            command.stdout(Stdio::null());
            None
        }
    };
    let mut child = blocking_spawn_child(&mut command).map_err(|e| {
        Failure::Stream(format!(
            "the encode of {} could not be started: {e}",
            bake.name
        ))
    })?;
    // on Windows `command` holds the named pipe's write end. Once it is
    // dropped, ffmpeg holds the only one, and the frames end when ffmpeg
    // exits
    drop(command);
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let measured_frames = (bake.hdr10plus_measurement.as_ref()).map(|measured| {
        let measuring_gpu = gpu.map(|measuring| measuring.gpu);
        let measurement = FrameMeasurement::new(&bake.name, measured.picture, measuring_gpu);
        let stdout = frame_reader(&mut child, pipe_read_end);
        (measurement, &measured.files, stdout)
    });
    let child = Mutex::new(child);

    let mut times = Vec::new();
    let mut encode_stopped = false;
    let (encoding, encode_ended) = mpsc::channel::<()>();
    let (composed, killed, log, measured) = thread::scope(|scope| {
        let child = &child;
        scope.spawn(move || kill_at_cancel(child, cancel, &encode_ended));
        let gpu_encoder = bake.encoder.gpu_ffmpeg_encoder();
        let log = scope.spawn(move || read_log_blocking(stderr, Log::of(Vec::new(), gpu_encoder)));
        let measuring = measured_frames.map(|(mut measurement, files, stdout)| {
            scope.spawn(move || {
                let mut measure = |size, frame: &[u8]| {
                    let added = measurement.add_packed_frame(size, frame);
                    if let Some(gpu) = gpu
                        && measurement.left_the_gpu()
                    {
                        (gpu.fell_back)();
                    }

                    added
                };
                let received = receive_frames_off_stdout(
                    child,
                    stdout,
                    FrameFormat::Y4m,
                    cancel,
                    &mut measure,
                );
                (measurement, files, received.frames, received.killed)
            })
        });
        // dropped when the bake ends, also by a panic. That ends the watcher
        let _encoding = encoding;

        let mut encode = |time, frame: &[u8]| {
            times.push(time);
            stdin.write_all(frame).map_err(|_| {
                encode_stopped = true;
                Failure::Stream(format!("the encode of {} stopped taking frames", bake.name))
            })
        };
        let composed = compose_track(
            ffmpeg,
            &track,
            bake.size,
            hardware,
            cancel,
            progress,
            &mut encode,
        );
        // the encode ends once its frames do
        drop(stdin);
        // an encode that stopped taking frames is exiting with its own error
        let killed = composed.is_err() && !encode_stopped && kill_running(child);

        let log = log.join().expect("the log reader does not panic");
        let measured =
            measuring.map(|thread| thread.join().expect("the measurement does not panic"));
        (composed, killed, log, measured)
    });

    let code = lock_child(&child).wait()?.code();
    if cancel.load(Relaxed) {
        return Err(Failure::Cancelled.into());
    }

    // a measurement that failed, or that killed the encode, says why the
    // bake stopped
    let measured = match measured {
        Some((_, _, Err(FramesFailure::Receiver(failure)), _))
        | Some((_, _, Err(FramesFailure::Stream(failure)), true)) => return Err(failure.into()),
        measured => measured,
    };
    let killed = killed || measured.as_ref().is_some_and(|(_, _, _, killed)| *killed);
    // an encode that exited on its own says in its log why the bake stopped
    if !killed && code != Some(0) {
        let mut errors = vec![format!("the encode of {} failed", bake.name)];
        errors.extend(log.errors);
        return Err(DecodeFailure::Ffmpeg { code, errors });
    }

    let composed = composed?;
    let gpu_fallback = match measured {
        Some((measurement, files, frames, _)) => {
            write_measurement(&bake.name, measurement, files, frames, &composed)?
        }
        None => None,
    };
    // the GPU can fail on the last frames, once the encode has ended
    if let Some(gpu) = gpu
        && gpu_fallback.is_some()
    {
        (gpu.fell_back)();
    }

    mkvmerge::write_timestamps(&bake.timestamps, &times, bake.frame_duration)?;
    let leading =
        (composed.leading > 0).then(|| leading_frames_warning(&bake.name, composed.leading));
    let warnings = (composed.concealed.into_iter())
        .chain(log.warnings())
        .chain(gpu_fallback)
        .chain(leading)
        .collect();

    Ok(DecodedWork {
        warnings,
        software_fallback: composed.software_fallback,
    })
}

/// Writes `measurement`, the HDR10+ of the track `name`, to `files`.
/// `frames` is how the encode's frames on stdout ended. Fails unless every
/// frame of `composed` came. The frames the decodes left out at the start
/// take the first scene's values. Returns the warning of a GPU that left
/// frames to the CPU
fn write_measurement(
    name: &str,
    measurement: FrameMeasurement,
    files: &MeasuredFiles,
    frames: Result<u64, FramesFailure>,
    composed: &ComposedTrack,
) -> Result<Option<String>, Failure> {
    let measured = frames?;
    if measured != composed.frames {
        let short = format!(
            "the measurement of {name} got {measured} frames of {}",
            composed.frames
        );
        return Err(Failure::Stream(short));
    }

    let finished = measurement.finish()?;
    write_measured_scenes(name, files, finished.scenes, composed.leading)?;

    Ok(finished.gpu_fallback)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::backends::ffmpeg::bake::bake_args;
    use crate::fel::compose_track_tests::{BL_SIZE, DualLayerSource, FRAMES, NANOS_PER_MILLI};
    use crate::hdr10plus_measure::ChromaSiting;
    use crate::probe::{ColorInfo, Rational, Track, VideoTrack};
    use crate::raw_frames::frame_len;
    use crate::spec::{Preset, VideoCodec, VideoEncode, VideoEncoder, X265Preset};
    use crate::static_hdr10::tests::P3_1000_HDR10;
    use crate::testing::{self, run_tool};

    /// The colour of the synthetic source, as ffmpeg's options name it
    const PQ_COLOUR: [&str; 10] = [
        "-color_primaries",
        "bt2020",
        "-color_trc",
        "smpte2084",
        "-colorspace",
        "bt2020nc",
        "-color_range",
        "tv",
        "-chroma_sample_location",
        "topleft",
    ];

    /// Each frame of a decode as raw 10-bit 4:2:0 samples, after
    /// ffmpeg's input arguments
    const RAW_10_BIT_OUTPUT: [&str; 4] = ["-f", "rawvideo", "-pix_fmt", "yuv420p10le"];

    /// What ffprobe says of the encoded stream
    const STREAM_ENTRIES: &str = "stream=profile,pix_fmt,color_range,color_space,color_transfer,\
                                  color_primaries,chroma_location,nb_read_frames";

    /// The static HDR metadata ffprobe reads off each frame
    const STATIC_HDR_ENTRIES: &str = "frame_side_data=side_data_type,max_luminance,max_content";

    /// The synthetic source as the probe would have it
    fn probed_source() -> VideoTrack {
        let Track::Video(video) = crate::testing::video(0) else {
            unreachable!()
        };
        let (width, height) = BL_SIZE;

        VideoTrack {
            width: width as u32,
            height: height as u32,
            frame_rate: Some(Rational { num: 24, den: 1 }),
            color: ColorInfo {
                primaries: Some("bt2020".to_owned()),
                transfer: Some("smpte2084".to_owned()),
                matrix: Some("bt2020nc".to_owned()),
                range: Some("tv".to_owned()),
            },
            chroma_location: Some("topleft".to_owned()),
            ..*video
        }
    }

    /// The synthetic source's picture
    const SOURCE_PICTURE: MeasuredPicture = MeasuredPicture {
        full_range: false,
        siting: ChromaSiting::TopLeft,
    };

    /// The files of a measurement into `dir`, named after `stem`
    fn measured_files(dir: &Path, stem: &str) -> MeasuredFiles {
        MeasuredFiles {
            json: dir.join(format!("{stem}.json")),
            level1: Some(dir.join(format!("{stem}.level1.json"))),
        }
    }

    /// The bake of `source` into `dir`. x265 encodes losslessly, so the
    /// encoded picture is the dithered one. A `measured` bake measures it
    fn lossless_bake(source: &DualLayerSource, dir: &Path, measured: bool) -> Bake {
        let encode = VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            quality: 18,
            preset: Some(Preset::X265(X265Preset::UltraFast)),
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        };
        let output = dir.join("baked.hevc");
        let mut encode_args = bake_args(encode, &probed_source(), P3_1000_HDR10, measured, &output);
        let params = encode_args.iter().position(|arg| arg == "-x265-params");
        encode_args[params.unwrap() + 1].push(":lossless=1");

        Bake {
            input: source.path.clone(),
            track: None,
            name: "video #0".to_owned(),
            size: BL_SIZE,
            encode_args,
            timestamps: dir.join("baked.txt"),
            frame_duration: None,
            hdr10plus_measurement: measured.then(|| BakeMeasurement {
                picture: SOURCE_PICTURE,
                files: measured_files(dir, "baked"),
            }),
            encoder: encode.codec_encoder(),
        }
    }

    #[test]
    fn a_baked_track_holds_its_composed_frames_dithered_to_10_bits_at_their_times_and_measured() {
        let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
        let dir = tempfile::tempdir().unwrap();
        let source = DualLayerSource::write(&ffmpeg, dir.path());
        let bake = lossless_bake(&source, dir.path(), true);

        let not_cancelled = AtomicBool::new(false);
        let x265 = StepEncoder {
            device_args: Vec::new(),
            name: "CPU (x265)".to_owned(),
            vulkan_quality_level: None,
        };
        let baked = bake_track(&bake, &ffmpeg, &x265, None, None, &|_| {}, &not_cancelled).unwrap();
        assert_eq!(baked.warnings, Vec::<String>::new());

        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let (composed, dithered) = (path("composed.yuv"), path("dithered.yuv"));
        let (encoded, decoded) = (path("baked.hevc"), path("decoded.yuv"));
        // the composed frames, dithered by ffmpeg on their own
        fs::write(&composed, source.composed_frames().concat()).unwrap();
        let size = format!("{}x{}", BL_SIZE.0, BL_SIZE.1);
        let mut dither = vec!["-v", "error", "-f", "rawvideo", "-pix_fmt", "yuv420p12le"];
        dither.extend(["-video_size", &size]);
        dither.extend(PQ_COLOUR);
        dither.extend(["-i", &composed, "-vf", "zscale=dither=error_diffusion"]);
        dither.extend(RAW_10_BIT_OUTPUT);
        dither.push(&dithered);
        run_tool(&ffmpeg, &dither);
        let mut decode = vec!["-v", "error", "-i", &encoded];
        decode.extend(RAW_10_BIT_OUTPUT);
        decode.push(&decoded);
        run_tool(&ffmpeg, &decode);
        let dithered = fs::read(&dithered).unwrap();
        assert!(
            fs::read(&decoded).unwrap() == dithered,
            "the encoded frames are not the composed ones dithered"
        );

        // the dithered frames, measured on their own
        let expected = measured_files(dir.path(), "expected");
        let mut measurement = FrameMeasurement::new(&bake.name, SOURCE_PICTURE, None);
        for frame in dithered.chunks_exact(frame_len(BL_SIZE.0, BL_SIZE.1)) {
            measurement.add_packed_frame(BL_SIZE, frame).unwrap();
        }
        let scenes = measurement.finish().unwrap().scenes;
        write_measured_scenes(&bake.name, &expected, scenes, 0).unwrap();
        let written = |files: &MeasuredFiles| {
            let level1 = files.level1.as_ref().unwrap();
            [fs::read(&files.json).unwrap(), fs::read(level1).unwrap()]
        };
        let baked = &bake.hdr10plus_measurement.as_ref().unwrap().files;
        assert!(
            written(baked) == written(&expected),
            "the measurements differ"
        );

        let probe_entries = |entries| {
            let args = ["-v", "error", "-count_frames", "-show_entries", entries];
            let args = [&args[..], &["-of", "default=nw=1", &encoded]].concat();
            let (lines, _) = run_tool(&ffprobe, &args);
            lines.lines().map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(
            probe_entries(STREAM_ENTRIES),
            [
                "profile=Main 10",
                "pix_fmt=yuv420p10le",
                "color_range=tv",
                "color_space=bt2020nc",
                "color_transfer=smpte2084",
                "color_primaries=bt2020",
                "chroma_location=topleft",
                &format!("nb_read_frames={FRAMES}"),
            ]
        );
        // x265 writes its version into a message of its own. The first
        // frame's metadata comes first
        let first_static_hdr: Vec<String> = (probe_entries(STATIC_HDR_ENTRIES).into_iter())
            .filter(|line| !line.contains("User Data Unregistered"))
            .take(4)
            .collect();
        assert_eq!(
            first_static_hdr,
            [
                "side_data_type=Mastering display metadata",
                "max_luminance=10000000/10000",
                "side_data_type=Content light level metadata",
                "max_content=1000",
            ]
        );

        let timestamps = fs::read_to_string(&bake.timestamps).unwrap();
        let millis = (source.times.iter()).map(|time| (time / NANOS_PER_MILLI).to_string());
        let expected: Vec<String> = ["# timestamp format v2".to_owned()]
            .into_iter()
            .chain(millis)
            .collect();
        assert_eq!(timestamps.lines().collect::<Vec<_>>(), expected);
    }

    #[tokio::test]
    async fn a_failed_encode_fails_the_job_as_ffmpegs_and_an_unread_source_as_the_encodes() {
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let source = DualLayerSource::write(&ffmpeg, dir.path());
        let outcome = |bake: Bake| {
            let ffmpeg = ffmpeg.clone();
            crate::local::spawn(move |sink| {
                run(&bake, &ffmpeg, &DecodeOn::Default, &BTreeMap::new(), sink)
            })
            .handle
            .wait()
        };

        let mut unknown_preset = lossless_bake(&source, dir.path(), false);
        let args = &mut unknown_preset.encode_args;
        let preset = args.iter().position(|arg| arg == "-preset").unwrap() + 1;
        args[preset] = "not-a-preset".into();
        let failed = outcome(unknown_preset.clone()).await;
        let Err(JobError::Failed { errors, .. }) = failed else {
            panic!("the encode did not fail the job: {failed:?}");
        };
        assert_eq!(errors[0], "the encode of video #0 failed");
        assert!(errors.len() > 1, "the encode's log says nothing");
        assert!(!unknown_preset.timestamps.exists());

        let missing = Bake {
            input: dir.path().join("missing.mkv"),
            ..lossless_bake(&source, dir.path(), false)
        };
        let unread = outcome(missing).await;
        assert!(matches!(unread, Err(JobError::EncodeIo(_))), "{unread:?}");
    }
}
