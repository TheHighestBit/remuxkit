use std::cmp::Ordering;
use std::time::{Duration, Instant};

use crate::changes::{Change, changes};
use crate::chapter_file::ChapterFiles;
use crate::error::Error;
use crate::estimate::{Estimate, estimate};
use crate::job::{JobEvent, JobReport, Verification};
use crate::ops::compile;
use crate::ops::graph::anchor;
use crate::probe::{self, MediaInfo};
use crate::spec::{
    HdrMetadataFiles, RemuxSpec, SpecError, read_chapter_files, read_hdr_metadata_files,
};
use crate::tools::Tools;
use crate::warnings::{Warning, warnings};

/// What planning needs besides the spec. `StepContext` is what a running
/// step needs
#[derive(Debug, Clone, Default)]
pub struct PlanContext {
    /// One probe per source, the input's first
    pub sources: Vec<MediaInfo>,
    /// What each HDR metadata file the spec names holds
    pub files: HdrMetadataFiles,
    /// What each chapter file the spec names holds
    pub chapter_files: ChapterFiles,
}

impl PlanContext {
    /// Every source of `spec` probed, and every metadata file and chapter
    /// file it names read
    pub async fn read(tools: &Tools, spec: &RemuxSpec) -> Result<PlanContext, Error> {
        let mut sources = Vec::new();
        for source in spec.sources() {
            sources.push(probe::probe_with(tools, source).await?);
        }
        // a read that panicked leaves its file unread, which `validate`
        // reports
        let (files, chapter_files) = tokio::task::spawn_blocking({
            let spec = spec.clone();
            move || (read_hdr_metadata_files(&spec), read_chapter_files(&spec))
        })
        .await
        .unwrap_or_default();

        Ok(PlanContext {
            sources,
            files,
            chapter_files,
        })
    }
}

/// What a spec will do and how, for a frontend to show before it runs
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Output vs source: what will differ
    pub changes: Vec<Change>,
    pub steps: Vec<StepInfo>,
    pub estimate: Estimate,
    /// Why this cannot run yet; empty = runnable
    pub errors: Vec<SpecError>,
    /// Potential issues that won't stop the remux but may be worth addressing
    pub warnings: Vec<Warning>,
}

/// One tool run of the job
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepInfo {
    pub title: String,
    /// What the step does while it runs, in lower case: `generating`
    pub verb: &'static str,
    pub kind: StepKind,
    /// Whether cancel may kill the tool mid-run
    pub interruptible: bool,
}

/// What a step does, for a frontend's wording
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Extract,
    Transform,
    Remux,
    EditInPlace,
}

/// Where a step of a job is. A step the job never reached is `Pending`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Done,
    Running,
    Failed,
    Pending,
}

/// The steps of one job
#[derive(Debug, Clone)]
pub struct JobSteps {
    steps: Vec<StepInfo>,
    phase: Phase,
    /// How the job ended. `None` while it runs
    ended: Option<Ending>,
    /// How long each step took, in plan order
    took: Vec<Option<Duration>>,
    /// What decoded each step's picture, for the steps that decode one
    decoders: Vec<Option<String>>,
    /// What measured each step's HDR10+, for the steps that measure it
    measuring_devices: Vec<Option<String>>,
    /// What encoded each step's picture, for the steps that encode one
    encoders: Vec<Option<String>>,
    verify_took: Option<Duration>,
    /// When the running step or the verify began
    since: Option<Instant>,
    /// The share of the running step done, as it last reported
    progress: Option<f32>,
}

/// What the driver does, in this order
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Probing and validating the sources, before the first step
    Preparing,
    /// Running the step at this index
    Step(usize),
    /// Verifying what the steps wrote
    Verifying,
}

/// How the phase a job ended in came out
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The phase ran to its end
    Finished,
    Failed,
}

impl JobSteps {
    /// `steps` before the job has started any of them
    pub fn new(steps: Vec<StepInfo>) -> JobSteps {
        JobSteps {
            took: vec![None; steps.len()],
            decoders: vec![None; steps.len()],
            measuring_devices: vec![None; steps.len()],
            encoders: vec![None; steps.len()],
            steps,
            phase: Phase::Preparing,
            ended: None,
            verify_took: None,
            since: None,
            progress: None,
        }
    }

