//! Remux is a compiler: [`RemuxSpec`] is the declarative intent document,
//! mkvmerge is the backend
//!
//! ```text
//! MediaInfo ──> RemuxSpec ──> validate ──> mkvmerge args ──> Job ──> verify
//!  (probe)      (intent)      (pure)        (pure)          (tools)  (probe again)
//! ```

mod args;
mod spec;
mod verify;

pub use args::to_mkvmerge_args;
pub use spec::{Edit, RemuxSpec, SpecError, TrackKind, TrackSelection};
pub use verify::Divergence;

use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::job::{JobCanceller, JobEvent, JobHandle, JobOutcome};
use crate::probe;
use crate::tools::Tools;

/// Start a remux job
///
/// Must be called from within a tokio runtime.
pub async fn remux(tools: &Tools, spec: &RemuxSpec) -> Result<RunningRemux, Error> {
    let current = probe::probe_with(tools, &spec.input).await?;
    spec.validate(&current)
        .map_err(|errors| Error::InvalidSpec { errors })?;

    let tmp = tmp_path(&spec.output);
    let owns_tmp = !tmp.exists();
    let staged = RemuxSpec {
        output: tmp.clone(),
        ..spec.clone()
    };
    let job = tools.spawn_mkvmerge_job(&to_mkvmerge_args(&staged))?;

    Ok(RunningRemux {
        events: job.events,
        handle: job.handle,
        tools: tools.clone(),
        spec: spec.clone(),
        tmp,
        owns_tmp,
    })
}

/// A remux in flight
pub struct RunningRemux {
    /// Progress and warnings, live
    pub events: tokio::sync::mpsc::Receiver<JobEvent>,
    handle: JobHandle,
    tools: Tools,
    spec: RemuxSpec,
    tmp: PathBuf,
    owns_tmp: bool,
}

impl RunningRemux {
    /// Ask mkvmerge to stop; the temp file is cleaned up by [`Self::wait`]
    pub fn cancel(&self) {
        self.handle.cancel();
    }

    /// A cloneable cancel signal that outlives this value
    pub fn canceller(&self) -> JobCanceller {
        self.handle.canceller()
    }

    /// Wait for mkvmerge to finish.
    ///
    /// On success the temp file is moved over the target, then the output
    /// is re-probed and checked against the spec
    pub async fn wait(self) -> Result<RemuxReport, Error> {
        let outcome = match self.handle.wait().await {
            Ok(outcome) => outcome,
            Err(e) => {
                if self.owns_tmp {
                    let _ = tokio::fs::remove_file(&self.tmp).await;
                }
                return Err(Error::Job(e));
            }
        };

        tokio::fs::rename(&self.tmp, &self.spec.output)
            .await
            .map_err(|source| Error::Finalize {
                tmp: self.tmp.clone(),
                source,
            })?;

        let verification = match probe::probe_with(&self.tools, &self.spec.output).await {
            Ok(output) => match verify::verify(&self.spec, &output) {
                d if d.is_empty() => Verification::Clean,
                d => Verification::Diverged(d),
            },
            Err(e) => Verification::Failed(e),
        };

        Ok(RemuxReport {
            outcome,
            verification,
        })
    }
}

/// The final word on a finished remux
#[derive(Debug)]
pub struct RemuxReport {
    pub outcome: JobOutcome,
    pub verification: Verification,
}

/// Post-remux verification
#[derive(Debug)]
pub enum Verification {
    /// The output matches the spec
    Clean,
    /// The output exists and may still be usable
    Diverged(Vec<Divergence>),
    /// The output could not be probed at all
    Failed(Error),
}

/// `out.mkv` is written as `out.mkv.remuxkit-tmp` until it is complete
fn tmp_path(output: &Path) -> PathBuf {
    let mut os = output.as_os_str().to_owned();
    os.push(".remuxkit-tmp");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobError;
    use std::sync::Arc;
    use tokio::sync::{Notify, mpsc, oneshot};

    /// A RunningRemux whose job already ended with `result`, without any
    /// subprocess involved
    fn finished(
        result: Result<JobOutcome, JobError>,
        tools: Tools,
        output: PathBuf,
        tmp: PathBuf,
        owns_tmp: bool,
    ) -> RunningRemux {
        let (done_tx, done_rx) = oneshot::channel();
        done_tx.send(result).unwrap();
        let (_events_tx, events) = mpsc::channel(1);

        RunningRemux {
            events,
            handle: JobHandle::new(Arc::new(Notify::new()), done_rx),
            tools,
            spec: RemuxSpec {
                input: PathBuf::from("in.mkv"),
                output,
                title: Edit::Keep,
                tracks: Vec::new(),
                keep_chapters: true,
                keep_attachments: true,
            },
            tmp,
            owns_tmp,
        }
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("remuxkit-facade-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tmp_path_is_a_sibling() {
        assert_eq!(
            tmp_path(Path::new("a/out.mkv")),
            Path::new("a/out.mkv.remuxkit-tmp")
        );
    }

    #[tokio::test]
    async fn failed_job_removes_the_temp_file() {
        let dir = test_dir("cancelled");
        let output = dir.join("out.mkv");
        let tmp = tmp_path(&output);
        std::fs::write(&tmp, b"half-written").unwrap();

        let running = finished(
            Err(JobError::Cancelled),
            Tools::default(),
            output.clone(),
            tmp.clone(),
            true,
        );
        match running.wait().await {
            Err(Error::Job(JobError::Cancelled)) => {}
            other => panic!("expected the cancellation, got: {other:?}"),
        }

        assert!(!tmp.exists(), "the half-file must be cleaned up");
        assert!(!output.exists(), "the target must never be touched");
    }

    #[tokio::test]
    async fn preexisting_file_at_staging_path_is_never_deleted() {
        let dir = test_dir("alias");
        let output = dir.join("out.mkv");
        let tmp = tmp_path(&output);
        std::fs::write(&tmp, b"not ours").unwrap();

        // the job failed and did not create the staging file itself
        let running = finished(
            Err(JobError::Failed {
                code: Some(2),
                errors: Vec::new(),
            }),
            Tools::default(),
            output,
            tmp.clone(),
            false,
        );
        assert!(running.wait().await.is_err());

        assert_eq!(
            std::fs::read(&tmp).unwrap(),
            b"not ours",
            "cleanup must not delete a file the job did not create"
        );
        std::fs::remove_file(&tmp).unwrap();
    }

    #[tokio::test]
    async fn successful_job_moves_the_temp_into_place() {
        let dir = test_dir("success");
        let output = dir.join("out.mkv");
        let tmp = tmp_path(&output);
        std::fs::write(&tmp, b"finished output").unwrap();

        // bogus tools: the rename must happen even when the verification
        // probe cannot run
        let tools = Tools {
            ffprobe: "definitely-not-a-real-ffprobe".into(),
            ..Default::default()
        };
        let running = finished(
            Ok(JobOutcome::Success),
            tools,
            output.clone(),
            tmp.clone(),
            true,
        );
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success);
        assert!(matches!(report.verification, Verification::Failed(_)));
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&output).unwrap(), b"finished output");
    }
}
