use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{Notify, mpsc, oneshot};

use crate::error::Error;
use crate::ops::graph::{Graph, anchor};
use crate::ops::{self, ParameterTrial, StepContext, TriedTrack, compile};
use crate::plan::PlanContext;
use crate::probe::{self, MediaInfo};
use crate::spec::{Destination, RemuxSpec, SpecError, TrackRef, muxer_refusal, same_path};
use crate::tools::Tools;

/// One parsed line of a running job's machine-readable output
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    /// The driver starts the plan's step at this index.
    /// Progress resets to 0.0 at the start of each step.
    Step(usize),
    /// Verify the final output against the spec
    Verifying,
    /// Progress within the current step, `0.0..=1.0`
    Progress(f32),
    /// What decodes the current step's picture: `NVIDIA GeForce RTX 3090
    /// (Vulkan)`, `Direct3D 11`, `CPU`
    Decoder(String),
    /// What measures the current step's HDR10+: `NVIDIA GeForce RTX 3090`,
    /// `CPU`, `CPU (GPU failed)`
    MeasuringDevice(String),
    /// What encodes the current step's picture: `NVIDIA GeForce RTX 3090
    /// (NVENC)`, `CPU (x265)`
    Encoder(String),
    Warning(String),
    /// An error message; the job will end in [`JobError::Failed`]
    Error(String),
}

/// How a finished job ended, when it produced its output
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome {
    Success,
    /// The output exists, but warnings were emitted along the way
    SuccessWithWarnings,
}

/// Why a job produced no (usable) output
#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("the job was cancelled")]
    Cancelled,

    #[error("the tool failed ({}){}", exit_label(*code), error_list(errors))]
    Failed {
        code: Option<i32>,
        /// The [`JobEvent::Error`] messages collected along the way
        errors: Vec<String>,
    },

    #[error("the conversion failed{}", error_list(errors))]
    Conversion {
        /// What the pass reported
        errors: Vec<String>,
    },

    /// A pass in process could not read or write one of its files
    #[error("the conversion could not read or write a file")]
    ConversionIo(#[source] std::io::Error),

    #[error("the extraction failed{}", error_list(errors))]
    Extract { errors: Vec<String> },

    /// The extraction in process could not read or write one of its files
    #[error("the extraction could not read or write a file")]
    ExtractIo(#[source] std::io::Error),

    #[error("the encode failed{}", error_list(errors))]
    Encode { errors: Vec<String> },

    #[error("the edit in place failed{}", error_list(errors))]
    EditInPlace { errors: Vec<String> },

    /// An edit in place could not read or write the file or a file it
    /// attaches
    #[error("the edit in place could not read or write a file")]
    EditInPlaceIo(#[source] std::io::Error),

    /// An encode could not read or write one of its files
    #[error("the encode could not read or write a file")]
    EncodeIo(#[source] std::io::Error),

    #[error("the remux failed{}", error_list(errors))]
    Mux { errors: Vec<String> },

    /// The muxer could not read its source, write its output or read a
    /// file it attaches
    #[error("the remux could not read or write a file")]
    MuxIo(#[source] std::io::Error),

    /// `Tools::decode_on` names a GPU that does not decode a step's sources
    /// here. The job checks it before its first step
    #[error("the GPU to decode on: {reason}")]
    DecodeGpu { reason: String },

    /// The step's GPU encoder opened on no GPU here, or not on the GPU
    /// `Tools::encode_gpus` names for it. `reason` holds the error of each
    /// GPU tried
    #[error("the GPU to encode on: {reason}")]
    EncodeGpu { reason: String },

    /// The trial of an encode's parameters was refused. The job runs it
    /// before its first step
    #[error(
        "{encoder} refused the parameters of video #{track}{}",
        error_list(reasons)
    )]
    ParameterTrial {
        track: TrackRef,
        /// The encoder as an error names it: `x265`, `NVENC`
        encoder: &'static str,
        reasons: Vec<String>,
    },

    #[error("the measurement failed{}", error_list(errors))]
    Measure { errors: Vec<String> },

    /// A measurement could not read its source or write its JSON
    #[error("the measurement could not read or write a file")]
    MeasureIo(#[source] std::io::Error),

    #[error("failed to read the tool's output")]
    Io(#[from] std::io::Error),

    #[error("could not create the folder `{}`", path.display())]
    CreateFolder {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "`{}` exists: another run is writing it, or a stopped run left it. Delete it once no run is",
        path.display()
    )]
    StagingTaken { path: PathBuf },

    #[error("could not create `{}`", path.display())]
    CreateStaging {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Detached cancel signal for a running job, from [`RunningJob::canceller`]
#[derive(Clone, Debug)]
pub struct JobCanceller(Arc<Notify>);

impl JobCanceller {
    pub(crate) fn new(cancel: Arc<Notify>) -> JobCanceller {
        JobCanceller(cancel)
    }

    pub fn cancel(&self) {
        self.0.notify_one();
    }
}

fn exit_label(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit code {c}"),
        None => "terminated by signal".to_owned(),
    }
}

fn error_list(errors: &[String]) -> String {
    if errors.is_empty() {
        String::new()
    } else {
        format!(": {}", errors.join("; "))
    }
}

/// Start the job that realizes `spec`.
///
/// Returns at once; the work happens on a driver task whose first phase
/// re-probes every source. Must be called from within a tokio runtime.
///
/// Only needed so internal start can also take steps for testing.
pub fn run(tools: &Tools, spec: &RemuxSpec) -> RunningJob {
    start(tools.clone(), spec.clone(), None)
}

fn start(tools: Tools, mut spec: RemuxSpec, injected: Option<(Graph, MediaInfo)>) -> RunningJob {
    spec.prune_extras();

    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (mut done_tx, done) = oneshot::channel();

    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(async move {
        let drive = drive(&tools, &spec, injected, &events_tx, &driver_cancel);
        // an abandoned job (the RunningJob dropped without wait()) turns
        // into a cancel, so the driver stops the current step and cleans
        // up through the ordinary path
        let abandoned = async {
            done_tx.closed().await;
            driver_cancel.notify_one();
            std::future::pending::<()>().await
        };

        let result = tokio::select! {
            result = drive => result,
            _ = abandoned => unreachable!("the watch stays pending"),
        };
        let _ = done_tx.send(result);
    });

    RunningJob {
        events,
        cancel: JobCanceller::new(cancel),
        done,
    }
}

/// A job in flight. Dropping it without [`Self::wait`] cancels the run
/// and cleans up what it created
pub struct RunningJob {
    /// Progress and warnings, live
    pub events: mpsc::Receiver<JobEvent>,
    cancel: JobCanceller,
    done: oneshot::Receiver<Result<JobReport, Error>>,
}

impl RunningJob {
    /// Ask the driver to stop; it cleans up what the job created.
    /// Idempotent
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// A cloneable cancel signal that outlives this value
    pub fn canceller(&self) -> JobCanceller {
        self.cancel.clone()
    }

    /// Wait for the driver to finish, returning the final report or an error.
    pub async fn wait(self) -> Result<JobReport, Error> {
        let RunningJob { events, done, .. } = self;
        // waiting means no further interest in events: close the channel
        // so an undrained stream cannot hold up the steps
        drop(events);

        done.await.unwrap_or_else(|_| {
            Err(Error::Job(JobError::Io(std::io::Error::other(
                "the job driver vanished",
            ))))
        })
    }
}

/// The final report on a finished job
#[derive(Debug)]
pub struct JobReport {
    pub outcome: JobOutcome,
    pub verification: Verification,
    /// The output as probed for verification; frontends read its size
    pub output: Option<MediaInfo>,
    /// What the job wrote beside the container, as verified
    pub extracted: Vec<Extracted>,
}

/// A file the job wrote beside the container
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub path: PathBuf,
    /// Its size on disk; `None` when it is not there
    pub size: Option<u64>,
}

/// Post-job verification
#[derive(Debug)]
pub enum Verification {
    /// The output matches the spec
    Clean,
    /// The output exists and may still be usable
    Diverged(Vec<Divergence>),
    /// The output could not be probed at all
    Failed(Error),
}

/// One disagreement between the spec and a probe of the produced output.
/// Despite errors the output might still be usable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Divergence {
    /// Output track position (spec order); `None` = container level
    pub track: Option<usize>,
    pub field: String,
    pub expected: String,
    pub actual: String,
}

impl std::fmt::Display for Divergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(i) = self.track {
            write!(f, "track {i} ")?;
        }
        write!(
            f,
            "{}: expected {}, got {}",
            self.field, self.expected, self.actual
        )
    }
}

