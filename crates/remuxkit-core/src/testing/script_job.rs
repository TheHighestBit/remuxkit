use std::process::Stdio;
use std::sync::Arc;

use tokio::process::{Child, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::backends::{Job, JobHandle, pump, script, spawn_child};
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};

/// A shell one-liner playing a tool
pub(crate) fn spawn_script(script_line: &str) -> Result<Job, Error> {
    let mut cmd = script(script_line);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = spawn_child(&mut cmd).map_err(|source| Error::JobSpawn {
        tool: "script",
        source,
    })?;
    let stdout = child.stdout.take().expect("stdout was piped");

    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(drive(child, stdout, events_tx, driver_cancel, done_tx));

    Ok(Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    })
}

/// Pumps parsed stdout lines into the event channel and reports the
/// outcome through the handle
async fn drive(
    mut child: Child,
    stdout: ChildStdout,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let Some(ended) = pump(&mut child, stdout, event, &events, &cancel, &mut done).await else {
        return;
    };

    let _ = done.send(ended.and_then(|(code, errors)| outcome(code, errors)));
}

/// Map one stdout line of a script to an event: `#GUI#progress 42%`,
/// `#GUI#warning …`, `#GUI#error …`
fn event(line: &str) -> Option<JobEvent> {
    let rest = line.strip_prefix("#GUI#")?;

    if let Some(progress) = rest.strip_prefix("progress ") {
        let percent: f32 = progress.trim().strip_suffix('%')?.parse().ok()?;
        return percent
            .is_finite()
            .then(|| JobEvent::Progress((percent / 100.0).clamp(0.0, 1.0)));
    }

    if let Some(warning) = rest.strip_prefix("warning ") {
        return Some(JobEvent::Warning(warning.trim().to_owned()));
    }

    if let Some(error) = rest.strip_prefix("error ") {
        return Some(JobEvent::Error(error.trim().to_owned()));
    }

    None
}

/// Exit semantics: 0 clean, 1 success with warnings, everything else
/// failure
fn outcome(code: Option<i32>, errors: Vec<String>) -> Result<JobOutcome, JobError> {
    match code {
        Some(0) => Ok(JobOutcome::Success),
        Some(1) => Ok(JobOutcome::SuccessWithWarnings),
        code => Err(JobError::Failed { code, errors }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn drain(job: &mut Job) -> Vec<JobEvent> {
        let mut events = Vec::new();
        while let Some(e) = job.events.recv().await {
            events.push(e);
        }
        events
    }

    #[tokio::test]
    async fn job_streams_events_and_reports_warning_outcome() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 50% & echo noise & echo #GUI#warning boo & exit 1";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 50%'; echo noise; echo '#GUI#warning boo'; exit 1";

        let mut job = spawn_script(script).unwrap();
        assert_eq!(
            drain(&mut job).await,
            vec![JobEvent::Progress(0.5), JobEvent::Warning("boo".to_owned())]
        );
        assert!(matches!(
            job.handle.wait().await,
            Ok(JobOutcome::SuccessWithWarnings)
        ));
    }

    #[tokio::test]
    async fn job_success_and_failure_exit_codes() {
        #[cfg(windows)]
        let ok_script = "echo #GUI#progress 100% & exit 0";
        #[cfg(not(windows))]
        let ok_script = "echo '#GUI#progress 100%'; exit 0";

        let mut job = spawn_script(ok_script).unwrap();
        drain(&mut job).await;
        assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));

        #[cfg(windows)]
        let fail_script = "echo #GUI#error boom & exit 2";
        #[cfg(not(windows))]
        let fail_script = "echo '#GUI#error boom'; exit 2";

        let mut job = spawn_script(fail_script).unwrap();
        assert_eq!(
            drain(&mut job).await,
            vec![JobEvent::Error("boom".to_owned())]
        );
        match job.handle.wait().await {
            Err(JobError::Failed {
                code: Some(2),
                errors,
            }) => assert_eq!(errors, ["boom"]),
            other => panic!("expected Failed with code 2, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancellation_kills_the_child() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 10% & ping -n 30 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 10%'; sleep 30";

        let mut job = spawn_script(script).unwrap();
        assert!(job.events.recv().await.is_some(), "the job is running");

        job.handle.cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), job.handle.wait())
            .await
            .expect("cancellation must not hang");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn cancel_works_while_event_channel_is_full() {
        // far more events than the channel's capacity, then a long sleep
        #[cfg(windows)]
        let script =
            "(for /L %i in (1,1,400) do @echo #GUI#progress 50%) & ping -n 60 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script =
            "i=0; while [ $i -lt 400 ]; do echo '#GUI#progress 50%'; i=$((i+1)); done; sleep 60";

        let mut job = spawn_script(script).unwrap();
        assert!(job.events.recv().await.is_some(), "the job is running");

        // stop draining and let the driver fill the channel to the brim
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        job.handle.cancel();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), job.handle.wait())
            .await
            .expect("cancel must reach a driver blocked on a full event channel");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn abandoned_handle_kills_the_child() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 10% & ping -n 60 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 10%'; sleep 60";

        let mut job = spawn_script(script).unwrap();
        assert!(job.events.recv().await.is_some(), "the job is running");

        // e.g. a GUI task aborted without waiting for the outcome
        drop(job.handle);

        // the driver must kill the child and exit, closing the stream
        let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while job.events.recv().await.is_some() {}
        })
        .await;
        assert!(
            drained.is_ok(),
            "the driver must exit once the handle is dropped"
        );
    }
}
