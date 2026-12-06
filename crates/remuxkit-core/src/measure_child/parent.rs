use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::SELECTOR;
use super::protocol::{ChildEvent, ChildFailure, ChildPhase, MeasureSpec, MeasuredTrack, PROTOCOL};
use crate::backends::ffmpeg::{
    HardwareDecoder, KEPT_ERRORS, concealed_errors_warning, measured_leading_frames_warning,
};
use crate::backends::{blocking_selected_command, blocking_spawn_child};
use crate::dovi::Failure;
use crate::hdr10plus_measure::{Measurement, write_measured_scenes};
use crate::raw_frames::{
    FeedFailure, PictureCount, check_decoded_frames, feed, kill_at_cancel, kill_child, lock_child,
};
use crate::tools::DecodeOn;

/// How long a child may take to exit once it has sent its end event
const ENDED_CHILD_GRACE: Duration = Duration::from_secs(10);

/// How long the parent waits between two looks at an ended child
const EXIT_POLL: Duration = Duration::from_millis(20);

/// What a measurement in a child reports once its files are written
#[derive(Debug)]
pub(super) struct ChildMeasured {
    pub(super) warnings: Vec<String>,
}

/// Why a measurement in a child stopped short
#[derive(Debug)]
pub(super) enum ChildStopped {
    /// The parent's part failed: the feed, the frame count or the files
    Pass(Failure),
    /// The child said why it stopped
    Failed(ChildFailure),
    /// The child ended without saying why, as a crash ends it
    Crashed {
        /// The child's exit code. `None` when a signal ended it
        code: Option<i32>,
        /// The last phase the child reported
        phase: Option<ChildPhase>,
        /// Whether the decoder and the GPU kernel shared the GPU's device,
        /// or the child crashed opening it
        shared_gpu: bool,
        /// Whether the child said that a GPU kernel measured. `None` when it
        /// said nothing of it
        gpu_measured: Option<bool>,
        /// How many frames the child said it had measured
        frames: u64,
        /// The child's last lines on stderr
        lines: Vec<String>,
    },
}

impl From<Failure> for ChildStopped {
    fn from(failure: Failure) -> ChildStopped {
        ChildStopped::Pass(failure)
    }
}

/// What decodes a measuring child's track, and what measures it
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ChildRoute<'a> {
    /// `None` decodes in software
    pub(super) hardware: Option<&'a HardwareDecoder>,
    /// The pick the hardware decoder came from. It also picks the GPU that
    /// measures
    pub(super) decode_on: DecodeOn,
    /// Whether a Vulkan decode may share the measuring GPU's device
    pub(super) share_gpu: bool,
}

impl<'a> ChildRoute<'a> {
    /// The route of a measurement's first attempt. `hardware` decodes when
    /// it is set. `decode_on` picks the GPU that measures. A Vulkan decode
    /// may share that GPU's device
    pub(super) fn first_attempt(
        hardware: Option<&'a HardwareDecoder>,
        decode_on: &DecodeOn,
    ) -> ChildRoute<'a> {
        ChildRoute {
            hardware,
            decode_on: decode_on.clone(),
            share_gpu: true,
        }
    }

    /// The route with no device shared between the decoder and the GPU
    /// kernel
    pub(super) fn unshared(&self) -> ChildRoute<'a> {
        ChildRoute {
            share_gpu: false,
            ..self.clone()
        }
    }
}

/// What a child names for the job
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChildNamed {
    Decoder(String),
    MeasuringDevice(String),
}

/// Measures `measurement`'s track in a measuring child, and writes the
/// measurement's files. The child starts from `exe`, a remuxkit binary, and
/// decodes and measures on `route`. `named` receives how the job names the
/// decoder and the device that measures, as the child names them.
/// `progress` receives the share of the source fed. Once `cancel` is set,
/// the child is killed
pub(super) fn measure_in_child(
    exe: &Path,
    measurement: &Measurement,
    route: &ChildRoute<'_>,
    named: &mut dyn FnMut(ChildNamed),
    progress: &(dyn Fn(f32) + Sync),
    cancel: &AtomicBool,
) -> Result<ChildMeasured, ChildStopped> {
    let spec = child_spec(measurement, route);
    let mut command = blocking_selected_command(exe, SELECTOR);
    command.arg(serde_json::to_string(&spec).expect("a spec turns into JSON"));

    run_child(command, measurement, named, progress, cancel)
}

