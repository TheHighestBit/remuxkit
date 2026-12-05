use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};
use std::thread;

use super::frame_times::write_frame_times;
use super::{ComposedTrack, compose_track};
use crate::backends::blocking_spawn_child;
use crate::backends::ffmpeg::{
    HardwareDecoding, Log, StepEncoder, fed_command, leading_frames_warning, read_log_blocking,
    step_encoder,
};
use crate::dovi::{Failure, IvfRate, StreamFormat, retime_ivf_frames};
use crate::hdr10plus_measure::{
    FrameMeasurement, GpuMeasuring, MeasuredFiles, MeasuredPicture, write_measured_scenes,
};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::raw_frames::{
    self, DECODED_CODEC, DecodeFailure, DecodedTrack, DecodedWork, DecodingStep, FrameFormat,
    FramesFailure, ReceivedFrames, frame_reader, kill_at_cancel, kill_running, lock_child,
    receive_frames_off_stdout, set_frame_stdout,
};
use crate::spec::{CodecEncoder, VideoEncoder};
use crate::tools::{DecodeOn, ToolProgram};

/// What a bake reads and writes. A bake composes the frames of a profile 7
/// track and encodes them as one layer
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Bake {
    /// The Matroska or MP4 file the track is in
    pub(crate) input: PathBuf,
    /// How the file stores the track: Matroska or MP4
    pub(crate) format: StreamFormat,
    /// The track's number there: a Matroska TrackNumber, or an MP4 track_ID.
    /// `None` is the file's first HEVC video track
    pub(crate) track: Option<u64>,
    /// The nanoseconds added to the times of an MP4 track's blocks after its
    /// edit list. It is the output's move of the file's kept tracks, so the
    /// baked frames lie where the output puts a copy of the track. It is
    /// longer when that move leaves a block before 0. The carry of the
    /// bake's RPUs reads the track at this move too. 0 for a Matroska track
    pub(crate) moved_nanos: i64,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The width and height of the track's whole coded picture
    pub(crate) size: (usize, usize),
    /// The encode's arguments after ffmpeg's global ones. The encode reads
    /// the composed frames on stdin and writes a bare stream. A measured
    /// bake's encode also writes the dithered picture's frames on stdout
    pub(crate) encode_args: Vec<OsString>,
    /// The file of the encoded frames' times the bake writes
    pub(crate) timestamps: PathBuf,
    /// The nanoseconds one frame of the track lasts. The file of the times
    /// holds them on grids of such frames, from which mkvmerge takes the
    /// track's DefaultDuration. `None` writes each time to the nanosecond,
    /// as the mux reads it. `None` too when the track declares no frame
    /// rate
    pub(crate) frame_duration: Option<u64>,
    /// The IVF file of an encode into AV1. `None` for an encode into HEVC
    pub(crate) ivf: Option<BakedIvf>,
    /// How the bake measures the HDR10+ of the dithered picture, and where
    /// it writes it. `None` when it measures none
    pub(crate) hdr10plus_measurement: Option<BakeMeasurement>,
    /// What encodes the composed picture
    pub(crate) encoder: CodecEncoder,
}

/// The IVF file a bake into AV1 writes. ffmpeg counts its frames' times in
/// frames of the rate the composed frames are given, or of 25 fps without
/// one. The bake gives the frames their own times once the encode ends
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BakedIvf {
    pub(crate) path: PathBuf,
    /// The track's frame rate, as `dovi::frame_rate_fraction` gives it
    pub(crate) declared_rate: Option<(u32, u32)>,
    /// Whether the file is the track's own extraction, a file the job
    /// leaves. Scratch for a carry or for the remux is not. An extraction
    /// warns of the steps its frames leave empty, and of frames at no steady
    /// frame rate
    pub(crate) is_extraction: bool,
}

