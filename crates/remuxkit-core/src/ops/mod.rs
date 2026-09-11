pub mod extract;
pub(crate) mod graph;
pub(crate) mod remux;

use std::ffi::OsString;
use std::path::Path;

use tokio::sync::{Notify, mpsc};

#[cfg(test)]
use crate::backends::mkvtoolnix;
use crate::backends::mkvtoolnix::Job;
use crate::backends::{mkvextract, mkvmerge, mkvpropedit};
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};
use crate::plan::{StepInfo, StepKind};
use crate::probe::MediaInfo;
use crate::spec::{Destination, RemuxSpec};
use crate::tools::Tools;
use graph::{Graph, Node};

/// Appended to a path while a job is writing it
pub(crate) const STAGING_SUFFIX: &str = ".remuxkit-tmp";

/// One tool run of a job; the frontends only ever see its [`StepInfo`]
pub(crate) enum Step {
    /// Extracts tracks and attachments from one source file
    Extract { args: Vec<OsString> },
    /// Writes the new container
    Remux { args: Vec<OsString> },
    /// Edits the source file itself
    EditInPlace { args: Vec<OsString> },
    /// A shell one-liner standing in for a tool
    #[cfg(test)]
    Script { script: String },
}

/// The steps that realize `spec`, with the files each touches
pub(crate) fn compile(spec: &RemuxSpec, probes: &[MediaInfo], anchor: &Path) -> Graph {
    let mut graph = Graph::new(anchor);

    // the extractions first: a cancel during the long read is a clean
    // cancel even when the container step cannot be interrupted
    for source in 0..=spec.extras.len() {
        let args = mkvextract::args(spec, source);
        if args.is_empty() {
            continue;
        }

        graph.add(Node {
            step: Step::Extract { args },
            reads: spec
                .source_path(source)
                .map(Path::to_owned)
                .into_iter()
                .collect(),
            writes: spec
                .extracts
                .iter()
                .filter(|e| e.source() == source)
                .flat_map(|e| e.files(probes))
                .collect(),
            rewrites: None,
            track: None,
        });
    }

    let attached = spec.attached_files().map(|(path, _)| path.to_owned());
    match &spec.destination {
        Destination::NewFile { path } => {
            // mkvmerge opens the input and every extra with a kept track
            let sources = spec
                .sources()
                .enumerate()
                .filter(|(source, _)| {
                    *source == 0 || spec.tracks.iter().any(|t| t.source == *source)
                })
                .map(|(_, path)| path.to_owned());

            graph.add(Node {
                step: Step::Remux {
                    args: mkvmerge::args(spec, probes),
                },
                reads: sources.chain(attached).collect(),
                writes: vec![path.clone()],
                rewrites: None,
                track: None,
            });
        }
        Destination::InPlace => {
            graph.add(Node {
                step: Step::EditInPlace {
                    args: mkvpropedit::args(spec, probes),
                },
                reads: attached.collect(),
                writes: Vec::new(),
                rewrites: Some(spec.input.clone()),
                track: None,
            });
        }
        Destination::Untouched => {}
    }

    graph
}

impl Step {
    pub(crate) fn info(&self) -> StepInfo {
        let (title, engine, kind) = match self {
            Step::Extract { .. } => ("extract", "mkvextract", StepKind::Extract),
            Step::Remux { .. } => ("remux", "mkvmerge", StepKind::Remux),
            Step::EditInPlace { .. } => ("edit in place", "mkvpropedit", StepKind::EditInPlace),
            #[cfg(test)]
            Step::Script { .. } => ("script", "script", StepKind::Remux),
        };

        StepInfo {
            title: title.to_owned(),
            engine,
            kind,
            interruptible: self.interruptible(),
        }
    }

    /// Whether cancel may kill the tool mid-run. mkvpropedit rewrites the
    /// source file, so once started it must always run to completion
    pub(crate) fn interruptible(&self) -> bool {
        !matches!(self, Step::EditInPlace { .. })
    }

    pub(crate) async fn run(&self, ctx: &StepContext<'_>) -> Result<JobOutcome, Error> {
        let mut job = self.spawn(ctx.tools)?;

        if !self.interruptible() {
            while let Some(event) = job.events.recv().await {
                let _ = ctx.events.send(event).await;
            }

            return job.handle.wait().await.map_err(Error::Job);
        }

        loop {
            tokio::select! {
                _ = ctx.cancel.notified() => break,
                event = job.events.recv() => match event {
                    // a send error means nobody is listening; the step
                    // still runs to its end
                    Some(event) => tokio::select! {
                        _ = ctx.events.send(event) => {}
                        // the consumer stopped draining and the channel
                        // is full: cancel must still get through
                        _ = ctx.cancel.notified() => break,
                    },
                    None => return job.handle.wait().await.map_err(Error::Job),
                },
            }
        }

        // cancelled even when the child already finished, since the
        // outcome it left is not what the user asked for and needs
        // to be cleaned up
        job.handle.cancel();
        let _ = job.handle.wait().await;
        Err(Error::Job(JobError::Cancelled))
    }

    fn spawn(&self, tools: &Tools) -> Result<Job, Error> {
        match self {
            Step::Extract { args } => mkvextract::spawn(tools, args),
            Step::Remux { args } => mkvmerge::spawn(tools, args),
            Step::EditInPlace { args } => mkvpropedit::spawn(tools, args),
            #[cfg(test)]
            Step::Script { script } => mkvtoolnix::spawn_script(script),
        }
    }
}