/// The spec of a measuring child that measures `measurement`'s track on
/// `route`
pub(super) fn child_spec(measurement: &Measurement, route: &ChildRoute<'_>) -> MeasureSpec {
    MeasureSpec {
        protocol: PROTOCOL,
        name: measurement.name.clone(),
        container: measurement.format,
        codec: measurement.codec,
        filters: measurement.filters.clone(),
        picture: measurement.picture,
        hardware: route.hardware.cloned(),
        decode_on: route.decode_on.clone(),
        share_gpu: route.share_gpu,
    }
}

/// Runs `command`, a measuring child of `measurement`'s track. It feeds the
/// track, and writes the measurement's files. `named` receives how the job
/// names the decoder and the device that measures. `progress` receives the
/// share of the source fed. Once `cancel` is set, the child is killed
pub(super) fn run_child(
    mut command: Command,
    measurement: &Measurement,
    named: &mut dyn FnMut(ChildNamed),
    progress: &(dyn Fn(f32) + Sync),
    cancel: &AtomicBool,
) -> Result<ChildMeasured, ChildStopped> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = blocking_spawn_child(&mut command)
        .map_err(|e| Failure::Stream(format!("the measuring child could not be started: {e}")))?;
    let stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let child = Mutex::new(child);
    let track = measurement.decoded_track();

    let (measuring, measure_ended) = mpsc::channel::<()>();
    let (fed, lines, events) = thread::scope(|scope| {
        let child = &child;
        scope.spawn(move || kill_at_cancel(child, cancel, &measure_ended));
        let feeder = scope.spawn(move || {
            let fed = feed(&track, stdin, progress);
            // a source that cannot be fed whole is not measured to its end
            if let Err(FeedFailure::Source(_)) = fed {
                kill_child(child);
            }
            fed
        });
        let lines = scope.spawn(move || last_lines(stderr));
        // dropped when the measurement ends, also by a panic. That ends the
        // watcher
        let _measuring = measuring;

        let events = read_events(stdout, named);
        // a driver can hang a child's exit
        if events.ended.is_some() {
            kill_unless_exited(child, ENDED_CHILD_GRACE);
        }
        let fed = feeder.join().expect("the feeder does not panic");
        let lines = lines.join().expect("the stderr reader does not panic");
        (fed, lines, events)
    });

    let code = lock_child(&child).wait().map_err(Failure::from)?.code();
    if cancel.load(Relaxed) {
        return Err(Failure::Cancelled.into());
    }

    finish_child(measurement, fed, events, ChildExit { code, lines })
}

/// Kills `child` unless it exits within `grace`
fn kill_unless_exited(child: &Mutex<Child>, grace: Duration) {
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !matches!(lock_child(child).try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(EXIT_POLL);
    }

    kill_child(child);
}

/// How a child process ended
pub(super) struct ChildExit {
    /// The child's exit code. `None` when a signal ended it
    pub(super) code: Option<i32>,
    /// The child's last lines on stderr
    pub(super) lines: Vec<String>,
}