impl BakedIvf {
    /// Whether the bake gives the file's frames the times `times`, in
    /// nanoseconds. An extraction takes them. Its header holds a time base
    /// where they fit no frame rate (`IvfRate`). A scratch file whose times
    /// fit no frame rate keeps the times ffmpeg counted. The mux and
    /// mkvmerge read the times of a scratch file's frames from the bake's
    /// timestamps file, not from the IVF file
    fn takes_the_times(&self, times: &[u64]) -> bool {
        let fits_a_frame_rate = matches!(
            IvfRate::of(self.declared_rate, times),
            IvfRate::FrameRate(_)
        );

        self.is_extraction || fits_a_frame_rate
    }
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
/// encode has ended. An IVF file's frames take their times then too
/// (`BakedIvf::takes_the_times`)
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
        format: bake.format,
        codec: DECODED_CODEC,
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
    let (composed, compose_killed, log, measured) = thread::scope(|scope| {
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
                ((measurement, files), received)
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
            bake.moved_nanos,
            bake.size,
            hardware,
            cancel,
            progress,
            &mut encode,
        );
        // the encode ends once its frames do
        drop(stdin);
        // an encode that stopped taking frames is exiting with its own error
        let compose_killed = composed.is_err() && !encode_stopped && kill_running(child);

        let log = log.join().expect("the log reader does not panic");
        let measured =
            measuring.map(|thread| thread.join().expect("the measurement does not panic"));
        (composed, compose_killed, log, measured)
    });

    let code = lock_child(&child).wait()?.code();
    if cancel.load(Relaxed) {
        return Err(Failure::Cancelled.into());
    }

    let (measurement, received) = measured.unzip();
    let ended = BakeEnded {
        composed,
        compose_killed,
        received,
        code,
    };
    let (composed, received) = ended.outcome(&bake.name, &log.errors)?;
    let gpu_fallback = match measurement.zip(received) {
        Some(((measurement, files), received)) => {
            write_measurement(&bake.name, measurement, files, received.frames, &composed)?
        }
        None => None,
    };
    // the GPU can fail on the last frames, once the encode has ended
    if let Some(gpu) = gpu
        && gpu_fallback.is_some()
    {
        (gpu.fell_back)();
    }

    write_frame_times(&bake.timestamps, &times, bake.frame_duration)?;
    let mut ivf_warning = None;
    if let Some(ivf) = &bake.ivf
        && ivf.takes_the_times(&times)
    {
        let mut file = OpenOptions::new().read(true).write(true).open(&ivf.path)?;
        let timing = retime_ivf_frames(&mut file, ivf.declared_rate, &times).map_err(
            |failure| match failure {
                Failure::Stream(reason) => Failure::Stream(format!("{}: {reason}", bake.name)),
                failure => failure,
            },
        )?;
        if ivf.is_extraction {
            ivf_warning = timing.warning(&ivf.path);
        }
    }

    let leading =
        (composed.leading > 0).then(|| leading_frames_warning(&bake.name, composed.leading));
    let warnings = (composed.concealed.into_iter())
        .chain(log.warnings())
        .chain(gpu_fallback)
        .chain(leading)
        .chain(ivf_warning)
        .collect();

    Ok(DecodedWork {
        warnings,
        software_fallback: composed.software_fallback,
    })
}

/// How the parts of a bake ended, once its encode has exited
struct BakeEnded {
    /// How the compose ended
    composed: Result<ComposedTrack, DecodeFailure>,
    /// Whether the bake killed the running encode once the compose failed
    compose_killed: bool,
    /// How the frames the measurement read ended. `None` when the bake
    /// measures nothing
    received: Option<ReceivedFrames>,
    /// The encode's exit code
    code: Option<i32>,
}

