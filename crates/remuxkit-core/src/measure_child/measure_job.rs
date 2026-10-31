use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::Ordering::Relaxed;

use super::parent::{ChildMeasured, ChildNamed, ChildRoute, ChildStopped, measure_in_child};
use super::protocol::{ChildFailure, ChildPhase, FRAMES_EVENT_STEP};
use crate::backends::ffmpeg::hardware_decoder;
use crate::dovi;
use crate::hdr10plus_measure::Measurement;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::tools::{DecodeOn, ToolProgram};

/// The measurement of `measurement`'s track as a job's work. A measuring
/// child of the binary that carries `ffmpeg` decodes on the decoder that
/// `hardware_decoder` picks by `decode_on` for the track's codec. It
/// measures on the GPU that `decode_on` picks. The job names both. A child
/// that crashes runs once more, with what crashed moved to the CPU. A child
/// that crashed or lost its frames on a device it shared runs once more
/// without sharing
pub(crate) fn run_measurement(
    measurement: &Measurement,
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    let name = &measurement.name;
    let failed = |error| JobError::Measure {
        errors: vec![error],
    };
    let ToolProgram::Linked { exe, .. } = ffmpeg else {
        let unlinked = format!("the measurement of {name} needs remuxkit's linked ffmpeg");
        return Err(failed(unlinked));
    };
    let codecs = [measurement.codec];
    let hardware =
        hardware_decoder(ffmpeg, decode_on, &codecs, sink.cancel()).map_err(|reason| {
            // a probe that a cancel stopped fails too
            match sink.cancel().load(Relaxed) {
                true => JobError::Cancelled,
                false => failed(format!("the decode of {name}: {reason}")),
            }
        })?;

    let attempt = |route: &ChildRoute<'_>| {
        let mut named = |name| match name {
            ChildNamed::Decoder(decoder) => sink.decoder(decoder),
            ChildNamed::MeasuringDevice(device) => sink.measuring_device(device),
        };
        let progress = |share| sink.progress(share);
        let cancel = sink.cancel();
        // the job would report a panic as a failed conversion
        panic::catch_unwind(AssertUnwindSafe(|| {
            measure_in_child(exe, measurement, route, &mut named, &progress, cancel)
        }))
        .unwrap_or_else(|_| {
            let panicked = format!("the measurement of {name} panicked");
            Err(ChildStopped::Pass(dovi::Failure::Stream(panicked)))
        })
    };
    let cancelled = || sink.cancel().load(Relaxed);
    let route = ChildRoute::first_attempt(hardware.as_ref(), decode_on);
    let measured = measure_with_rerun(name, &route, cancelled, attempt);

    match measured {
        Ok(ChildMeasured { warnings }) => Ok(dovi::job_outcome(warnings, sink)),
        Err(stopped) => Err(job_error(name, stopped, sink)),
    }
}

/// The measurement of the track `name` by `attempt`, run on `route`. A
/// child that crashed or lost its frames on a device it shared runs again
/// without sharing. A child that crashes otherwise runs again once, with
/// the halves that ran off the CPU moved to the CPU. The reruns' warnings
/// come first.
/// No rerun follows once `cancelled` holds
fn measure_with_rerun<'a>(
    name: &str,
    route: &ChildRoute<'a>,
    cancelled: impl Fn() -> bool,
    mut attempt: impl FnMut(&ChildRoute<'a>) -> Result<ChildMeasured, ChildStopped>,
) -> Result<ChildMeasured, ChildStopped> {
    let mut route = route.clone();
    let mut rerun_warnings = Vec::new();
    let mut moved_to_the_cpu = false;
    loop {
        let measured = attempt(&route);
        if cancelled() {
            return with_warnings_first(measured, rerun_warnings);
        }

        let (rerun_route, warning) = match &measured {
            Err(ChildStopped::Failed(ChildFailure::GpuLost(failure))) => {
                let warning = format!(
                    "{name}: the GPU could not measure the frames the decoder left on it \
                     ({failure}), and the measurement ran again {UNSHARED}"
                );
                (route.unshared(), warning)
            }
            &Err(ChildStopped::Crashed {
                code,
                phase,
                shared_gpu: true,
                frames,
                ..
            }) => {
                let warning = crash_rerun_warning(name, code, phase, frames, UNSHARED);
                (route.unshared(), warning)
            }
            &Err(ChildStopped::Crashed {
                code,
                phase,
                gpu_measured,
                frames,
                ..
            }) if !moved_to_the_cpu => {
                moved_to_the_cpu = true;
                let crashed = CrashedHalves::of(phase, gpu_measured, &route);
                let warning = crash_rerun_warning(name, code, phase, frames, crashed.ran_again());
                (crashed.moved_to_the_cpu(&route), warning)
            }
            _ => return with_warnings_first(measured, rerun_warnings),
        };
        // a rerun with nothing moved would end as this attempt did
        if rerun_route == route {
            return with_warnings_first(measured, rerun_warnings);
        }

        rerun_warnings.push(warning);
        route = rerun_route;
    }
}

