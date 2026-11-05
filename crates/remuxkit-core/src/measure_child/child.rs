use std::collections::VecDeque;
use std::ffi::c_int;
use std::io::{self, Read, Write};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use remuxkit_ffmpeg::decode::{
    self, Codec, Container, DecodeError, DecodeStats, DecodedFrame, Decoder, DecoderConfig,
    FrameLayout,
};

use super::protocol::{
    ChildEvent, ChildFailure, ChildPhase, FRAMES_EVENT_STEP, MeasureSpec, MeasuredTrack,
};
use crate::backends::ffmpeg::{
    HardwareDecoder, KEPT_ERRORS, SOFTWARE_DECODER, error_message, names_only_null_context,
};
use crate::dovi::{Failure, StreamFormat};
use crate::hdr10plus_measure::{
    CPU_AFTER_GPU_FAILED, FrameMeasurement, FramePlanes, HELD_FRAMES, HeldFrame, MeasureFailure,
    MeasuringGpu, PlaneLayout, measuring_device_name, measuring_gpu,
};
use crate::spec::VideoCodec;

/// How many decoded frames wait between the decoder's thread and the
/// measurement's
const QUEUED_FRAMES: usize = 2;

/// How many frames the decoder's thread holds while it waits to queue one
const SENDING_FRAMES: usize = 1;

/// How long the child waits at most for its decoder to close. A decoder
/// closes in milliseconds. A decoder on a GPU that hung can wait in ffmpeg
/// for good, also as it closes
const DECODER_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// ffmpeg's last error lines, for the message of a failed decode. ffmpeg's
/// log is the whole process's
static ERROR_LINES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// The measuring child's work: measures the track of `spec` that `input`
/// gives, and writes each event to `events`. The last event is
/// `ChildEvent::Ended` or `ChildEvent::Failed`. Returns the child's exit
/// code. A failed write to `events` stops the work, since the parent is
/// gone then
pub(super) fn run_child_work(
    spec: &MeasureSpec,
    input: impl Read + Send + 'static,
    events: &mut impl Write,
) -> i32 {
    let mut send = |event| write_event(events, &event).map_err(|_| WorkStopped::ParentGone);
    let (ended, code) = match decode_and_measure(spec, input, &mut send) {
        Ok(track) => (ChildEvent::Ended(track), 0),
        Err(WorkStopped::Failed(failure)) => (ChildEvent::Failed(failure), 1),
        Err(WorkStopped::ParentGone) => return 1,
    };

    match write_event(events, &ended) {
        Ok(()) => code,
        Err(_) => 1,
    }
}

/// Why the child's work stopped
enum WorkStopped {
    Failed(ChildFailure),
    /// The events could not be written
    ParentGone,
}

/// Writes `event` as one line of JSON, and flushes it
pub(super) fn write_event(events: &mut impl Write, event: &ChildEvent) -> io::Result<()> {
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');
    events.write_all(&line)?;

    events.flush()
}