impl BakeEnded {
    /// The composed track, and how the frames the measurement read ended.
    /// Fails as the first part that says why the bake stopped. A compose
    /// that failed while the encode ran comes first. The bake killed the
    /// encode then. The kill can cut short the frame the measurement read.
    /// A measurement that failed, or that killed the encode, comes next. An
    /// encode that exited on its own with an error comes next. Its failure
    /// holds `log_errors`, the error lines of its log. The compose's own
    /// failure comes last. `name` is how a message names the track
    fn outcome(
        self,
        name: &str,
        log_errors: &VecDeque<String>,
    ) -> Result<(ComposedTrack, Option<ReceivedFrames>), DecodeFailure> {
        let composed = match self.composed {
            Err(failure) if self.compose_killed => return Err(failure),
            composed => composed,
        };
        let received = match self.received {
            Some(ReceivedFrames {
                frames: Err(FramesFailure::Receiver(failure)),
                ..
            })
            | Some(ReceivedFrames {
                frames: Err(FramesFailure::Stream(failure)),
                killed: true,
            }) => return Err(failure.into()),
            received => received,
        };
        let killed = received.as_ref().is_some_and(|received| received.killed);
        if !killed && self.code != Some(0) {
            let mut errors = vec![format!("the encode of {name} failed")];
            errors.extend(log_errors.iter().cloned());
            return Err(DecodeFailure::Ffmpeg {
                code: self.code,
                errors,
            });
        }

        Ok((composed?, received))
    }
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
    use crate::dovi::{IvfReader, IvfWriter, shown};
    use crate::fel::compose_track_tests::{
        BL_SIZE, DualLayerSource, ElParameterSets, FRAMES, NANOS_PER_MILLI,
    };
    use crate::hdr10plus_measure::ChromaSiting;
    use crate::probe::{ColorInfo, Rational, Track, VideoTrack};
    use crate::raw_frames::frame_len;
    use crate::spec::{Preset, VideoCodec, VideoEncode, VideoEncoder, X265Preset};
    use crate::static_hdr10::tests::P3_1000_HDR10;
    use crate::testing::av1::IVF_HEADER;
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
        let params = encode_args.iter().position(|arg| arg == "-x265-params:v:0");
        encode_args[params.unwrap() + 1].push(":lossless=1");

