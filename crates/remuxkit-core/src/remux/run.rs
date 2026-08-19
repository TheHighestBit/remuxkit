use tokio::sync::{Notify, mpsc};

use super::plan::Step;
use crate::error::Error;
use crate::job::{Job, JobEvent, JobOutcome};
use crate::tools::Tools;

/// What the driver lends a step
pub(super) struct StepContext<'a> {
    pub(super) tools: &'a Tools,
    pub(super) events: &'a mpsc::Sender<JobEvent>,
    pub(super) cancel: &'a Notify,
}

#[cfg_attr(not(test), expect(dead_code, reason = "the driver arrives with run()"))]
impl Step {
    pub(super) async fn run(&self, ctx: &StepContext<'_>) -> Result<JobOutcome, Error> {
        let mut job = self.spawn(ctx.tools)?;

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

        job.handle.cancel();
        job.handle.wait().await.map_err(Error::Job)
    }

    fn spawn(&self, tools: &Tools) -> Result<Job, Error> {
        match self {
            Step::Mkvmerge { args } => tools.spawn_mkvmerge_job(args),
            #[cfg(test)]
            Step::Script { script } => crate::tools::spawn_script_job(script),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobError;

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
        let outcome = Step::Script { script }.run(&ctx.borrow()).await.unwrap();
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
        let step = Step::Script { script };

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

        let step = Step::Mkvmerge { args: Vec::new() };
        match step.run(&ctx.borrow()).await {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvmerge"),
            other => panic!("expected JobSpawn, got: {other:?}"),
        }
    }
}
