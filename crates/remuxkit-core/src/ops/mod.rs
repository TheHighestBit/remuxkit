pub mod extract;
// TODO: `compile` builds one once the steps carry their files
#[allow(dead_code)]
pub(crate) mod graph;
pub(crate) mod remux;

use std::ffi::OsString;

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

/// The steps that realize `spec`, in order
pub(crate) fn compile(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Step> {
    // the extractions first: a cancel during the long read is a clean
    // cancel even when the container step cannot be interrupted
    let mut steps: Vec<Step> = (0..=spec.extras.len())
        .map(|source| mkvextract::args(spec, source))
        .filter(|args| !args.is_empty())
        .map(|args| Step::Extract { args })
        .collect();

    match &spec.destination {
        Destination::NewFile { .. } => steps.push(Step::Remux {
            args: mkvmerge::args(spec, probes),
        }),
        Destination::InPlace => steps.push(Step::EditInPlace {
            args: mkvpropedit::args(spec, probes),
        }),
        Destination::Untouched => {}
    }

    steps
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
    use super::*;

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
}