    /// Follows `event`, which arrived at `now`. A step that starts ends the
    /// one before it. The verify ends the last step
    pub fn event(&mut self, event: &JobEvent, now: Instant) {
        if self.ended.is_some() {
            return;
        }

        match *event {
            JobEvent::Step(step) if step < self.steps.len() => self.enter(Phase::Step(step), now),
            JobEvent::Verifying => self.enter(Phase::Verifying, now),
            JobEvent::Progress(share) => {
                if matches!(self.phase, Phase::Step(_)) {
                    self.progress = Some(share);
                }
            }
            JobEvent::Decoder(ref decoder) => {
                if let Phase::Step(step) = self.phase {
                    self.decoders[step] = Some(decoder.clone());
                }
            }
            JobEvent::MeasuringDevice(ref device) => {
                if let Phase::Step(step) = self.phase {
                    self.measuring_devices[step] = Some(device.clone());
                }
            }
            JobEvent::Encoder(ref encoder) => {
                if let Phase::Step(step) = self.phase {
                    self.encoders[step] = Some(encoder.clone());
                }
            }
            JobEvent::Step(_) | JobEvent::Warning(_) | JobEvent::Error(_) => {}
        }
    }

    /// Ends the job at `now` with its `result`
    pub fn end(&mut self, result: Result<&JobReport, &Error>, now: Instant) {
        if self.ended.is_some() {
            return;
        }
        self.record(now);

        let ending = match result {
            Ok(report) => {
                self.phase = Phase::Verifying;
                match report.verification {
                    Verification::Failed(_) => Ending::Failed,
                    Verification::Clean | Verification::Diverged(_) => Ending::Finished,
                }
            }
            Err(Error::Finalize { .. }) => Ending::Finished,
            Err(_) => Ending::Failed,
        };
        self.ended = Some(ending);
        self.since = None;
        self.progress = None;
    }

    /// Moves on to `phase` at `now`. The phase before it has finished
    fn enter(&mut self, phase: Phase, now: Instant) {
        self.record(now);
        self.phase = phase;
        self.since = Some(now);
        self.progress = None;
    }

    /// Records how long the running step or the verify took, at `now`
    fn record(&mut self, now: Instant) {
        let Some(since) = self.since else {
            return;
        };
        let took = Some(now.saturating_duration_since(since));

        match self.phase {
            Phase::Preparing => {}
            Phase::Step(step) => self.took[step] = took,
            Phase::Verifying => self.verify_took = took,
        }
    }

    pub fn steps(&self) -> &[StepInfo] {
        &self.steps
    }

    /// The step that runs, with its index. `None` before the first step,
    /// during the verify and once the job has ended
    pub fn running(&self) -> Option<(usize, &StepInfo)> {
        match (self.phase, self.ended) {
            (Phase::Step(step), None) => self.steps.get(step).map(|info| (step, info)),
            _ => None,
        }
    }

    /// The step the job failed in, with its index. A failed verify is none
    pub fn failed(&self) -> Option<(usize, &StepInfo)> {
        match (self.phase, self.ended) {
            (Phase::Step(step), Some(Ending::Failed)) => {
                self.steps.get(step).map(|info| (step, info))
            }
            _ => None,
        }
    }

    /// Whether the verify runs
    pub fn verifying(&self) -> bool {
        self.phase == Phase::Verifying && self.ended.is_none()
    }

    /// The share of the running step done. `None` until the step reports one
    pub fn progress(&self) -> Option<f32> {
        self.progress
    }

    /// How long the running step or the verify has run at `now`
    pub fn running_for(&self, now: Instant) -> Option<Duration> {
        self.since.map(|since| now.saturating_duration_since(since))
    }

    /// Where the step at `step` is
    pub fn state(&self, step: usize) -> StepState {
        match self.phase {
            Phase::Preparing => StepState::Pending,
            Phase::Step(at) => match step.cmp(&at) {
                Ordering::Less => StepState::Done,
                Ordering::Equal => self.phase_state(),
                Ordering::Greater => StepState::Pending,
            },
            Phase::Verifying => StepState::Done,
        }
    }

    /// How long the step at `step` took. `None` until it has finished
    pub fn took(&self, step: usize) -> Option<Duration> {
        self.took.get(step).copied().flatten()
    }

    /// What decodes the picture of the step at `step`. `None` for a step
    /// that decodes none, and until the step says
    pub fn decoder(&self, step: usize) -> Option<&str> {
        self.decoders.get(step)?.as_deref()
    }

    /// What encodes the picture of the step at `step`. `None` for a step
    /// that encodes none, and until the step says
    pub fn encoder(&self, step: usize) -> Option<&str> {
        self.encoders.get(step)?.as_deref()
    }