/// `measured`, with `rerun_warnings` before its own warnings
fn with_warnings_first(
    measured: Result<ChildMeasured, ChildStopped>,
    rerun_warnings: Vec<String>,
) -> Result<ChildMeasured, ChildStopped> {
    measured.map(|ChildMeasured { warnings }| ChildMeasured {
        warnings: rerun_warnings.into_iter().chain(warnings).collect(),
    })
}

/// How a rerun's warning says that the decoder kept its frames apart from
/// the GPU kernel's device
const UNSHARED: &str = "with the frames passed through memory";

/// What a crashed child's rerun moves to the CPU, and where the child
/// measured
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CrashedHalves {
    decoder: bool,
    gpu_kernel: bool,
    /// Whether the child said that no GPU kernel measured
    measured_on_cpu: bool,
}

impl CrashedHalves {
    /// The halves that ran off the CPU when a child on `route` crashed in
    /// `phase`. Both ran when the child reported no phase, crashed while it
    /// measured, or crashed opening the device they share. The decoder ran
    /// off the CPU when `route` asked for a hardware decoder. Its device
    /// stays open when ffmpeg leaves it. A GPU kernel ran when
    /// `gpu_measured` says so. Without a word from the child, it ran
    /// where `route` put it
    fn of(
        phase: Option<ChildPhase>,
        gpu_measured: Option<bool>,
        route: &ChildRoute<'_>,
    ) -> CrashedHalves {
        let (decoder_ran, gpu_kernel_ran) = match phase {
            Some(ChildPhase::OpeningDecoder) => (true, false),
            Some(ChildPhase::PickingGpu | ChildPhase::OpeningKernel) => (false, true),
            Some(ChildPhase::SharingGpu | ChildPhase::Measuring) | None => (true, true),
        };
        let gpu_kernel_off = gpu_measured.unwrap_or(route.decode_on != DecodeOn::Cpu);

        CrashedHalves {
            decoder: decoder_ran && route.hardware.is_some(),
            gpu_kernel: gpu_kernel_ran && gpu_kernel_off,
            measured_on_cpu: gpu_measured == Some(false),
        }
    }

    /// `route` with the halves that crashed moved to the CPU. A decoder
    /// that moves leaves the measurement where it ran
    fn moved_to_the_cpu<'a>(self, route: &ChildRoute<'a>) -> ChildRoute<'a> {
        let rerun_measures_on_cpu = self.gpu_kernel || (self.decoder && self.measured_on_cpu);

        ChildRoute {
            hardware: route.hardware.filter(|_| !self.decoder),
            decode_on: match rerun_measures_on_cpu {
                true => DecodeOn::Cpu,
                false => route.decode_on.clone(),
            },
            share_gpu: route.share_gpu,
        }
    }

    /// How a rerun's warning says what moved to the CPU
    fn ran_again(self) -> &'static str {
        match (self.decoder, self.gpu_kernel) {
            (true, false) => "decoding on the CPU",
            (false, true) => "measuring on the CPU",
            _ => "decoding and measuring on the CPU",
        }
    }
}

/// The warning of a measurement of the track `name` that ran again
/// `ran_again`, after its child crashed with `code` in `phase`, `frames`
/// frames in
fn crash_rerun_warning(
    name: &str,
    code: Option<i32>,
    phase: Option<ChildPhase>,
    frames: u64,
    ran_again: &str,
) -> String {
    let exit = match code {
        Some(code) => format!("exit code {code}"),
        None => "a signal".to_owned(),
    };

    format!(
        "{name}: the measurement crashed {} ({exit}), and ran again {ran_again}",
        crash_point(phase, frames)
    )
}

