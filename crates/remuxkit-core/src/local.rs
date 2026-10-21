use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use tokio::sync::{Notify, mpsc, oneshot};

use crate::backends::{Job, JobHandle};
use crate::job::{JobError, JobEvent, JobOutcome};

/// What a blocking closure reports through while it runs
pub(crate) struct Sink {
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<AtomicBool>,
}

impl Sink {
    /// Progress is lossy: a full channel drops the event
    pub(crate) fn progress(&self, share: f32) {
        let _ = self.events.try_send(JobEvent::Progress(share));
    }

    pub(crate) fn decoder(&self, decoder: String) {
        let _ = self.events.blocking_send(JobEvent::Decoder(decoder));
    }

    pub(crate) fn measuring_device(&self, device: String) {
        let _ = self.events.blocking_send(JobEvent::MeasuringDevice(device));
    }

    pub(crate) fn encoder(&self, encoder: String) {
        let _ = self.events.blocking_send(JobEvent::Encoder(encoder));
    }

    pub(crate) fn warning(&self, message: String) {
        let _ = self.events.blocking_send(JobEvent::Warning(message));
    }

    pub(crate) fn error(&self, message: String) {
        let _ = self.events.blocking_send(JobEvent::Error(message));
    }

    /// Set once the job is cancelled or abandoned
    pub(crate) fn cancel(&self) -> &AtomicBool {
        &self.cancel
    }

    #[cfg(test)]
    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }
}

/// A blocking closure as a job: its events on the channel, its outcome on
/// the oneshot, cancel and abandon through the flag. Must be called from
/// within a tokio runtime
pub(crate) fn spawn<F>(work: F) -> Job
where
    F: FnOnce(&Sink) -> Result<JobOutcome, JobError> + Send + 'static,
{
    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let flag = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = oneshot::channel();
    let (out_tx, out_rx) = oneshot::channel();

    let sink = Sink {
        events: events_tx,
        cancel: Arc::clone(&flag),
    };
    tokio::task::spawn_blocking(move || {
        let _ = out_tx.send(work(&sink));
    });

    let notify = Arc::clone(&cancel);
    tokio::spawn(async move {
        let mut out_rx = out_rx;
        let mut done_tx = done_tx;
        let outcome = tokio::select! {
            outcome = &mut out_rx => outcome,
            _ = async {
                tokio::select! {
                    _ = notify.notified() => {}
                    _ = done_tx.closed() => {}
                }
            } => {
                flag.store(true, Relaxed);
                out_rx.await
            }
        };
        // the worker sends nothing only when the work panicked
        let vanished = || {
            Err(JobError::Conversion {
                errors: vec!["the pass panicked".to_owned()],
            })
        };
        let _ = done_tx.send(outcome.unwrap_or_else(|_| vanished()));
    });

    Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    async fn drain(mut events: mpsc::Receiver<JobEvent>) -> Vec<JobEvent> {
        let mut out = Vec::new();
        while let Some(event) = events.recv().await {
            out.push(event);
        }
        out
    }

    #[tokio::test]
    async fn the_outcome_and_the_events_come_through() {
        let job = spawn(|sink| {
            sink.progress(0.5);
            sink.warning("odd".to_owned());
            Ok(JobOutcome::SuccessWithWarnings)
        });
        assert_eq!(
            job.handle.wait().await.unwrap(),
            JobOutcome::SuccessWithWarnings
        );
        assert_eq!(
            drain(job.events).await,
            [JobEvent::Progress(0.5), JobEvent::Warning("odd".to_owned())]
        );

        let job = spawn(|sink| {
            sink.error("bad RPU".to_owned());
            Err(JobError::Conversion {
                errors: vec!["bad RPU".to_owned()],
            })
        });
        let outcome = job.handle.wait().await;
        assert!(matches!(outcome, Err(JobError::Conversion { errors }) if errors == ["bad RPU"]));
        assert_eq!(
            drain(job.events).await,
            [JobEvent::Error("bad RPU".to_owned())]
        );

        let job = spawn(|_| panic!("boom"));
        let outcome = job.handle.wait().await;
        assert!(
            matches!(outcome, Err(JobError::Conversion { ref errors }) if errors == &["the pass panicked"]),
            "got: {outcome:?}"
        );
    }

    /// Work that runs until the flag is set
    fn until_cancelled(sink: &Sink) -> Result<JobOutcome, JobError> {
        sink.progress(0.1);
        while !sink.cancelled() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(JobError::Cancelled)
    }

    #[tokio::test]
    async fn cancel_sets_the_flag_and_the_work_ends_cancelled() {
        let Job { mut events, handle } = spawn(until_cancelled);
        assert_eq!(events.recv().await, Some(JobEvent::Progress(0.1)));
        handle.cancel();

        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .expect("cancel must not hang");
        assert!(matches!(outcome, Err(JobError::Cancelled)));
    }

    #[tokio::test]
    async fn a_dropped_handle_cancels_the_work() {
        let seen = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&seen);
        let job = spawn(move |sink| {
            let outcome = until_cancelled(sink);
            finished.store(true, Relaxed);
            outcome
        });
        drop(job);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !seen.load(Relaxed) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the work never saw the drop"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