    /// What measures the HDR10+ of the step at `step`. `None` for a step
    /// that measures none, and until the step says
    pub fn measuring_device(&self, step: usize) -> Option<&str> {
        self.measuring_devices.get(step)?.as_deref()
    }

    /// Where the verify is
    pub fn verify_state(&self) -> StepState {
        match self.phase {
            Phase::Preparing | Phase::Step(_) => StepState::Pending,
            Phase::Verifying => self.phase_state(),
        }
    }

    /// How long the verify took. `None` until it has finished
    pub fn verify_took(&self) -> Option<Duration> {
        self.verify_took
    }

    /// Where the phase the job is in stands: running until the job ends,
    /// then how the phase came out
    fn phase_state(&self) -> StepState {
        match self.ended {
            None => StepState::Running,
            Some(Ending::Finished) => StepState::Done,
            Some(Ending::Failed) => StepState::Failed,
        }
    }
}

/// Always produces a plan: an invalid spec still has changes worth showing
/// beside its errors. A job whose new file the muxer does not write has no
/// steps. Validate refuses such a job
pub fn plan(spec: &RemuxSpec, context: &PlanContext) -> Plan {
    let graph = compile(spec, context, anchor(spec));
    // Note that this will stat the output path
    let errors = spec.validate(context).err().unwrap_or_default();
    // Steps waiting on each other in a valid spec are a compiler bug.
    // Fail loudly in debug builds but for release builds let
    // the actual run fail later with a more useful error message.
    // An invalid spec makes them when a job writes a file it also reads,
    // and validate reports that
    let steps = match &graph {
        Ok(graph) => {
            let order = graph.order().unwrap_or_else(|cycle| {
                debug_assert!(!errors.is_empty(), "{cycle}");
                graph.indices().collect()
            });
            order.into_iter().map(|ix| graph[ix].step.info()).collect()
        }
        Err(_) => Vec::new(),
    };

    Plan {
        changes: changes(spec, context),
        steps,
        estimate: estimate(spec, context),
        errors,
        warnings: warnings(spec, context),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::job::{JobError, JobOutcome};
    use crate::spec::{
        DolbyVision, Extraction, Intents, PeakSource, RpuSource, TrackRef, TrackTransform,
        VideoIntents,
    };
    use crate::testing::{hdr10, info, matroska_info, plan_context};

    #[test]
    fn a_job_that_writes_a_file_it_reads_is_planned_with_the_clash() {
        // generate reads the picked JSON and the conversion extracts HDR10+
        // to it, so each step waits on the other
        let probe = matroska_info(vec![hdr10(0)]);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Hdr10Plus {
                        peak: PeakSource::Histogram,
                        file: Some("in.hdr10plus.json".into()),
                    },
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        spec.extracts
            .push(Extraction::hdr10plus(track, "in.hdr10plus.json"));

        let planned = plan(&spec, &plan_context(&probe));
        let clash = SpecError::ExtractPathClash {
            path: "in.hdr10plus.json".into(),
        };
        assert!(planned.errors.contains(&clash), "got: {:?}", planned.errors);
        assert_eq!(planned.steps.len(), 2, "every step is still listed");
    }

    #[test]
    fn a_measured_peak_without_a_measurement_is_planned_and_refused() {
        let mut probe = info(vec![hdr10(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Hdr10Plus {
                        peak: PeakSource::BrightestBlock,
                        file: None,
                    },
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });

        let planned = plan(&spec, &plan_context(&probe));
        let refused = SpecError::BrightestBlockWithoutMeasurement { track };
        assert!(
            planned.errors.contains(&refused),
            "got: {:?}",
            planned.errors
        );
    }

    fn two_steps() -> JobSteps {
        let step = |title: &str, kind| StepInfo {
            title: title.to_owned(),
            verb: "working",
            kind,
            interruptible: true,
        };

        JobSteps::new(vec![
            step("convert", StepKind::Transform),
            step("remux", StepKind::Remux),
        ])
    }

    fn report(verification: Verification) -> JobReport {
        JobReport {
            outcome: JobOutcome::Success,
            verification,
            output: None,
            extracted: Vec::new(),
        }
    }

    /// Each step's state, then the verify's
    fn states(steps: &JobSteps) -> Vec<StepState> {
        (0..steps.steps().len())
            .map(|step| steps.state(step))
            .chain([steps.verify_state()])
            .collect()
    }

    #[test]
    fn each_step_runs_after_the_one_before_it_and_keeps_its_time() {
        use StepState::*;
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut steps = two_steps();
        assert_eq!(
            states(&steps),
            [Pending, Pending, Pending],
            "the sources are validated first"
        );

        steps.event(&JobEvent::Step(0), at(1));
        steps.event(&JobEvent::Progress(0.5), at(2));
        assert_eq!(states(&steps), [Running, Pending, Pending]);
        assert_eq!(steps.running().map(|(step, _)| step), Some(0));
        assert_eq!(steps.progress(), Some(0.5));
        assert_eq!(steps.running_for(at(3)), Some(Duration::from_secs(2)));

        steps.event(&JobEvent::Step(1), at(4));
        assert_eq!(states(&steps), [Done, Running, Pending]);
        assert_eq!(steps.took(0), Some(Duration::from_secs(3)));
        assert_eq!(steps.progress(), None, "a step starts from nothing");

        steps.event(&JobEvent::Verifying, at(6));
        assert_eq!(states(&steps), [Done, Done, Running]);
        assert!(steps.verifying() && steps.running().is_none());

        steps.end(Ok(&report(Verification::Clean)), at(7));
        assert_eq!(states(&steps), [Done, Done, Done]);
        assert_eq!(steps.took(1), Some(Duration::from_secs(2)));
        assert_eq!(steps.verify_took(), Some(Duration::from_secs(1)));
        assert!(steps.failed().is_none());
    }

    #[test]
    fn each_step_keeps_what_decoded_measured_and_encoded_it() {
        let now = Instant::now();
        let mut steps = two_steps();
        let encoder = || JobEvent::Encoder("GPU X (NVENC)".to_owned());
        // before the first step, nothing runs to take it
        steps.event(&encoder(), now);
        assert_eq!(steps.encoder(0), None);

        steps.event(&JobEvent::Step(0), now);
        steps.event(&JobEvent::Decoder("CPU".to_owned()), now);
        steps.event(&JobEvent::MeasuringDevice("GPU X".to_owned()), now);
        steps.event(&encoder(), now);
        steps.event(&JobEvent::Step(1), now);
        assert_eq!(
            (
                steps.decoder(0),
                steps.measuring_device(0),
                steps.encoder(0)
            ),
            (Some("CPU"), Some("GPU X"), Some("GPU X (NVENC)"))
        );
        assert_eq!(
            (
                steps.decoder(1),
                steps.measuring_device(1),
                steps.encoder(1)
            ),
            (None, None, None)
        );
    }

    #[test]
    fn a_job_fails_in_the_step_it_was_running() {
        use StepState::*;
        let now = Instant::now();
        let tool = Error::Job(JobError::Failed {
            code: Some(2),
            errors: Vec::new(),
        });
        let ran_to = |last| {
            let mut steps = two_steps();
            for step in 0..=last {
                steps.event(&JobEvent::Step(step), now);
            }
            steps
        };

        let mut steps = ran_to(1);
        steps.end(Err(&tool), now);
        assert_eq!(states(&steps), [Done, Failed, Pending]);
        assert_eq!(steps.failed().map(|(step, _)| step), Some(1));

        // validating the sources comes before any step
        let mut steps = two_steps();
        steps.end(Err(&tool), now);
        assert_eq!(states(&steps), [Pending, Pending, Pending]);
        assert!(steps.failed().is_none());

        // moving the files into place comes after every step
        let mut steps = ran_to(1);
        let finalize = Error::Finalize {
            tmps: Vec::new(),
            source: io::Error::other("denied"),
        };
        steps.end(Err(&finalize), now);
        assert_eq!(states(&steps), [Done, Done, Pending]);
        assert!(steps.failed().is_none());

        // a verify that cannot probe the output fails; any error stands in
        let mut steps = ran_to(1);
        steps.event(&JobEvent::Verifying, now);
        let unprobed = Error::Compile {
            cycle: String::new(),
        };
        steps.end(Ok(&report(Verification::Failed(unprobed))), now);
        assert_eq!(states(&steps), [Done, Done, Failed]);
        assert!(steps.failed().is_none());
    }

    #[test]
    fn a_report_means_the_verify_ran_even_when_its_event_was_lost() {
        // the driver sends the verify's event without waiting
        let mut steps = two_steps();
        steps.event(&JobEvent::Step(1), Instant::now());
        steps.end(Ok(&report(Verification::Clean)), Instant::now());
        assert_eq!(states(&steps), [StepState::Done; 3]);
    }
}