/// Remove the folders a job made, the deepest first. A folder that holds
/// something else stays
async fn remove_made_folders(mut folders: Vec<PathBuf>) {
    folders.sort_by_key(|folder| std::cmp::Reverse(folder.components().count()));
    for folder in &folders {
        let _ = tokio::fs::remove_dir(folder).await;
    }
}

/// The driver's five phases: probe + validate, compile, the steps,
/// finalise, verify.
///
/// A staged job writes the staging file and renames it into place; an
/// in-place job edits the source itself and cannot be interrupted, because
/// it could corrupt the source.
async fn drive(
    tools: &Tools,
    spec: &RemuxSpec,
    injected: Option<(Graph, MediaInfo)>,
    events: &mpsc::Sender<JobEvent>,
    cancel: &Notify,
) -> Result<JobReport, Error> {
    // 0. injected steps for testing, skipping probe + validate + compile
    let (injected, context) = match injected {
        Some((graph, input)) => {
            let context = PlanContext {
                sources: vec![input],
                ..PlanContext::default()
            };
            (Some(graph), context)
        }
        None => {
            // 1. the staleness check: every source must still match the
            // spec. A cancel during the probes takes effect once they return
            let context = PlanContext::read(tools, spec).await?;
            spec.validate(&context)
                .map_err(|errors| Error::InvalidSpec { errors })?;

            (None, context)
        }
    };
    // 2. compile, against the staging names; the probes name VobSub's
    // pair here and are needed again for verification
    let (staged, staging) = stage(spec, &context.sources);
    let graph = match injected {
        Some(graph) => graph,
        // validate, which ran above, refuses each job that compiles into no
        // steps, by these words
        None => compile(&staged, &context, anchor(spec)).map_err(|refused| {
            let errors = muxer_refusal(refused).into_iter().collect();
            Error::InvalidSpec { errors }
        })?,
    };
    let order = graph.order()?;
    // `validate` refuses the container's staging path as a source and
    // cannot name the scratch paths, so those are refused here
    if spec
        .sources()
        .any(|source| graph.scratch().iter().any(|s| same_path(source, s)))
    {
        return Err(Error::InvalidSpec {
            errors: vec![SpecError::InputIsStaging],
        });
    }
    if cancel_requested(cancel).await {
        return Err(Error::Job(JobError::Cancelled));
    }
    let steps = order.iter().map(|&ix| &graph[ix].step);
    ops::check_decode_gpu(tools, steps, cancel).await?;
    // a line the encoder refuses fails the job here, ahead of its files
    let tried = tokio::select! {
        tried = ops::try_parameters(tools, &staged, &context) => tried?,
        _ = cancel.notified() => return Err(Error::Job(JobError::Cancelled)),
    };
    for TriedTrack {
        track,
        encoder,
        trial,
    } in tried
    {
        if let ParameterTrial::Refused { reasons } = trial {
            return Err(Error::Job(JobError::ParameterTrial {
                track,
                encoder,
                reasons,
            }));
        }
    }

    // the job makes the folders of the files it writes, since ffmpeg and
    // the steps in process make none. A failed job takes away the folders
    // it made, each from the deepest up
    let mut made_folders: Vec<PathBuf> = Vec::new();
    for f in &staging {
        if let Some(folder) = f.tmp.parent().filter(|p| !p.as_os_str().is_empty()) {
            let missing: Vec<PathBuf> = (folder.ancestors())
                .take_while(|a| !a.as_os_str().is_empty() && !a.exists())
                .filter(|a| !made_folders.iter().any(|m| m == a))
                .map(Path::to_owned)
                .collect();
            made_folders.extend(missing);
            if let Err(source) = tokio::fs::create_dir_all(folder).await {
                remove_made_folders(made_folders).await;
                let path = folder.to_owned();

                return Err(JobError::CreateFolder { path, source }.into());
            }
        }
    }

    // each staging file is the job's own from the start. One that is
    // there already is another run's, or one a killed run left. The job
    // neither writes into it nor deletes it
    let mut owned: Vec<&Staged> = Vec::with_capacity(staging.len());
    for f in &staging {
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&f.tmp);
        if let Err(error) = created {
            for f in owned {
                let _ = tokio::fs::remove_file(&f.tmp).await;
            }

            remove_made_folders(made_folders).await;
            let path = f.tmp.clone();

            return Err(match error.kind() {
                std::io::ErrorKind::AlreadyExists => JobError::StagingTaken { path },
                _ => JobError::CreateStaging {
                    path,
                    source: error,
                },
            }
            .into());
        }

        owned.push(f);
    }

    // 3. the steps, in order
    let ctx = StepContext {
        tools,
        events,
        cancel,
        warned: std::sync::Mutex::default(),
    };

    let mut outcome = JobOutcome::Success;
    let result = async {
        for (i, ix) in order.iter().enumerate() {
            let step = &graph[*ix].step;
            tokio::select! {
                _ = events.send(JobEvent::Step(i)) => {}
                _ = cancel.notified() => return Err(Error::Job(JobError::Cancelled)),
            }

            if step.run(&ctx).await? == JobOutcome::SuccessWithWarnings {
                outcome = JobOutcome::SuccessWithWarnings;
            }
            for path in graph.freed_by(&order, i) {
                let _ = tokio::fs::remove_file(path).await;
            }

            // a cancel between steps still cancels while the step could
            // have been killed. An edit in place has already changed the
            // source, so reporting it cancelled would misrepresent what
            // happened
            if step.interruptible() && cancel_requested(cancel).await {
                return Err(Error::Job(JobError::Cancelled));
            }
        }

        drain_cancel(cancel).await;
        Ok(())
    }
    .await;

    if let Err(e) = result {
        for f in owned {
            let _ = tokio::fs::remove_file(&f.tmp).await;
        }
        for path in graph.scratch() {
            let _ = tokio::fs::remove_file(path).await;
        }
        remove_made_folders(made_folders).await;

        return Err(e);
    }

    // 4. finalise: every staged file into place, the container first. A
    // rename that fails stops nothing else: the finished file stays under
    // its staging name for the user, and the error says where
    let mut failed = Vec::new();
    for f in staging {
        // validate refused a file there, so this one came during the job
        if !spec.may_replace(&f.target) && f.target.exists() {
            let appeared = std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("`{}` appeared while the job ran", f.target.display()),
            );
            failed.push((f.tmp, appeared));
            continue;
        }

        if let Err(source) = tokio::fs::rename(&f.tmp, &f.target).await {
            failed.push((f.tmp, source));
        }
    }
    if let Some((_, source)) = failed.first() {
        let source = std::io::Error::new(source.kind(), source.to_string());
        let tmps = failed.into_iter().map(|(tmp, _)| tmp).collect();
        return Err(Error::Finalize { tmps, source });
    }

    // 5. verify: the extractions on disk, and the container probed and
    // checked against the spec when one was written. The event is a
    // courtesy to the frontends, never worth waiting on
    let _ = events.try_send(JobEvent::Verifying);
    let (extracted, mut divergences) = ops::extract::verify(tools, spec, &context).await;
    if !spec.destination.writes_container() {
        return Ok(JobReport {
            outcome,
            verification: verdict(divergences),
            output: None,
            extracted,
        });
    }

    let (verification, output) = match probe::probe_with(tools, spec.target()).await {
        Ok(output) => {
            let steps = || order.iter().map(|&ix| &graph[ix].step);
            let planned = ops::mux::planned_uids(steps(), staged.target());
            let mut container = ops::remux::verify(spec, &context, &output, &planned);
            container.extend(ops::positions::verify(steps(), spec.target(), cancel).await);
            container.append(&mut divergences);
            (verdict(container), Some(output))
        }
        Err(e) => (Verification::Failed(e), None),
    };

    Ok(JobReport {
        outcome,
        verification,
        output,
        extracted,
    })
}