/// Checks the frames a child measured of `measurement`'s track against the
/// pictures fed, and writes the measurement's files. `fed` is how the feed
/// ended. `events` are what the child said. `exit` is how it ended
pub(super) fn finish_child(
    measurement: &Measurement,
    fed: Result<PictureCount, FeedFailure>,
    events: ChildEvents,
    exit: ChildExit,
) -> Result<ChildMeasured, ChildStopped> {
    let name = &measurement.name;
    if let Err(FeedFailure::Source(failure)) = fed {
        return Err(failure.into());
    }

    let measured = match events.ended {
        Some(Ok(measured)) => measured,
        Some(Err(failure)) => return Err(ChildStopped::Failed(failure)),
        None => {
            return Err(ChildStopped::Crashed {
                code: exit.code,
                phase: events.phase,
                shared_gpu: events.shared_gpu(),
                gpu_measured: events.gpu_measured,
                frames: events.frames,
                lines: exit.lines.into_iter().chain(events.stray_lines).collect(),
            });
        }
    };
    let count = check_decoded_frames(name, fed, measured.frames)?;

    write_measured_scenes(name, &measurement.files, measured.scenes, count.leading)?;
    let concealed = concealed_errors_warning(measured.concealed);
    let concealed = concealed.map(|warning| format!("{name}: {warning}"));
    let leading = (count.leading > 0).then(|| measured_leading_frames_warning(name, count.leading));

    Ok(ChildMeasured {
        warnings: (concealed.into_iter())
            .chain(events.warnings)
            .chain(leading)
            .chain(count.read_warnings)
            .collect(),
    })
}

/// What a child said through its events
#[derive(Default)]
pub(super) struct ChildEvents {
    /// The child's end: its measured track, or why it failed
    ended: Option<Result<MeasuredTrack, ChildFailure>>,
    /// The last phase the child reported
    phase: Option<ChildPhase>,
    /// Whether the child said that the decoder and the GPU kernel share the
    /// GPU's device
    shared_gpu: bool,
    /// Whether the child said that a GPU kernel measured. It stays true once
    /// the CPU kernel takes over
    gpu_measured: Option<bool>,
    /// How many frames the child said it had measured
    frames: u64,
    warnings: Vec<String>,
    /// The last lines that are not events. A crash's report shows them
    stray_lines: VecDeque<String>,
}

impl ChildEvents {
    /// Whether the child's decoder and GPU kernel shared the GPU's device,
    /// or the child stopped opening it
    pub(super) fn shared_gpu(&self) -> bool {
        self.shared_gpu || self.phase == Some(ChildPhase::SharingGpu)
    }
}

/// Reads a child's events off `stdout` until its end event, or until the
/// child closes it. `named` receives how the job names the decoder and the
/// device that measures. The child points its own stdout at stderr. Only a
/// stray write to its events handle makes a line that is not an event
pub(super) fn read_events(stdout: impl Read, named: &mut dyn FnMut(ChildNamed)) -> ChildEvents {
    let mut events = ChildEvents::default();
    let lines = BufReader::new(stdout).split(b'\n').map_while(Result::ok);
    for line in lines {
        match serde_json::from_slice::<ChildEvent>(&line) {
            Ok(ChildEvent::Decoder(name)) => named(ChildNamed::Decoder(name)),
            Ok(ChildEvent::MeasuringDevice { name, on_gpu }) => {
                events.gpu_measured = Some(on_gpu || events.gpu_measured == Some(true));
                named(ChildNamed::MeasuringDevice(name));
            }
            Ok(ChildEvent::Phase(phase)) => events.phase = Some(phase),
            Ok(ChildEvent::SharedGpu) => events.shared_gpu = true,
            Ok(ChildEvent::Frames(frames)) => events.frames = frames,
            Ok(ChildEvent::Warning(warning)) => events.warnings.push(warning),
            Ok(ChildEvent::Ended(measured)) => {
                events.ended = Some(Ok(measured));
                break;
            }
            Ok(ChildEvent::Failed(failure)) => {
                events.ended = Some(Err(failure));
                break;
            }
            Err(_) => keep_last(&mut events.stray_lines, &line),
        }
    }

    events
}

/// Keeps `line` among `lines`, the last `KEPT_ERRORS` ones
fn keep_last(lines: &mut VecDeque<String>, line: &[u8]) {
    if lines.len() == KEPT_ERRORS {
        lines.pop_front();
    }
    lines.push_back(String::from_utf8_lossy(line).trim_end().to_owned());
}

/// The last `KEPT_ERRORS` lines of a child's `stderr`, read until the child
/// closes it
fn last_lines(stderr: impl Read) -> Vec<String> {
    let mut lines = VecDeque::new();
    for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
        keep_last(&mut lines, &line);
    }

    lines.into()
}