/// Decodes the track `input` gives on the decoder of `spec`, and measures
/// each frame. `send` takes each event but the last. The decoder and the
/// GPU kernel open on the first frame, each in a phase of its own, so a
/// crash names the half that crashed. A Vulkan decode shares the device of
/// the GPU that measures when `spec` lets it and the GPU can. That GPU is
/// then picked before the decoder opens
fn decode_and_measure(
    spec: &MeasureSpec,
    input: impl Read + Send + 'static,
    send: &mut dyn FnMut(ChildEvent) -> Result<(), WorkStopped>,
) -> Result<MeasuredTrack, WorkStopped> {
    if !decode::libraries_match_headers() {
        return Err(WorkStopped::Failed(ChildFailure::Refused(
            "the linked ffmpeg is not the version its headers name".to_owned(),
        )));
    }

    // the feed sends an MP4 track as a Matroska stream of its own
    let container = match spec.container {
        StreamFormat::Matroska | StreamFormat::Mp4 => Container::Matroska,
        StreamFormat::Raw => Container::Hevc,
        StreamFormat::Ivf => Container::Ivf,
    };
    let codec = match spec.codec {
        VideoCodec::Hevc => Codec::Hevc,
        VideoCodec::Av1 => Codec::Av1,
    };

    lock_error_lines().clear();
    decode::set_log(decode::LOG_WARNING, keep_error_line);

    let gpu_first =
        spec.share_gpu && (spec.hardware.as_ref()).is_some_and(|hardware| hardware.gpu().is_some());
    let picked_first = match gpu_first {
        true => pick_gpu_to_share(spec, send)?,
        false => None,
    };

    send(ChildEvent::Phase(ChildPhase::OpeningDecoder))?;
    let config = DecoderConfig {
        container,
        codec,
        hardware: (spec.hardware.as_ref()).map(HardwareDecoder::shim_device),
        filters: (!spec.filters.is_empty()).then(|| spec.filters.join(",")),
        frames_held: QUEUED_FRAMES + SENDING_FRAMES + HELD_FRAMES,
    };
    let opened = match picked_first.as_ref().and_then(MeasuringGpu::shared_gpu) {
        Some(shared) => shared.open_decoder(&config, input),
        None => Decoder::open(&config, input),
    };
    let (mut decoder, opened) = opened.map_err(decode_failure)?;
    let hardware = (spec.hardware.as_ref()).filter(|_| opened.device_error.is_none());
    let first = decoder.next_frame().map_err(decode_failure)?;
    // a hardware decoder that fails to start has fallen back to software by
    // the first frame
    let started_hardware = hardware.filter(|_| !decoder.stats().software_fallback);

    let decoder_name = match (&spec.hardware, started_hardware) {
        (_, Some(hardware)) => hardware.name.clone(),
        (Some(failed), None) => failed.fallback_name(),
        (None, None) => SOFTWARE_DECODER.to_owned(),
    };
    send(ChildEvent::Decoder(decoder_name))?;
    if let (Some(failed), None) = (&spec.hardware, started_hardware) {
        send(ChildEvent::Warning(failed.fallback_warning(&spec.name)))?;
    }

    let gpu = match gpu_first {
        true => picked_first,
        false => {
            send(ChildEvent::Phase(ChildPhase::PickingGpu))?;
            let gpu = measuring_gpu(hardware, &spec.decode_on);
            send_measuring_device(gpu.as_ref(), send)?;
            gpu
        }
    };
    let mut measuring = FrameMeasurement::new(&spec.name, spec.picture, gpu.as_ref());

    send(ChildEvent::Phase(ChildPhase::OpeningKernel))?;
    let mut count = 0;
    let mut gpu_fallback_sent = false;
    if let Some(first) = first {
        add_frame(&mut measuring, first)?;
        send_gpu_fallback(measuring.left_the_gpu(), &mut gpu_fallback_sent, send)?;
        count += 1;
    }

    send(ChildEvent::Phase(ChildPhase::Measuring))?;
    let (decoded_sent, decoded) = mpsc::sync_channel::<Decoded>(QUEUED_FRAMES);
    let (decoder_open, decoder_closed) = mpsc::channel();
    let decoding = thread::spawn(move || {
        // dropped once the decoder closed, also by a panic
        let _decoder_open = decoder_open;
        send_decoded(decoder, decoded_sent);
    });
    // dropped as the measurement ends, also by a panic
    let _decoder_thread = DecoderThread {
        thread: Some(decoding),
        closed: decoder_closed,
    };
    let (count, stats) =
        measure_frames(decoded, &mut measuring, count, &mut gpu_fallback_sent, send)?;

    let finished = measuring.finish().map_err(measure_failure)?;
    if let Some(warning) = finished.gpu_fallback {
        send_gpu_fallback(true, &mut gpu_fallback_sent, send)?;
        send(ChildEvent::Warning(warning))?;
    }

    Ok(MeasuredTrack {
        frames: count,
        scenes: finished.scenes,
        concealed: stats.decode_errors + stats.corrupt_frames,
    })
}