fn verdict(divergences: Vec<Divergence>) -> Verification {
    if divergences.is_empty() {
        Verification::Clean
    } else {
        Verification::Diverged(divergences)
    }
}

/// A file the job writes under a staging name, and where it lands
struct Staged {
    tmp: PathBuf,
    target: PathBuf,
}

/// The spec with every path the job writes swapped for its staging name,
/// beside the files that move into place after the last step
fn stage(spec: &RemuxSpec, probes: &[MediaInfo]) -> (RemuxSpec, Vec<Staged>) {
    let mut staged = spec.clone();
    let mut files = Vec::new();

    if let Destination::NewFile { path } = &spec.destination {
        let tmp = ops::remux::staging_path(path);
        files.push(Staged {
            tmp: tmp.clone(),
            target: path.clone(),
        });

        staged.destination = Destination::new_file(tmp);
    }

    // the staging name is the first file's: VobSub's `.idx` however the
    // path was spelled, so the pair lands under the marker
    for e in &mut staged.extracts {
        let targets = e.files(spec, probes);
        *e.path_mut() = ops::extract::staging_path(&targets[0]);
        files.extend(
            e.files(spec, probes)
                .into_iter()
                .zip(targets)
                .map(|(tmp, target)| Staged { tmp, target }),
        );
    }

    (staged, files)
}