/// Where a child that reported `phase`, `frames` frames in, crashed
fn crash_point(phase: Option<ChildPhase>, frames: u64) -> String {
    match phase {
        None => "as it started".to_owned(),
        Some(ChildPhase::OpeningDecoder) => "opening the decoder".to_owned(),
        Some(ChildPhase::PickingGpu) => "picking the GPU".to_owned(),
        Some(ChildPhase::SharingGpu) => "opening the GPU for the decoder".to_owned(),
        Some(ChildPhase::OpeningKernel) => "opening the GPU".to_owned(),
        Some(ChildPhase::Measuring) if frames == 0 => {
            format!("within its first {FRAMES_EVENT_STEP} frames")
        }
        Some(ChildPhase::Measuring) => format!("after at least {frames} frames"),
    }
}

/// The job's error of a measurement of the track `name` that stopped short
fn job_error(name: &str, stopped: ChildStopped, sink: &Sink) -> JobError {
    match stopped {
        ChildStopped::Pass(failure) => match dovi::job_error(failure, sink) {
            JobError::Conversion { errors } => JobError::Measure { errors },
            JobError::ConversionIo(error) => JobError::MeasureIo(error),
            error => error,
        },
        ChildStopped::Failed(ChildFailure::Read { message, code }) => {
            let error =
                code.map_or_else(|| io::Error::other(message), io::Error::from_raw_os_error);
            JobError::MeasureIo(error)
        }
        ChildStopped::Failed(ChildFailure::Decode { message, errors }) => {
            let failed = format!("the decode of {name} failed: {message}");
            JobError::Measure {
                errors: std::iter::once(failed).chain(errors).collect(),
            }
        }
        ChildStopped::Failed(
            ChildFailure::Refused(message)
            | ChildFailure::Measure(message)
            | ChildFailure::GpuLost(message),
        ) => JobError::Measure {
            errors: vec![message],
        },
        ChildStopped::Crashed {
            code,
            phase,
            frames,
            lines,
            ..
        } => {
            let ended = format!(
                "the measurement of {name} crashed {}",
                crash_point(phase, frames)
            );
            JobError::Failed {
                code,
                errors: std::iter::once(ended).chain(lines).collect(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::ffmpeg::HardwareDecoder;
    use crate::dovi::Failure;
    use crate::local;

    #[test]
    fn a_rerun_says_where_the_child_crashed_and_what_moved() {
        let hardware = HardwareDecoder::unopened_vulkan();
        let on_gpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Default);
        let phase = Some(ChildPhase::Measuring);
        let both = CrashedHalves::of(phase, None, &on_gpu).ran_again();
        let warning = crash_rerun_warning("video #0", Some(3), phase, 300, both);

        assert_eq!(
            warning,
            "video #0: the measurement crashed after at least 300 frames (exit code 3), and ran \
             again decoding and measuring on the CPU"
        );
    }

    /// A child's end without its end event, in `phase`. `shared_gpu` says
    /// whether its decoder and its GPU kernel shared the GPU's device
    fn crashed_in(phase: ChildPhase, shared_gpu: bool) -> ChildStopped {
        crashed_saying(phase, shared_gpu, None)
    }

    /// A crash in `phase` of a child that said `gpu_measured` of its GPU
    /// kernel
    fn crashed_saying(
        phase: ChildPhase,
        shared_gpu: bool,
        gpu_measured: Option<bool>,
    ) -> ChildStopped {
        ChildStopped::Crashed {
            code: Some(3),
            phase: Some(phase),
            shared_gpu,
            gpu_measured,
            frames: 0,
            lines: Vec::new(),
        }
    }

    /// The routes of the attempts `measure_with_rerun` makes when the
    /// first, on `route`, stops with `first`. Returns them with the
    /// measurement's result
    fn attempts_after<'a>(
        route: &ChildRoute<'a>,
        first: ChildStopped,
        cancelled: bool,
    ) -> (Vec<ChildRoute<'a>>, Result<ChildMeasured, ChildStopped>) {
        attempts_stopping(route, vec![first], cancelled)
    }

    /// The routes of the attempts `measure_with_rerun` makes on `route`
    /// when the first attempts stop with `stops`, one each. A later attempt
    /// measures. Returns them with the measurement's result
    fn attempts_stopping<'a>(
        route: &ChildRoute<'a>,
        stops: Vec<ChildStopped>,
        cancelled: bool,
    ) -> (Vec<ChildRoute<'a>>, Result<ChildMeasured, ChildStopped>) {
        let mut stops = stops.into_iter();
        let mut attempts = Vec::new();
        let attempt = |route: &ChildRoute<'a>| {
            attempts.push(route.clone());
            match stops.next() {
                Some(stopped) => Err(stopped),
                None => Ok(ChildMeasured {
                    warnings: vec!["video #0: a warning".to_owned()],
                }),
            }
        };
        let measured = measure_with_rerun("video #0", route, || cancelled, attempt);

        (attempts, measured)
    }

    #[test]
    fn a_crash_reruns_with_what_crashed_on_the_cpu() {
        let hardware = HardwareDecoder::unopened_vulkan();
        let on_gpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Default);
        let crashed = |phase| attempts_after(&on_gpu, crashed_in(phase, false), false);
        let moved = |hardware, decode_on| ChildRoute {
            hardware,
            decode_on,
            ..on_gpu.clone()
        };

        let (attempts, measured) = crashed(ChildPhase::OpeningDecoder);
        assert_eq!(attempts, [on_gpu.clone(), moved(None, DecodeOn::Default)]);
        let warnings = measured.unwrap().warnings;
        assert!(
            warnings[0].contains("ran again decoding on the CPU"),
            "{warnings:?}"
        );
        assert_eq!(warnings[1], "video #0: a warning");

        let (attempts, _) = crashed(ChildPhase::OpeningKernel);
        assert_eq!(attempts[1], moved(Some(&hardware), DecodeOn::Cpu));

        let (attempts, _) = crashed(ChildPhase::Measuring);
        assert_eq!(attempts[1], moved(None, DecodeOn::Cpu));
    }

    #[test]
    fn a_crash_or_a_lost_gpu_on_a_shared_device_reruns_without_sharing() {
        let hardware = HardwareDecoder::unopened_vulkan();
        let on_gpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Default);
        let unshared = [on_gpu.clone(), on_gpu.unshared()];

        let (attempts, measured) =
            attempts_after(&on_gpu, crashed_in(ChildPhase::Measuring, true), false);
        assert_eq!(attempts, unshared);
        assert_eq!(
            measured.unwrap().warnings[0],
            "video #0: the measurement crashed within its first 100 frames (exit code 3), and \
             ran again with the frames passed through memory"
        );

        let lost = ChildStopped::Failed(ChildFailure::GpuLost(
            "the GPU's device was lost".to_owned(),
        ));
        let (attempts, measured) = attempts_after(&on_gpu, lost, false);
        assert_eq!(attempts, unshared);
        assert_eq!(
            measured.unwrap().warnings[0],
            "video #0: the GPU could not measure the frames the decoder left on it (the GPU's \
             device was lost), and the measurement ran again with the frames passed through memory"
        );
    }

    #[test]
    fn a_crash_without_sharing_after_one_with_it_moves_what_crashed_to_the_cpu() {
        let hardware = HardwareDecoder::unopened_vulkan();
        let on_gpu = ChildRoute::first_attempt(Some(&hardware), &DecodeOn::Default);
        let stops = vec![
            crashed_in(ChildPhase::Measuring, true),
            crashed_in(ChildPhase::OpeningKernel, false),
            crashed_in(ChildPhase::OpeningDecoder, false),
        ];

        let (attempts, measured) = attempts_stopping(&on_gpu, stops, false);

        let on_cpu = ChildRoute {
            decode_on: DecodeOn::Cpu,
            ..on_gpu.unshared()
        };
        assert_eq!(attempts, [on_gpu.clone(), on_gpu.unshared(), on_cpu]);
        let Err(ChildStopped::Crashed { phase, .. }) = measured else {
            panic!("the measurement did not end with the third crash: {measured:?}");
        };
        assert_eq!(phase, Some(ChildPhase::OpeningDecoder));
    }

    #[test]
    fn a_crash_with_nothing_to_move_or_after_a_cancel_runs_once() {
        let on_cpu = ChildRoute::first_attempt(None, &DecodeOn::Cpu);
        let crashed = crashed_in(ChildPhase::Measuring, false);
        let (attempts, measured) = attempts_after(&on_cpu, crashed, false);
        assert_eq!(attempts.len(), 1);
        assert!(matches!(measured, Err(ChildStopped::Crashed { .. })));

        let on_gpu = ChildRoute::first_attempt(None, &DecodeOn::Default);
        let crashed = crashed_in(ChildPhase::Measuring, true);
        let (attempts, _) = attempts_after(&on_gpu, crashed, true);
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn a_crash_moves_only_what_ran_off_the_cpu() {
        // a software decode that the CPU kernel measured has nothing to move
        let by_default = ChildRoute::first_attempt(None, &DecodeOn::Default);
        let crashed = crashed_saying(ChildPhase::Measuring, false, Some(false));
        let (attempts, measured) = attempts_after(&by_default, crashed, false);
        assert_eq!(attempts.len(), 1);
        assert!(matches!(measured, Err(ChildStopped::Crashed { .. })));

        // a GPU kernel that measured before the CPU kernel took over moves
        let crashed = crashed_saying(ChildPhase::Measuring, false, Some(true));
        let (attempts, _) = attempts_after(&by_default, crashed, false);
        let on_cpu = ChildRoute {
            decode_on: DecodeOn::Cpu,
            ..by_default.clone()
        };
        assert_eq!(attempts, [by_default, on_cpu]);

        // a hardware decode that the CPU kernel measured moves its decoder
        // alone, and the CPU kernel goes on measuring
        let hardware = HardwareDecoder::unopened_vulkan();
        let igpu = DecodeOn::Gpu("Integrated GPU".to_owned());
        let on_igpu = ChildRoute::first_attempt(Some(&hardware), &igpu);
        let crashed = crashed_saying(ChildPhase::Measuring, false, Some(false));
        let (attempts, measured) = attempts_after(&on_igpu, crashed, false);
        let on_cpu = ChildRoute {
            hardware: None,
            decode_on: DecodeOn::Cpu,
            ..on_igpu.clone()
        };
        assert_eq!(attempts, [on_igpu, on_cpu]);
        let warnings = measured.unwrap().warnings;
        assert!(
            warnings[0].contains("ran again decoding on the CPU"),
            "{warnings:?}"
        );
    }

    /// The job's error of a measurement of `video #0` that stopped with
    /// `stopped`
    async fn job_error_of(stopped: ChildStopped) -> JobError {
        let job = local::spawn(move |sink| Err(job_error("video #0", stopped, sink)));

        job.handle.wait().await.unwrap_err()
    }

    #[tokio::test]
    async fn a_stopped_child_fails_the_job_as_its_stop_says() {
        let decode = ChildFailure::Decode {
            message: "Invalid data found when processing input".to_owned(),
            errors: vec!["[hevc] [error] no frame".to_owned()],
        };
        let failed = job_error_of(ChildStopped::Failed(decode)).await;
        let JobError::Measure { errors } = failed else {
            panic!("the decode failed otherwise: {failed:?}");
        };
        assert_eq!(
            errors,
            [
                "the decode of video #0 failed: Invalid data found when processing input",
                "[hevc] [error] no frame"
            ]
        );

        let missing = io::Error::from(io::ErrorKind::NotFound);
        let unread = job_error_of(ChildStopped::Pass(Failure::Io(missing))).await;
        assert!(matches!(unread, JobError::MeasureIo(_)), "{unread:?}");

        let crashed = ChildStopped::Crashed {
            code: Some(3),
            phase: Some(ChildPhase::PickingGpu),
            shared_gpu: false,
            gpu_measured: None,
            frames: 0,
            lines: vec!["a driver's last words".to_owned()],
        };
        let failed = job_error_of(crashed).await;
        let JobError::Failed { code, errors } = failed else {
            panic!("the crash failed otherwise: {failed:?}");
        };
        assert_eq!(code, Some(3));
        assert_eq!(
            errors,
            [
                "the measurement of video #0 crashed picking the GPU",
                "a driver's last words"
            ]
        );
    }
}
