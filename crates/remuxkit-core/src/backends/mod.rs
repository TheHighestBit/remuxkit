pub mod dovi_tool;
pub mod ffprobe;
pub mod mediainfo;
pub mod mkvextract;
pub mod mkvmerge;
pub mod mkvpropedit;
pub mod mkvtoolnix;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::sync::{Notify, mpsc, oneshot};

use crate::job::{JobError, JobEvent, JobOutcome};

/// A running tool: the live event stream plus the control handle
pub(crate) struct Job {
    pub(crate) events: mpsc::Receiver<JobEvent>,
    pub(crate) handle: JobHandle,
}

/// Control side of a running job
pub(crate) struct JobHandle {
    pub(crate) cancel: Arc<Notify>,
    pub(crate) outcome: oneshot::Receiver<Result<JobOutcome, JobError>>,
}

impl JobHandle {
    /// Ask the job to stop; the child process is killed. Idempotent
    pub(crate) fn cancel(&self) {
        self.cancel.notify_one();
    }

    /// Wait for the job to finish
    pub(crate) async fn wait(mut self) -> Result<JobOutcome, JobError> {
        self.finished().await
    }

    /// The outcome, once the job is finished. Borrowed, so a step can
    /// wait for it beside the stream
    pub(crate) async fn finished(&mut self) -> Result<JobOutcome, JobError> {
        (&mut self.outcome).await.unwrap_or_else(|_| {
            Err(JobError::Io(std::io::Error::other(
                "the job driver vanished",
            )))
        })
    }
}

/// Timeout for tools that would wedge the GUI if they never return
pub(crate) const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// `cmd.output()` within `limit`
pub(crate) async fn output_within(
    limit: std::time::Duration,
    cmd: &mut tokio::process::Command,
) -> Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed> {
    tokio::time::timeout(limit, cmd.output()).await
}

pub(crate) fn command(program: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);

    // Keep a console window from flashing when spawned from a GUI process
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    cmd
}

/// A path like `-weird.mkv` must reach the tool as a path, not get parsed
/// as an option
pub(crate) fn absolute_input(input: &Path) -> PathBuf {
    std::path::absolute(input).unwrap_or_else(|_| input.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stalled_tool_times_out() {
        // the stalled program itself, not a shell wrapper: killing the
        // shell would orphan the child, which lingers holding the pipes
        #[cfg(windows)]
        let (prog, args) = ("ping", ["-n", "30", "127.0.0.1"]);
        #[cfg(not(windows))]
        let (prog, args) = ("sleep", ["30"]);

        let mut cmd = command(Path::new(prog));
        cmd.args(args);
        let out = output_within(std::time::Duration::from_millis(200), &mut cmd).await;
        assert!(out.is_err(), "a stalled child must not be awaited forever");
    }
}