/// Whether cancel has been requested, without awaiting it
async fn cancel_requested(cancel: &Notify) -> bool {
    tokio::select! {
        biased;
        _ = cancel.notified() => true,
        _ = std::future::ready(()) => false,
    }
}

/// Spends a cancel that came during a step that could not stop. Only a
/// later cancel stops the position check
async fn drain_cancel(cancel: &Notify) {
    cancel_requested(cancel).await;
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::ops::graph::Node;
    use crate::ops::{Step, extract, remux};
    use crate::spec::{ChapterPlan, Edit, Extraction, TrackRef};
    use crate::tools::ToolProgram;

    /// A driver over injected steps, skipping probe + validate + compile;
    /// an empty probe stands in for the input's
    fn scripted(tools: &Tools, spec: &RemuxSpec, steps: Vec<Step>) -> RunningJob {
        scripted_from(
            tools,
            spec,
            plain(spec, steps),
            crate::testing::info(Vec::new()),
        )
    }

    /// `scripted` over a graph, with a probe of the input
    fn scripted_from(
        tools: &Tools,
        spec: &RemuxSpec,
        graph: Graph,
        input: MediaInfo,
    ) -> RunningJob {
        start(tools.clone(), spec.clone(), Some((graph, input)))
    }

    /// `steps` as nodes touching no files, so they run as given
    fn plain(spec: &RemuxSpec, steps: Vec<Step>) -> Graph {
        let mut graph = Graph::new(anchor(spec));
        for step in steps {
            graph.add(Node {
                step,
                reads: Vec::new(),
                writes: Vec::new(),
                rewrites: None,
            });
        }

        graph
    }

    /// A script step with the files it touches
    fn node(script: impl Into<String>, reads: Vec<PathBuf>, writes: Vec<PathBuf>) -> Node {
        Node {
            step: Step::Script {
                script: script.into(),
            },
            reads,
            writes,
            rewrites: None,
        }
    }

    #[test]
    fn job_error_messages() {
        let failed = JobError::Failed {
            code: Some(2),
            errors: vec!["boom".to_owned(), "again".to_owned()],
        };
        assert_eq!(
            failed.to_string(),
            "the tool failed (exit code 2): boom; again"
        );

        let silent = JobError::Failed {
            code: None,
            errors: Vec::new(),
        };
        assert_eq!(silent.to_string(), "the tool failed (terminated by signal)");
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("remuxkit-driver-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn job_spec(output: PathBuf) -> RemuxSpec {
        RemuxSpec {
            input: PathBuf::from("in.mkv"),
            extras: Vec::new(),
            destination: Destination::new_file(output),
            overwrite: false,
            replace: Vec::new(),
            title: Edit::Keep,
            tracks: Vec::new(),
            chapters: ChapterPlan::Keep,
            attachments: Vec::new(),
            extracts: Vec::new(),
            transforms: Vec::new(),
        }
    }

    /// The input with a VobSub track 2, for the twin
    fn vobsub_input() -> MediaInfo {
        let mut subs = crate::testing::subtitle(2);
        subs.common_mut().unwrap().codec_id = Some("S_VOBSUB".to_owned());
        crate::testing::info(vec![subs])
    }

    /// The verification probe must fail rather than hit a real tool
    fn bogus_tools() -> Tools {
        Tools {
            ffprobe: ToolProgram::External("definitely-not-a-real-ffprobe".into()),
            ..Default::default()
        }
    }

    /// Plays a tool writing its staging file, then exiting with `code`.
    /// cmd gets the path unquoted: std's `\"` escaping is not cmd syntax,
    /// and the test dirs contain no spaces
    fn writing_script(path: &Path, code: i32) -> String {
        #[cfg(windows)]
        return format!("echo out > {} & exit {code}", path.display());
        #[cfg(not(windows))]
        return format!("echo out > '{}'; exit {code}", path.display());
    }

    #[test]
    fn the_driver_compiles_the_steps_the_plan_shows() {
        use crate::spec::{
            AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget, Extraction, Intents,
            TrackTransform, VideoIntents,
        };
        use crate::testing::{audio, dolby_vision_7, info, matroska_info};

        let input = matroska_info(vec![dolby_vision_7(0), audio(1)]);
        let flac = AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
            downmix: None,
        };
        // the driver prunes the extra nothing reads, and compiles against
        // the staging name. The mux that converts the track is one step,
        // into Matroska and into WebM, beside an encoded and extracted track
        // too
        let cases = [
            ("out.mkv", false, 1),
            ("out.webm", false, 1),
            ("out.mkv", true, 1),
            ("out.webm", true, 1),
        ];
        for (output, encoded, steps) in cases {
            let case = format!("{output}, encoded: {encoded}");
            let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", output);
            spec.extras.push("extra.mkv".into());
            spec.transforms.push(TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(VideoIntents {
                    dolby_vision: Some(DolbyVision {
                        target: DvTarget::Profile81,
                        ..DolbyVision::default()
                    }),
                    hdr10plus: None,
                    encode: None,
                }),
            });
            if encoded {
                let track = TrackRef::input(1);
                let intents = Intents::Audio(AudioIntents {
                    sync: None,
                    encode: Some(flac),
                });
                spec.transforms.push(TrackTransform { track, intents });
                spec.extracts.push(Extraction::track(track, "in.flac"));
            }
            let context = PlanContext {
                sources: vec![input.clone(), info(vec![audio(0)])],
                ..PlanContext::default()
            };
            let planned = crate::plan::plan(&spec, &context).steps;
            assert_eq!(planned.len(), steps, "{case}");

            spec.prune_extras();
            let context = PlanContext {
                sources: vec![input.clone()],
                ..PlanContext::default()
            };
            let (staged, _) = stage(&spec, &context.sources);
            let graph = compile(&staged, &context, anchor(&spec)).unwrap();
            let order = graph.order().unwrap().into_iter();
            let driven: Vec<_> = order.map(|ix| graph[ix].step.info()).collect();
            assert_eq!(driven, planned, "{case}");
        }
    }

    #[tokio::test]
    async fn probe_failure_arrives_through_wait() {
        let spec = job_spec(PathBuf::from("out.mkv"));
        match run(&bogus_tools(), &spec).wait().await {
            Err(Error::Probe { path, .. }) => assert_eq!(path, spec.input),
            other => panic!("expected the probe failure, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn failed_step_removes_the_temp_file() {
        let dir = test_dir("failed");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);

        let steps = vec![Step::Script {
            script: writing_script(&tmp, 2),
        }];
        let running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);

        match running.wait().await {
            Err(Error::Job(JobError::Failed { code: Some(2), .. })) => {}
            other => panic!("expected the failure, got: {other:?}"),
        }
        assert!(!tmp.exists(), "the half-file must be cleaned up");
        assert!(!output.exists(), "the target must never be touched");
    }

    #[tokio::test]
    async fn a_failed_job_takes_away_the_folders_it_made() {
        let dir = test_dir("failed-folders");
        let output = dir.join("new/deeper/out.mkv");
        let tmp = remux::staging_path(&output);

        let steps = vec![Step::Script {
            script: writing_script(&tmp, 2),
        }];
        let running = scripted(&bogus_tools(), &job_spec(output), steps);
        assert!(running.wait().await.is_err());
        assert!(!dir.join("new").exists(), "the job made it");
        assert!(dir.exists(), "the job did not make it");
    }

    #[tokio::test]
    async fn preexisting_file_at_staging_path_is_never_deleted() {
        let dir = test_dir("alias");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);
        std::fs::write(&tmp, b"not ours").unwrap();

        // the job is refused before any step
        let steps = vec![Step::Script {
            script: "exit 2".to_owned(),
        }];
        let running = scripted(&bogus_tools(), &job_spec(output), steps);
        match running.wait().await {
            Err(Error::Job(JobError::StagingTaken { path })) => assert_eq!(path, tmp),
            other => panic!("expected the refusal, got: {other:?}"),
        }

        assert_eq!(
            std::fs::read(&tmp).unwrap(),
            b"not ours",
            "cleanup must not delete a file the job did not create"
        );
    }

    #[tokio::test]
    async fn wait_without_draining_events_completes() {
        let dir = test_dir("undrained");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);

        // a chatty step overflowing the event channel, then success
        #[cfg(windows)]
        let script = format!(
            "(for /L %i in (1,1,400) do @echo #GUI#progress 50%) & echo out > {} & exit 0",
            tmp.display()
        );
        #[cfg(not(windows))]
        let script = format!(
            "i=0; while [ $i -lt 400 ]; do echo '#GUI#progress 50%'; i=$((i+1)); done; echo out > '{}'; exit 0",
            tmp.display()
        );

        let steps = vec![Step::Script { script }];
        let running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);

        // wait() without ever reading an event: must not deadlock
        let report = tokio::time::timeout(std::time::Duration::from_secs(10), running.wait())
            .await
            .expect("wait() must not deadlock on an undrained event stream")
            .unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(output.exists() && !tmp.exists());
    }

    #[tokio::test]
    async fn successful_job_moves_the_temp_into_place() {
        let dir = test_dir("success");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);

        // bogus tools: the rename must happen even when the verification
        // probe cannot run
        let steps = vec![Step::Script {
            script: writing_script(&tmp, 0),
        }];
        let running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(matches!(report.verification, Verification::Failed(_)));
        assert!(report.output.is_none(), "no probe, no output info");
        assert!(!tmp.exists());
        assert!(output.exists());
    }

    #[tokio::test]
    async fn in_place_job_stages_and_renames_nothing() {
        let dir = test_dir("in-place");
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"the source").unwrap();
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);

        let mut spec = job_spec(output.clone());
        spec.input = source.clone();
        spec.destination = Destination::InPlace;

        // the step "edits" the source; nothing else may appear on disk
        let steps = vec![Step::Script {
            script: writing_script(&source, 0),
        }];
        let running = scripted(&bogus_tools(), &spec, steps);
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(source.exists());
        assert!(!tmp.exists(), "an in-place job must not stage");
        assert!(
            !output.exists(),
            "an in-place job must not write the output"
        );
    }

    #[tokio::test]
    async fn failed_in_place_job_leaves_the_source_alone() {
        let dir = test_dir("in-place-failed");
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"precious").unwrap();

        let mut spec = job_spec(dir.join("out.mkv"));
        spec.input = source.clone();
        spec.destination = Destination::InPlace;

        let steps = vec![Step::Script {
            script: "exit 2".to_owned(),
        }];
        let running = scripted(&bogus_tools(), &spec, steps);

        match running.wait().await {
            Err(Error::Job(JobError::Failed { code: Some(2), .. })) => {}
            other => panic!("expected the failure, got: {other:?}"),
        }
        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"precious",
            "failure cleanup must never touch the source"
        );
    }

    /// Writes the staging file, reports progress, then hangs
    fn hanging_script(tmp: &Path) -> String {
        #[cfg(windows)]
        return format!(
            "echo out > {} & echo #GUI#progress 10% & ping -n 30 127.0.0.1 > NUL",
            tmp.display()
        );
        #[cfg(not(windows))]
        return format!(
            "echo out > '{}'; echo '#GUI#progress 10%'; sleep 30",
            tmp.display()
        );
    }

    /// Drain events until the step reports progress
    async fn until_progress(events: &mut mpsc::Receiver<JobEvent>) -> bool {
        while let Some(event) = events.recv().await {
            if matches!(event, JobEvent::Progress(_)) {
                return true;
            }
        }

        false
    }

    /// The driver cleans up with nothing left to await; poll for it
    async fn removed(path: &Path) -> bool {
        for _ in 0..100 {
            if !path.exists() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    #[tokio::test]
    async fn dropped_job_cancels_and_cleans_up() {
        let dir = test_dir("dropped");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);

        let steps = vec![Step::Script {
            script: hanging_script(&tmp),
        }];
        let mut running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);
        assert!(
            until_progress(&mut running.events).await,
            "the step is running"
        );
        assert!(tmp.exists(), "the step wrote its staging file");

        // e.g. a GUI task aborted without waiting for the report
        drop(running);

        assert!(
            removed(&tmp).await,
            "dropping the job must cancel it and remove the staging file"
        );
        assert!(!output.exists());
    }

    #[tokio::test]
    async fn failure_at_step_k_stops_the_pipeline_and_cleans_up() {
        let dir = test_dir("step-k");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);
        let marker = dir.join("step3-ran");

        let steps = vec![
            Step::Script {
                script: writing_script(&tmp, 0),
            },
            Step::Script {
                script: "exit 2".to_owned(),
            },
            Step::Script {
                script: writing_script(&marker, 0),
            },
        ];
        let running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);

        match running.wait().await {
            Err(Error::Job(JobError::Failed { code: Some(2), .. })) => {}
            other => panic!("expected step 2's failure, got: {other:?}"),
        }
        assert!(!tmp.exists(), "step 1's staging file must be cleaned up");
        assert!(!marker.exists(), "step 3 must never run");
        assert!(!output.exists());
    }

    #[tokio::test]
    async fn cancel_stops_the_remaining_steps() {
        let dir = test_dir("cancel-multi");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);
        let marker = dir.join("step2-ran");

        let steps = vec![
            Step::Script {
                script: hanging_script(&tmp),
            },
            Step::Script {
                script: writing_script(&marker, 0),
            },
        ];
        let mut running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);
        assert!(
            until_progress(&mut running.events).await,
            "step 1 is running"
        );
        running.cancel();

        let result = tokio::time::timeout(std::time::Duration::from_secs(10), running.wait())
            .await
            .expect("cancel must not hang");
        assert!(
            matches!(result, Err(Error::Job(JobError::Cancelled))),
            "got: {result:?}"
        );
        assert!(!tmp.exists(), "cancel must remove the staging file");
        assert!(!marker.exists(), "step 2 must never run");
    }

    #[tokio::test]
    async fn undrained_consumer_cannot_block_cancellation() {
        let dir = test_dir("undrained-cancel");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);

        // far more events than the channels hold, then a hang
        #[cfg(windows)]
        let script = format!(
            "echo out > {} & (for /L %i in (1,1,800) do @echo #GUI#progress 50%) & ping -n 60 127.0.0.1 > NUL",
            tmp.display()
        );
        #[cfg(not(windows))]
        let script = format!(
            "echo out > '{}'; i=0; while [ $i -lt 800 ]; do echo '#GUI#progress 50%'; i=$((i+1)); done; sleep 60",
            tmp.display()
        );

        let steps = vec![Step::Script { script }];
        let mut running = scripted(&bogus_tools(), &job_spec(output.clone()), steps);
        assert!(
            until_progress(&mut running.events).await,
            "the step is running"
        );

        // stop draining and let every channel in the chain fill up
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        running.cancel();

        let result = tokio::time::timeout(std::time::Duration::from_secs(10), running.wait())
            .await
            .expect("cancel must reach a driver blocked on a full event channel");
        assert!(
            matches!(result, Err(Error::Job(JobError::Cancelled))),
            "got: {result:?}"
        );
        assert!(!tmp.exists(), "cancel must remove the staging file");
    }

    #[tokio::test]
    async fn successful_job_renames_every_extraction() {
        let dir = test_dir("extract-success");
        let output = dir.join("out.mkv");
        let audio = dir.join("out.eng.ac3");
        let subs = dir.join("out.idx");
        let mut spec = job_spec(output.clone());
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), &audio),
            Extraction::track(TrackRef::input(2), &subs),
        ];

        // the marker sits before the extension, and VobSub's twin follows it
        let staged_audio = extract::staging_path(&audio);
        let staged_idx = extract::staging_path(&subs);
        assert_eq!(staged_audio, dir.join("out.eng.remuxkit-tmp.ac3"));
        let steps = [
            staged_audio,
            staged_idx.clone(),
            staged_idx.with_extension("sub"),
            remux::staging_path(&output),
        ]
        .iter()
        .map(|path| Step::Script {
            script: writing_script(path, 0),
        })
        .collect();

        let mut running = scripted_from(&bogus_tools(), &spec, plain(&spec, steps), vobsub_input());
        let mut announced = Vec::new();
        while let Some(event) = running.events.recv().await {
            if let JobEvent::Step(i) = event {
                announced.push(i);
            }
        }
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert_eq!(announced, [0, 1, 2, 3], "one step event ahead of each step");
        for file in [&output, &audio, &subs, &dir.join("out.sub")] {
            assert!(file.exists(), "{} landed", file.display());
        }
        let reported: Vec<&Path> = report.extracted.iter().map(|e| e.path.as_path()).collect();
        assert_eq!(
            reported,
            [audio.as_path(), subs.as_path(), &dir.join("out.sub")],
            "the twin is reported with the rest"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            4,
            "no staging name left behind"
        );
    }

    #[tokio::test]
    async fn a_rename_that_fails_stops_nothing_else() {
        let dir = test_dir("extract-finalize");
        let output = dir.join("out.mkv");
        let audio = dir.join("out.ac3");
        let subs = dir.join("out.srt");
        let mut spec = job_spec(output.clone());
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), &audio),
            Extraction::track(TrackRef::input(2), &subs),
        ];
        // a directory in the way of the first extraction's rename
        std::fs::create_dir(&audio).unwrap();

        let steps = [
            remux::staging_path(&output),
            extract::staging_path(&audio),
            extract::staging_path(&subs),
        ]
        .iter()
        .map(|path| Step::Script {
            script: writing_script(path, 0),
        })
        .collect();
        let result = scripted(&bogus_tools(), &spec, steps).wait().await;

        match result {
            Err(Error::Finalize { tmps, .. }) => {
                assert_eq!(tmps, [extract::staging_path(&audio)]);
            }
            other => panic!("expected the finalize error, got: {other:?}"),
        }
        assert!(output.exists() && subs.exists(), "the others still land");
        assert!(
            extract::staging_path(&audio).exists(),
            "the finished file waits under its staging name"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_container_step_removes_the_finished_extraction() {
        let dir = test_dir("extract-failed");
        let audio = dir.join("out.ac3");
        let mut spec = job_spec(dir.join("out.mkv"));
        spec.extracts = vec![Extraction::track(TrackRef::input(1), &audio)];
        let staged = extract::staging_path(&audio);

        let steps = vec![
            Step::Script {
                script: writing_script(&staged, 0),
            },
            Step::Script {
                script: "exit 2".to_owned(),
            },
        ];
        match scripted(&bogus_tools(), &spec, steps).wait().await {
            Err(Error::Job(JobError::Failed { code: Some(2), .. })) => {}
            other => panic!("expected the failure, got: {other:?}"),
        }
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "nothing is in place until everything is"
        );
    }

    #[tokio::test]
    async fn cancel_removes_the_staged_extraction() {
        let dir = test_dir("extract-cancel");
        let audio = dir.join("out.ac3");
        let mut spec = job_spec(dir.join("out.mkv"));
        spec.destination = Destination::Untouched;
        spec.extracts = vec![Extraction::track(TrackRef::input(1), &audio)];
        let staged = extract::staging_path(&audio);

        let steps = vec![Step::Script {
            script: hanging_script(&staged),
        }];
        let mut running = scripted(&bogus_tools(), &spec, steps);
        assert!(
            until_progress(&mut running.events).await,
            "the step is running"
        );
        assert!(staged.exists());
        running.cancel();

        let result = tokio::time::timeout(std::time::Duration::from_secs(10), running.wait())
            .await
            .expect("cancel must not hang");
        assert!(
            matches!(result, Err(Error::Job(JobError::Cancelled))),
            "got: {result:?}"
        );
        assert!(!staged.exists() && !audio.exists());
    }

    #[tokio::test]
    async fn untouched_job_writes_its_extractions_alone() {
        let dir = test_dir("extract-untouched");
        let audio = dir.join("out.ac3");
        let mut spec = job_spec(dir.join("out.mkv"));
        spec.destination = Destination::Untouched;
        spec.extracts = vec![Extraction::track(TrackRef::input(1), &audio)];

        let steps = vec![Step::Script {
            script: writing_script(&extract::staging_path(&audio), 0),
        }];
        let report = scripted(&bogus_tools(), &spec, steps).wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(matches!(report.verification, Verification::Clean));
        assert!(report.output.is_none(), "no container, no container facts");
        assert!(audio.exists());
        assert_eq!(report.extracted.len(), 1);
        assert_eq!(report.extracted[0].path, audio);
        assert!(report.extracted[0].size.is_some_and(|s| s > 0));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn the_twin_is_reported_with_its_size() {
        let dir = test_dir("extract-twin");
        let subs = dir.join("out.idx");
        let mut spec = job_spec(dir.join("out.mkv"));
        spec.destination = Destination::Untouched;
        // spelled without `.idx`: the pair is staged and lands all the same
        spec.extracts = vec![Extraction::track(TrackRef::input(2), dir.join("out.bin"))];

        let staged = extract::staging_path(&subs);
        let steps = [staged.clone(), staged.with_extension("sub")]
            .iter()
            .map(|path| Step::Script {
                script: writing_script(path, 0),
            })
            .collect();
        let report = scripted_from(&bogus_tools(), &spec, plain(&spec, steps), vobsub_input())
            .wait()
            .await
            .unwrap();

        assert!(
            matches!(report.verification, Verification::Diverged(_)),
            "the bogus ffprobe cannot read the pair back"
        );
        let reported: Vec<(&Path, bool)> = report
            .extracted
            .iter()
            .map(|e| (e.path.as_path(), e.size.is_some_and(|s| s > 0)))
            .collect();
        assert_eq!(
            reported,
            [
                (subs.as_path(), true),
                (dir.join("out.sub").as_path(), true)
            ]
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    /// Plays a tool copying `from` to `to`
    fn copying_script(from: &Path, to: &Path) -> String {
        #[cfg(windows)]
        return format!("copy {} {} > NUL & exit 0", from.display(), to.display());
        #[cfg(not(windows))]
        return format!("cp '{}' '{}'; exit 0", from.display(), to.display());
    }

    #[tokio::test]
    async fn scratch_goes_after_its_last_reader() {
        let dir = test_dir("scratch");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);
        let spec = job_spec(output.clone());
        let mut graph = Graph::new(anchor(&spec));
        let scratch = graph.scratch_path("txt");
        // the first writes the scratch, the second copies it into the output
        graph.add(node(
            writing_script(&scratch, 0),
            Vec::new(),
            vec![scratch.clone()],
        ));
        graph.add(node(
            copying_script(&scratch, &tmp),
            vec![scratch.clone()],
            vec![tmp],
        ));

        let input = crate::testing::info(Vec::new());
        let report = scripted_from(&bogus_tools(), &spec, graph, input)
            .wait()
            .await
            .unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(
            output.exists(),
            "the copy proves the scratch was there for its reader"
        );
        assert!(!scratch.exists());
    }

    #[tokio::test]
    async fn scratch_goes_when_a_step_fails() {
        let dir = test_dir("scratch-failure");
        let output = dir.join("out.mkv");
        let spec = job_spec(output);
        let mut graph = Graph::new(anchor(&spec));
        let scratch = graph.scratch_path("txt");
        // written, then the writer fails before its reader runs
        graph.add(node(
            writing_script(&scratch, 2),
            Vec::new(),
            vec![scratch.clone()],
        ));
        graph.add(node("exit 0", vec![scratch.clone()], Vec::new()));

        let input = crate::testing::info(Vec::new());
        let result = scripted_from(&bogus_tools(), &spec, graph, input)
            .wait()
            .await;

        assert!(result.is_err());
        assert!(!scratch.exists());
    }

    #[tokio::test]
    async fn stale_scratch_goes_and_staged_files_stay() {
        let dir = test_dir("scratch-stale");
        let output = dir.join("out.mkv");
        let tmp = remux::staging_path(&output);
        let spec = job_spec(output.clone());
        let mut graph = Graph::new(anchor(&spec));
        let scratch = graph.scratch_path("txt");
        std::fs::write(&scratch, b"from a crashed run").unwrap();
        // the step writes only its staged file; nobody reads the scratch,
        // so it is freed right after
        graph.add(node(
            writing_script(&tmp, 0),
            Vec::new(),
            vec![scratch.clone(), tmp],
        ));

        let input = crate::testing::info(Vec::new());
        let report = scripted_from(&bogus_tools(), &spec, graph, input)
            .wait()
            .await
            .unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(!scratch.exists(), "stale scratch is the job's to remove");
        assert!(output.exists(), "freeing never touches a staged file");
    }

    #[tokio::test]
    async fn a_source_at_a_scratch_path_is_refused_before_any_step() {
        let dir = test_dir("scratch-alias");
        let output = dir.join("out.mkv");
        let mut spec = job_spec(output.clone());
        let mut graph = Graph::new(anchor(&spec));
        let scratch = graph.scratch_path("txt");
        spec.input = scratch.clone();
        std::fs::write(&scratch, b"precious").unwrap();
        graph.add(node(
            writing_script(&remux::staging_path(&output), 0),
            vec![scratch.clone()],
            Vec::new(),
        ));

        let input = crate::testing::info(Vec::new());
        match scripted_from(&bogus_tools(), &spec, graph, input)
            .wait()
            .await
        {
            Err(Error::InvalidSpec { errors }) => {
                assert_eq!(errors, [SpecError::InputIsStaging]);
            }
            other => panic!("expected the refusal, got: {other:?}"),
        }

        assert_eq!(std::fs::read(&scratch).unwrap(), b"precious");
        assert!(!output.exists(), "nothing ran");
    }
}