/// What the driver lends a step
pub(crate) struct StepContext<'a> {
    pub(crate) tools: &'a Tools,
    pub(crate) events: &'a mpsc::Sender<JobEvent>,
    pub(crate) cancel: &'a Notify,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::spec::{AttachmentSelection, Edit, Extraction, TrackRef};
    use crate::testing::{info, video};

    struct TestCtx {
        tools: Tools,
        events: mpsc::Sender<JobEvent>,
        cancel: Notify,
    }

    impl TestCtx {
        fn new() -> (TestCtx, mpsc::Receiver<JobEvent>) {
            let (events, rx) = mpsc::channel(16);
            let ctx = TestCtx {
                tools: Tools::default(),
                events,
                cancel: Notify::new(),
            };
            (ctx, rx)
        }

        fn borrow(&self) -> StepContext<'_> {
            StepContext {
                tools: &self.tools,
                events: &self.events,
                cancel: &self.cancel,
            }
        }
    }

    #[tokio::test]
    async fn script_step_forwards_events_and_outcome() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 50% & echo #GUI#warning boo & exit 1";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 50%'; echo '#GUI#warning boo'; exit 1";

        let (ctx, mut rx) = TestCtx::new();
        let step = Step::Script {
            script: script.to_owned(),
        };
        let outcome = step.run(&ctx.borrow()).await.unwrap();
        assert_eq!(outcome, JobOutcome::SuccessWithWarnings);

        drop(ctx);
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        assert_eq!(
            events,
            vec![JobEvent::Progress(0.5), JobEvent::Warning("boo".to_owned())]
        );
    }

    #[tokio::test]
    async fn cancel_kills_a_running_step() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 10% & ping -n 30 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 10%'; sleep 30";

        let (ctx, mut rx) = TestCtx::new();
        let step = Step::Script {
            script: script.to_owned(),
        };

        // cancel once the first event proves the child is running
        let step_ctx = ctx.borrow();
        let timeout = std::time::Duration::from_secs(10);
        let (result, ()) = tokio::time::timeout(timeout, async {
            tokio::join!(step.run(&step_ctx), async {
                assert!(rx.recv().await.is_some(), "the step is running");
                ctx.cancel.notify_one();
            })
        })
        .await
        .expect("cancel must not hang");

        assert!(
            matches!(result, Err(Error::Job(JobError::Cancelled))),
            "got: {result:?}"
        );
    }

    #[tokio::test]
    async fn spawn_failure_is_reported() {
        let (mut ctx, _rx) = TestCtx::new();
        ctx.tools.mkvmerge = "definitely-not-a-real-mkvmerge".into();

        let step = Step::Remux { args: Vec::new() };
        match step.run(&ctx.borrow()).await {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvmerge"),
            other => panic!("expected JobSpawn, got: {other:?}"),
        }
    }

    /// An extraction from the input and one from an extra nothing keeps,
    /// and a file to attach
    fn spec(destination: Destination) -> RemuxSpec {
        RemuxSpec {
            input: "in.mkv".into(),
            extras: vec!["extra.mkv".into()],
            destination,
            overwrite: false,
            title: Edit::Keep,
            tracks: Vec::new(),
            keep_chapters: true,
            attachments: vec![AttachmentSelection::Attach {
                path: "font.ttf".into(),
                name: None,
            }],
            extracts: vec![
                Extraction::track(TrackRef::input(0), "video.hevc"),
                Extraction::track(TrackRef { source: 1, id: 0 }, "extra.hevc"),
            ],
            transforms: Vec::new(),
        }
    }

    fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn compiled(destination: Destination) -> Graph {
        let spec = spec(destination);
        compile(&spec, &[info(vec![video(0)])], graph::anchor(&spec))
    }

    #[test]
    fn the_anchor_is_the_output_else_the_first_extraction_else_the_input() {
        assert_eq!(
            graph::anchor(&spec(Destination::new_file("out.mkv"))),
            Path::new("out.mkv")
        );
        assert_eq!(
            graph::anchor(&spec(Destination::InPlace)),
            Path::new("video.hevc")
        );
        let mut untouched = spec(Destination::Untouched);
        untouched.extracts.clear();
        assert_eq!(graph::anchor(&untouched), Path::new("in.mkv"));
    }

    #[test]
    fn compile_names_what_each_step_reads_and_writes() {
        let graph = compiled(Destination::new_file("out.mkv"));
        let order = graph.order().unwrap();
        let &[input, extra, remux] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };

        assert_eq!(graph[input].reads, paths(&["in.mkv"]));
        assert_eq!(graph[input].writes, paths(&["video.hevc"]));
        assert_eq!(graph[extra].reads, paths(&["extra.mkv"]));
        assert_eq!(graph[extra].writes, paths(&["extra.hevc"]));
        // the extra has no kept track, so mkvmerge never opens it
        assert!(matches!(graph[remux].step, Step::Remux { .. }));
        assert_eq!(graph[remux].reads, paths(&["in.mkv", "font.ttf"]));
        assert_eq!(graph[remux].writes, paths(&["out.mkv"]));
    }

    #[test]
    fn an_in_place_edit_rewrites_the_input_after_its_extraction() {
        let graph = compiled(Destination::InPlace);
        let order = graph.order().unwrap();
        let edit = &graph[order[2]];

        assert!(matches!(edit.step, Step::EditInPlace { .. }));
        assert_eq!(edit.rewrites, Some(PathBuf::from("in.mkv")));
        assert_eq!(edit.reads, paths(&["font.ttf"]));
        assert!(edit.writes.is_empty());
        insta::assert_snapshot!("dot-in-place-after-extraction", graph.dot());
    }

    #[test]
    fn untouched_has_no_container_step() {
        let graph = compiled(Destination::Untouched);

        assert_eq!(graph.order().unwrap().len(), 2);
    }
}