/// Picks the GPU that measures, before the decoder opens, for a Vulkan
/// decode on that GPU. A device opens on it for the decoder to share when
/// the GPU can. `None` leaves the measurement to the CPU
fn pick_gpu_to_share(
    spec: &MeasureSpec,
    send: &mut dyn FnMut(ChildEvent) -> Result<(), WorkStopped>,
) -> Result<Option<MeasuringGpu>, WorkStopped> {
    send(ChildEvent::Phase(ChildPhase::PickingGpu))?;
    let mut gpu = measuring_gpu(spec.hardware.as_ref(), &spec.decode_on);
    send_measuring_device(gpu.as_ref(), send)?;
    if let Some(gpu) = &mut gpu {
        send(ChildEvent::Phase(ChildPhase::SharingGpu))?;
        // a GPU that cannot share leaves the decoder a device of its own
        // TODO: the debug output says why a GPU did not share its device
        if gpu.share_with_decoder(spec.codec).is_ok() {
            send(ChildEvent::SharedGpu)?;
        }
    }

    Ok(gpu)
}

/// The thread that decodes, and closes the decoder as it ends. Dropping it
/// waits for that end, `DECODER_CLOSE_WAIT` at most. On Linux, the child's
/// exit can crash in the GPU's driver while the thread still closes the
/// decoder
struct DecoderThread {
    /// Taken by `Drop`
    thread: Option<thread::JoinHandle<()>>,
    /// Disconnected once the decoder closed
    closed: mpsc::Receiver<()>,
}

impl Drop for DecoderThread {
    /// Joins the thread once the decoder closed. A thread that takes longer
    /// stays detached
    fn drop(&mut self) {
        let closed = self.closed.recv_timeout(DECODER_CLOSE_WAIT);
        if let (Err(mpsc::RecvTimeoutError::Disconnected), Some(thread)) =
            (closed, self.thread.take())
        {
            let _ = thread.join();
        }
    }
}

/// Sends each frame `decoder` decodes through `decoded_sent`, then the
/// decode's end. Stops after a frame that fails, or once the receiver is
/// gone. Closes `decoder` as it returns
fn send_decoded(mut decoder: Decoder, decoded_sent: mpsc::SyncSender<Decoded>) {
    while let Some(received) = decoder.next_frame().transpose() {
        let failed = received.is_err();
        // the receiver is gone once the measurement stopped
        if decoded_sent.send(Decoded::Frame(received)).is_err() || failed {
            return;
        }
    }

    let _ = decoded_sent.send(Decoded::Ended(decoder.stats()));
}

/// What the decoder's thread sends the measuring thread
enum Decoded {
    Frame(Result<DecodedFrame, DecodeError>),
    /// The decode's end. The decoder closes after it
    Ended(DecodeStats),
}

/// Measures each frame `decoded` gives until the decode's end, and says how
/// far it got through `send`. `count` frames were measured before.
/// `gpu_fallback_sent` holds whether the parent was told of a GPU kernel
/// that failed. Returns how many frames were measured in all, with the
/// decode's statistics
fn measure_frames(
    decoded: mpsc::Receiver<Decoded>,
    measuring: &mut FrameMeasurement,
    mut count: u64,
    gpu_fallback_sent: &mut bool,
    send: &mut dyn FnMut(ChildEvent) -> Result<(), WorkStopped>,
) -> Result<(u64, DecodeStats), WorkStopped> {
    for sent in decoded {
        let frame = match sent {
            Decoded::Frame(frame) => frame.map_err(decode_failure)?,
            Decoded::Ended(stats) => return Ok((count, stats)),
        };
        add_frame(measuring, frame)?;
        send_gpu_fallback(measuring.left_the_gpu(), gpu_fallback_sent, send)?;

        count += 1;
        if count.is_multiple_of(FRAMES_EVENT_STEP) {
            send(ChildEvent::Frames(count))?;
        }
    }

    panic!("the decoder's thread ended before the decode did");
}