        Bake {
            input: source.path.clone(),
            format: StreamFormat::Matroska,
            track: None,
            moved_nanos: 0,
            name: "video #0".to_owned(),
            size: BL_SIZE,
            encode_args,
            timestamps: dir.join("baked.txt"),
            frame_duration: None,
            ivf: None,
            hdr10plus_measurement: measured.then(|| BakeMeasurement {
                picture: SOURCE_PICTURE,
                files: measured_files(dir, "baked"),
            }),
            encoder: encode.codec_encoder(),
        }
    }

    /// x265 on the CPU, as `step_encoder` resolves it
    fn cpu_x265() -> StepEncoder {
        StepEncoder {
            device_args: Vec::new(),
            name: "CPU (x265)".to_owned(),
            vulkan_quality_level: None,
        }
    }

    /// A scratch IVF file whose times fit no frame rate keeps the times
    /// ffmpeg counted. The bake's extraction takes them, each frame's own
    /// under a time base of a nanosecond
    #[test]
    fn a_scratch_ivf_whose_times_fit_no_frame_rate_keeps_the_times_ffmpeg_counted() {
        let ivf = |is_extraction| BakedIvf {
            path: "baked.ivf".into(),
            declared_rate: Some((24000, 1001)),
            is_extraction,
        };
        let film: Vec<u64> = (0..20).map(|frame| frame * 41_708_333).collect();
        // two parts joined. The second part starts 10 ms off the steps of
        // the first
        let joined: Vec<u64> = (film.iter().enumerate())
            .map(|(frame, &time)| if frame < 10 { time } else { time + 10_000_000 })
            .collect();

        assert!(ivf(false).takes_the_times(&film));
        assert!(!ivf(false).takes_the_times(&joined));
        assert!(ivf(true).takes_the_times(&joined));

        let mut writer = IvfWriter::new(std::io::Cursor::new(Vec::new()), IVF_HEADER).unwrap();
        for frame in 0..joined.len() as u64 {
            writer.write_frame(frame, &shown()).unwrap();
        }
        let mut file = writer.finish().unwrap();
        retime_ivf_frames(&mut file, Some((24000, 1001)), &joined).unwrap();
        file.set_position(0);
        let mut reader = IvfReader::new(file).unwrap();
        let header = reader.header();
        assert_eq!((header.rate, header.scale), (1_000_000_000, 1));
        let mut times = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            times.push(frame.time);
        }
        assert_eq!(times, joined);
    }

    #[test]
    fn a_baked_track_holds_its_composed_frames_dithered_to_10_bits_at_their_times_and_measured() {
        let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
        let dir = tempfile::tempdir().unwrap();
        let source = DualLayerSource::write(&ffmpeg, dir.path());
        let bake = lossless_bake(&source, dir.path(), true);

        let not_cancelled = AtomicBool::new(false);
        let x265 = cpu_x265();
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

    /// The bake of an MP4 copy of the layers encodes and measures the frames
    /// the bake of the Matroska source does, the EL's parameter sets in its
    /// samples or in its `hvcE`. Its frames take the times of the MP4's
    /// blocks, moved as the job moves them
    #[test]
    fn the_bake_of_an_mp4_copy_of_the_layers_is_the_bake_of_the_matroska_source() {
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let source = DualLayerSource::write(&ffmpeg, dir.path());
        let (not_cancelled, x265) = (AtomicBool::new(false), cpu_x265());
        // the frames decoded out of the bake's stream, its measurement and its
        // times file
        let baked_into = |name: &str, input: PathBuf, format: StreamFormat, moved_nanos: i64| {
            let out = dir.path().join(name);
            fs::create_dir(&out).unwrap();
            let bake = Bake {
                input,
                format,
                moved_nanos,
                ..lossless_bake(&source, &out, true)
            };
            let baked = bake_track(&bake, &ffmpeg, &x265, None, None, &|_| {}, &not_cancelled);
            assert_eq!(baked.unwrap().warnings, Vec::<String>::new(), "{name}");

            let path = |name: &str| out.join(name).to_string_lossy().into_owned();
            let (encoded, decoded) = (path("baked.hevc"), path("decoded.yuv"));
            let mut decode = vec!["-v", "error", "-i", &encoded];
            decode.extend(RAW_10_BIT_OUTPUT);
            decode.push(&decoded);
            run_tool(&ffmpeg, &decode);
            let measured = &bake.hdr10plus_measurement.as_ref().unwrap().files;
            (
                fs::read(&decoded).unwrap(),
                fs::read(&measured.json).unwrap(),
                fs::read_to_string(&bake.timestamps).unwrap(),
            )
        };
        let (frames, measured, _) =
            baked_into("matroska", source.path.clone(), StreamFormat::Matroska, 0);
        assert_eq!(frames.len(), FRAMES * frame_len(BL_SIZE.0, BL_SIZE.1));

        const MOVED_MILLIS: u64 = 40;
        let moved_nanos = (MOVED_MILLIS * NANOS_PER_MILLI) as i64;
        let moved = |time: &u64| (time / NANOS_PER_MILLI + MOVED_MILLIS).to_string();
        let moved_times: Vec<String> = ["# timestamp format v2".to_owned()]
            .into_iter()
            .chain(source.times.iter().map(moved))
            .collect();
        for el_sets in [ElParameterSets::InSamples, ElParameterSets::InHvce] {
            let name = format!("{el_sets:?}");
            let mp4 = source.write_mp4(dir.path(), &format!("{name}.mp4"), el_sets);
            let baked = baked_into(&name, mp4, StreamFormat::Mp4, moved_nanos);
            assert!(baked.0 == frames, "{name}: the frames differ");
            assert!(baked.1 == measured, "{name}: the measurements differ");
            assert_eq!(baked.2.lines().collect::<Vec<_>>(), moved_times, "{name}");
        }
    }

    #[test]
    fn a_measured_bake_whose_compose_fails_fails_as_the_compose() {
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let source = DualLayerSource::write(&ffmpeg, dir.path());
        let short_el = dir.path().join("short-el.mkv");
        source.write_without_last_el(&short_el);
        let not_cancelled = AtomicBool::new(false);
        let failure_text = |failed| match failed {
            Err(DecodeFailure::Pass(Failure::Stream(reason))) => reason,
            Err(DecodeFailure::Pass(failure)) => panic!("not a stream's failure: {failure:?}"),
            Err(DecodeFailure::Ffmpeg { errors, .. }) => panic!("ffmpeg failed: {errors:?}"),
            Ok(()) => panic!("the bake did not fail"),
        };

        // the compose alone
        let track = DecodedTrack {
            input: &short_el,
            ..source.track()
        };
        let mut taken = |_, _: &[u8]| Ok(());
        let composed = compose_track(
            &ffmpeg,
            &track,
            0,
            BL_SIZE,
            None,
            &not_cancelled,
            &|_| {},
            &mut taken,
        );
        let compose_failure = failure_text(composed.map(|_| ()));

        // the bake kills its encode once the compose fails. The compose says
        // why the bake stopped
        let bake = Bake {
            input: short_el.clone(),
            ..lossless_bake(&source, dir.path(), true)
        };
        let x265 = cpu_x265();
        let baked = bake_track(&bake, &ffmpeg, &x265, None, None, &|_| {}, &not_cancelled);
        assert_eq!(failure_text(baked.map(|_| ())), compose_failure);
    }

    #[test]
    fn a_bake_fails_as_the_first_of_its_parts_that_says_why_it_stopped() {
        let log_errors = VecDeque::from(["Conversion failed!".to_owned()]);
        let outcome = |ended: BakeEnded| match ended.outcome("video #0", &log_errors) {
            Ok((composed, received)) => {
                let measured = received.map(|received| received.frames.ok());
                format!("{} frames composed, {measured:?} measured", composed.frames)
            }
            Err(DecodeFailure::Pass(Failure::Stream(reason))) => reason,
            Err(DecodeFailure::Pass(failure)) => panic!("not a stream's failure: {failure:?}"),
            Err(DecodeFailure::Ffmpeg { code, errors }) => {
                format!("exit {code:?}: {}", errors.join(" / "))
            }
        };
        let ended = |composed, compose_killed, received, code| BakeEnded {
            composed,
            compose_killed,
            received,
            code,
        };
        let stream = |reason: &str| Failure::Stream(reason.to_owned());
        let composed = || {
            Ok(ComposedTrack {
                frames: 48,
                leading: 0,
                concealed: Vec::new(),
                software_fallback: false,
            })
        };
        let el_ended = || Err(DecodeFailure::Pass(stream("the EL ended")));
        let cut_short = |killed| {
            Some(ReceivedFrames {
                frames: Err(FramesFailure::Stream(stream("the last frame is cut short"))),
                killed,
            })
        };
        let measured = Some(ReceivedFrames {
            frames: Ok(48),
            killed: false,
        });
        let encode_failed = "exit Some(1): the encode of video #0 failed / Conversion failed!";

        // the bake killed the encode once the compose failed. The kill cut
        // short the frame the measurement read, and the measurement found the
        // encode still running and killed it too. The compose says why
        let killed_by_the_compose = ended(el_ended(), true, cut_short(true), Some(1));
        assert_eq!(outcome(killed_by_the_compose), "the EL ended");
        // an encode that exited on its own before the compose failed says
        // why in its log
        let exited = ended(el_ended(), false, cut_short(false), Some(1));
        assert_eq!(outcome(exited), encode_failed);
        // a measurement that failed, or that killed the encode, says why
        let killed_by_the_measurement = ended(composed(), false, cut_short(true), Some(1));
        assert_eq!(
            outcome(killed_by_the_measurement),
            "the last frame is cut short"
        );
        let receiver = Some(ReceivedFrames {
            frames: Err(FramesFailure::Receiver(stream("the GPU failed"))),
            killed: false,
        });
        assert_eq!(
            outcome(ended(composed(), false, receiver, Some(0))),
            "the GPU failed"
        );
        // then an encode that failed on its own, then the compose
        assert_eq!(
            outcome(ended(composed(), false, None, Some(1))),
            encode_failed
        );
        assert_eq!(
            outcome(ended(el_ended(), false, None, Some(0))),
            "the EL ended"
        );

        let done = ended(composed(), false, measured, Some(0));
        assert_eq!(outcome(done), "48 frames composed, Some(Some(48)) measured");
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
        let preset = args.iter().position(|arg| arg == "-preset:v:0").unwrap() + 1;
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
