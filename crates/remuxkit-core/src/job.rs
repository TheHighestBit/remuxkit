use std::sync::Arc;

use tokio::sync::{Notify, mpsc, oneshot};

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

    #[error("failed to read the tool's output")]
    Io(#[from] std::io::Error),
}

/// A running job: the live event stream plus the control handle
pub struct Job {
    pub events: mpsc::Receiver<JobEvent>,
    pub handle: JobHandle,
}

/// Control side of a running job
pub struct JobHandle {
    cancel: Arc<Notify>,
    outcome: oneshot::Receiver<Result<JobOutcome, JobError>>,
}

impl JobHandle {
    pub(crate) fn new(
        cancel: Arc<Notify>,
        outcome: oneshot::Receiver<Result<JobOutcome, JobError>>,
    ) -> JobHandle {
        JobHandle { cancel, outcome }
    }

    /// Ask the job to stop; the child process is killed. Idempotent
    pub fn cancel(&self) {
        self.cancel.notify_one();
    }

    /// A cloneable cancel signal that outlives the handle, for a UI that
    /// awaits [`JobHandle::wait`] in one place and cancels from another
    pub fn canceller(&self) -> JobCanceller {
        JobCanceller(Arc::clone(&self.cancel))
    }

    /// Wait for the job to finish
    pub async fn wait(self) -> Result<JobOutcome, JobError> {
        self.outcome.await.unwrap_or_else(|_| {
            Err(JobError::Io(std::io::Error::other(
                "the job driver vanished",
            )))
        })
    }
}

/// Detached cancel signal for a running job, from [`JobHandle::canceller`]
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

/// Map one stdout line of mkvmerge's `--gui-mode` protocol to an event:
/// `#GUI#progress 42%`, `#GUI#warning …`, `#GUI#error …`.
pub(crate) fn mkvmerge_event(line: &str) -> Option<JobEvent> {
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

/// mkvmerge exit semantics: 0 clean, 1 success with warnings, everything
/// else failure
pub(crate) fn mkvmerge_outcome(
    code: Option<i32>,
    errors: Vec<String>,
) -> Result<JobOutcome, JobError> {
    match code {
        Some(0) => Ok(JobOutcome::Success),
        Some(1) => Ok(JobOutcome::SuccessWithWarnings),
        code => Err(JobError::Failed { code, errors }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_lines() {
        let cases: &[(&str, Option<f32>)] = &[
            ("#GUI#progress 0%", Some(0.0)),
            ("#GUI#progress 42%", Some(0.42)),
            ("#GUI#progress 100%", Some(1.0)),
            ("#GUI#progress 250%", Some(1.0)), // clamped
            ("#GUI#progress 42.5%", Some(0.425)),
            ("#GUI#progress 42% ", Some(0.42)), // shell noise tolerated
            ("#GUI#progress 42", None),
            ("#GUI#progress %", None),
            ("#GUI#progress nan%", None),
            ("#GUI#progress inf%", None),
            ("#GUI#progress", None), // no trailing space, not the token
        ];

        for (line, expected) in cases {
            let got = match mkvmerge_event(line) {
                Some(JobEvent::Progress(p)) => Some(p),
                None => None,
                other => panic!("unexpected event for {line:?}: {other:?}"),
            };
            match (got, expected) {
                (Some(g), Some(e)) => {
                    assert!((g - e).abs() < 1e-6, "line: {line:?}, got {g}, want {e}")
                }
                (g, e) => assert_eq!(g.is_some(), e.is_some(), "line: {line:?}, got {g:?}"),
            }
        }
    }

    #[test]
    fn parses_message_and_noise_lines() {
        assert_eq!(
            mkvmerge_event("#GUI#warning the FLAC header extraction failed"),
            Some(JobEvent::Warning(
                "the FLAC header extraction failed".to_owned()
            )),
        );
        assert_eq!(
            mkvmerge_event("#GUI#error quitting: file not found"),
            Some(JobEvent::Error("quitting: file not found".to_owned())),
        );

        // everything else is passthrough noise
        for line in [
            "",
            "#GUI#",
            "#GUI#begin_scanning_playlists",
            "#GUI#end_scanning_playlists",
            "mkvmerge v92.0 ('Everglow') 64-bit",
            "The file is being fixed, part 1/4...",
            "Progress: 100%",
        ] {
            assert_eq!(mkvmerge_event(line), None, "line: {line:?}");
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
}