/// Tells the parent what measures: `gpu`, or the CPU when `gpu` is `None`
fn send_measuring_device(
    gpu: Option<&MeasuringGpu>,
    send: &mut dyn FnMut(ChildEvent) -> Result<(), WorkStopped>,
) -> Result<(), WorkStopped> {
    send(ChildEvent::MeasuringDevice {
        name: measuring_device_name(gpu),
        on_gpu: gpu.is_some(),
    })
}

/// Tells the parent once that the CPU kernel took over from a GPU kernel
/// that failed, when `fell_back` holds. `sent` holds whether it was told
fn send_gpu_fallback(
    fell_back: bool,
    sent: &mut bool,
    send: &mut dyn FnMut(ChildEvent) -> Result<(), WorkStopped>,
) -> Result<(), WorkStopped> {
    if *sent || !fell_back {
        return Ok(());
    }

    *sent = true;
    send(ChildEvent::MeasuringDevice {
        name: CPU_AFTER_GPU_FAILED.to_owned(),
        on_gpu: false,
    })
}

/// Measures `frame`, whose picture is in memory or in its decoder's image
fn add_frame(measuring: &mut FrameMeasurement, frame: DecodedFrame) -> Result<(), WorkStopped> {
    let added = match frame.layout() {
        FrameLayout::VulkanImage => measuring.add_image_frame(frame),
        FrameLayout::Planar | FrameLayout::P010 => measuring.add_held_frame(Box::new(frame)),
    };

    added.map_err(measure_failure)
}

/// ffmpeg's last error lines, also after a thread panicked with the lock
/// held
fn lock_error_lines() -> MutexGuard<'static, VecDeque<String>> {
    ERROR_LINES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps ffmpeg's error lines, the last `KEPT_ERRORS` of them, as a job's
/// errors. A line whose only context is `NULL` is left out. ffmpeg names so
/// a codec context without a codec, such as its AV1 parser's. The decoder
/// logs a line of its own for the fault. libdav1d's line names no cause
fn keep_error_line(level: c_int, line: &str) {
    if level > decode::LOG_ERROR || names_only_null_context(line) {
        return;
    }

    let mut lines = lock_error_lines();
    if lines.len() == KEPT_ERRORS {
        lines.pop_front();
    }
    lines.push_back(error_message(line));
}

/// The stop of a decode that failed with `error`
fn decode_failure(error: DecodeError) -> WorkStopped {
    let failure = match error {
        DecodeError::Read(error) => ChildFailure::Read {
            message: error.to_string(),
            code: error.raw_os_error(),
        },
        DecodeError::Ffmpeg(_) => ChildFailure::Decode {
            message: error.to_string(),
            errors: lock_error_lines().iter().cloned().collect(),
        },
    };

    WorkStopped::Failed(failure)
}

/// The stop of a measurement that failed with `failure`
fn measure_failure(failure: MeasureFailure) -> WorkStopped {
    let message = match failure {
        MeasureFailure::GpuLost(failure) => {
            return WorkStopped::Failed(ChildFailure::GpuLost(failure.to_string()));
        }
        MeasureFailure::Measure(Failure::Stream(message)) => message,
        MeasureFailure::Measure(Failure::Io(error)) => error.to_string(),
        MeasureFailure::Measure(Failure::Cancelled) => "the measurement was cancelled".to_owned(),
    };

    WorkStopped::Failed(ChildFailure::Measure(message))
}

impl HeldFrame for DecodedFrame {
    fn planes(&self) -> FramePlanes<'_> {
        let ((luma, luma_stride), (chroma, chroma_stride)) = (self.plane(0), self.plane(1));
        let (layout, (cr, cr_stride)) = match self.layout() {
            FrameLayout::Planar => (PlaneLayout::Planar, self.plane(2)),
            FrameLayout::P010 => (PlaneLayout::P010, (&[][..], 0)),
            FrameLayout::VulkanImage => unreachable!("a frame in an image is not held"),
        };

        FramePlanes {
            layout,
            size: (self.width(), self.height()),
            planes: [luma, chroma, cr],
            strides: [luma_stride, chroma_stride, cr_stride],
        }
    }
}
