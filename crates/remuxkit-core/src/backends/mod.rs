pub mod ffmpeg;
pub mod ffprobe;
pub mod mediainfo;
pub mod mkvextract;
pub mod mkvmerge;
pub mod mkvpropedit;
pub mod mkvtoolnix;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::AsyncBufReadExt as _;
use tokio::process::{Child, ChildStdout};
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

/// A tool's exit code, `None` when a signal ended it, and the error
/// events it reported
pub(crate) type Exit = (Option<i32>, Vec<String>);

/// Pumps `stdout` into `events`, each line through `parse`, until the
/// tool exits. Cancel kills the tool and comes back `Cancelled`, even
/// while the channel is full. `None` when the handle was dropped
pub(crate) async fn pump(
    child: &mut Child,
    stdout: ChildStdout,
    mut parse: impl FnMut(&str) -> Option<JobEvent>,
    events: &mpsc::Sender<JobEvent>,
    cancel: &Notify,
    done: &mut oneshot::Sender<Result<JobOutcome, JobError>>,
) -> Option<Result<Exit, JobError>> {
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut errors: Vec<String> = Vec::new();

    loop {
        tokio::select! {
            _ = cancel.notified() => {
                kill(child).await;
                return Some(Err(JobError::Cancelled));
            }
            _ = done.closed() => {
                kill(child).await;
                return None;
            }
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    let Some(event) = parse(&line) else { continue };
                    if let JobEvent::Error(message) = &event {
                        errors.push(message.clone());
                    }

                    tokio::select! {
                        _ = events.send(event) => {}
                        _ = cancel.notified() => {
                            kill(child).await;
                            return Some(Err(JobError::Cancelled));
                        }
                        _ = done.closed() => {
                            kill(child).await;
                            return None;
                        }
                    }
                }
                Ok(None) => {
                    let status = child.wait().await.map_err(JobError::Io);
                    return Some(status.map(|status| (status.code(), errors)));
                }
                Err(e) => {
                    kill(child).await;
                    return Some(Err(JobError::Io(e)));
                }
            }
        }
    }
}

async fn kill(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// A shell one-liner, for a test's fake of a tool
#[cfg(test)]
pub(crate) fn script(script: &str) -> tokio::process::Command {
    #[cfg(windows)]
    let (shell, flag) = ("cmd", "/C");
    #[cfg(not(windows))]
    let (shell, flag) = ("sh", "-c");

    let mut cmd = command(Path::new(shell));
    cmd.args([flag, script]);
    cmd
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
    cmd.env(AMD_SWITCHABLE_GRAPHICS_OFF, "1");

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    // a terminal's Ctrl+C goes to its whole process group, and the job
    // stops each tool itself
    #[cfg(unix)]
    cmd.process_group(0);

    cmd
}

/// `program` as a command for a blocking thread, without a console window
pub(crate) fn blocking_command(program: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env(AMD_SWITCHABLE_GRAPHICS_OFF, "1");

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    cmd
}

/// The Windows creation flag that keeps a console window from flashing
/// when a GUI process spawns a tool
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The variable that turns off AMD's switchable-graphics Vulkan layer in a
/// program it is set for. AMD's driver loads the layer into every Vulkan
/// program, to pick a GPU for a program that draws on a screen. The tools
/// draw on none. Some driver versions hide another vendor's GPU behind
/// the layer
const AMD_SWITCHABLE_GRAPHICS_OFF: &str = "DISABLE_LAYER_AMD_SWITCHABLE_GRAPHICS_1";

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
