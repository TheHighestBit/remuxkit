pub mod ffmpeg;
pub mod ffprobe;
pub mod mkvmerge;
pub mod mkvtoolnix;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::io::AsyncBufReadExt as _;
use tokio::process::{Child, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::job::{JobError, JobEvent, JobOutcome};
use crate::tools::LinkedTool;

/// A running tool: the live event stream plus the control handle
pub(crate) struct Job {
    pub(crate) events: mpsc::Receiver<JobEvent>,
    pub(crate) handle: JobHandle,
}

impl Job {
    /// The job, with `then` run off the async threads once it has ended in
    /// success. `then` gives the job's further warnings, or fails it. A
    /// cancel of the job reaches the job it was made of
    pub(crate) fn then<F>(self, then: F) -> Job
    where
        F: FnOnce() -> Result<Vec<String>, JobError> + Send + 'static,
    {
        enum Next {
            Done(Result<JobOutcome, JobError>),
            Event(Option<JobEvent>),
            Cancel,
        }

        let Job {
            mut events,
            mut handle,
        } = self;
        let (forward, forwarded) = mpsc::channel(256);
        let cancel = Arc::new(Notify::new());
        let heard = Arc::clone(&cancel);
        let first_cancel = Arc::clone(&handle.cancel);
        let (done, outcome) = oneshot::channel();
        tokio::spawn(async move {
            let ended = loop {
                let next = tokio::select! {
                    ended = handle.finished() => Next::Done(ended),
                    event = events.recv() => Next::Event(event),
                    _ = heard.notified() => Next::Cancel,
                };
                match next {
                    Next::Done(ended) => break ended,
                    Next::Event(Some(event)) => {
                        let _ = forward.send(event).await;
                    }
                    Next::Event(None) => break handle.finished().await,
                    Next::Cancel => first_cancel.notify_one(),
                }
            };
            while let Ok(event) = events.try_recv() {
                let _ = forward.send(event).await;
            }

            let outcome = match ended {
                Ok(ended) => match tokio::task::spawn_blocking(then).await {
                    Ok(Ok(warnings)) if warnings.is_empty() => Ok(ended),
                    Ok(Ok(warnings)) => {
                        for warning in warnings {
                            let _ = forward.send(JobEvent::Warning(warning)).await;
                        }
                        Ok(JobOutcome::SuccessWithWarnings)
                    }
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(JobError::Io(std::io::Error::other(
                        "the work after the job panicked",
                    ))),
                },
                failed => failed,
            };
            let _ = done.send(outcome);
        });

        Job {
            events: forwarded,
            handle: JobHandle { cancel, outcome },
        }
    }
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

/// `cmd.output()` within `limit`. The child starts through `spawn_child`
pub(crate) async fn output_within(
    limit: std::time::Duration,
    cmd: &mut tokio::process::Command,
) -> Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    tokio::time::timeout(limit, async { spawn_child(cmd)?.wait_with_output().await }).await
}

/// Held while a child starts. On macOS std makes a pipe in one step and
/// marks it close-on-exec in a second. A child that starts on another
/// thread between the two steps inherits the pipe. A decode that inherits
/// the pipe to another decode's stdin keeps that stdin from ending. The two
/// decodes can then wait on each other without end. A pipe made outside a
/// start must be made while it is held
static CHILD_START: Mutex<()> = Mutex::new(());

/// Starts `cmd` while no other child starts
pub(crate) fn spawn_child(cmd: &mut tokio::process::Command) -> std::io::Result<Child> {
    let _alone = CHILD_START.lock().unwrap_or_else(PoisonError::into_inner);

    cmd.spawn()
}

/// Starts `cmd`, a command for a blocking thread, while no other child
/// starts
pub(crate) fn blocking_spawn_child(
    cmd: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    let _alone = CHILD_START.lock().unwrap_or_else(PoisonError::into_inner);

    cmd.spawn()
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

/// `exe` as a command that runs its linked `tool`
pub(crate) fn linked_command(exe: &Path, tool: LinkedTool) -> tokio::process::Command {
    let mut cmd = command(running_file(exe));
    cmd.arg(tool.selector());
    #[cfg(windows)]
    cmd.creation_flags(DETACHED_PROCESS);

    cmd
}

/// `exe` as a command for a blocking thread that runs its linked `tool`
pub(crate) fn blocking_linked_command(exe: &Path, tool: LinkedTool) -> std::process::Command {
    blocking_selected_command(exe, tool.selector())
}

/// `exe`, a remuxkit binary, as a command for a blocking thread that runs
/// the part of it `selector` picks. The part must start no console
/// program
pub(crate) fn blocking_selected_command(exe: &Path, selector: &str) -> std::process::Command {
    let mut cmd = blocking_command(running_file(exe));
    cmd.arg(selector);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(DETACHED_PROCESS);
    }

    cmd
}

/// The file a child of `exe` starts from. An update that replaces the
/// running binary's file makes `/proc/self/exe` read `<exe> (deleted)`.
/// Only that link still opens the running binary then. `ps` shows a child
/// started from that link under the name "exe"
#[cfg(target_os = "linux")]
fn running_file(exe: &Path) -> &Path {
    const PROC_SELF_EXE: &str = "/proc/self/exe";

    match std::fs::read_link(PROC_SELF_EXE) {
        Ok(link) if replaced(exe, &link) => Path::new(PROC_SELF_EXE),
        _ => exe,
    }
}

#[cfg(not(target_os = "linux"))]
fn running_file(exe: &Path) -> &Path {
    exe
}

/// Whether `link`, read from `/proc/self/exe`, says that an update
/// replaced the file at `exe`
#[cfg(target_os = "linux")]
fn replaced(exe: &Path, link: &Path) -> bool {
    let mut deleted = exe.as_os_str().to_owned();
    deleted.push(" (deleted)");

    link.as_os_str() == deleted
}

/// The Windows creation flag that keeps a console window from flashing
/// when a GUI process spawns a tool
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The Windows creation flag that starts a console program without a
/// console. A linked tool starts with it in place of `CREATE_NO_WINDOW`.
/// The hidden console of `CREATE_NO_WINDOW` costs about 8 ms a start. A
/// tool started this way must not start a console program. That program
/// would open a window
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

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

    /// The events of a job and its outcome, once it has ended
    async fn ended(job: Job) -> (Vec<JobEvent>, Result<JobOutcome, JobError>) {
        let Job { mut events, handle } = job;
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            seen.push(event);
        }

        (seen, handle.wait().await)
    }

    /// The work after a job runs once the job has succeeded. Its warnings
    /// follow the job's events, and the job succeeds with warnings. Its
    /// failure fails the job. It does not run after a job that failed
    #[tokio::test]
    async fn the_work_after_a_job_runs_once_the_job_has_succeeded() {
        let warned = |sink: &crate::local::Sink| {
            sink.warning("the job's own".to_owned());
            Ok(JobOutcome::SuccessWithWarnings)
        };
        let after = || Ok(vec!["after the job".to_owned()]);
        let (events, outcome) = ended(crate::local::spawn(warned).then(after)).await;
        let warnings: Vec<String> = (events.into_iter())
            .filter_map(|event| match event {
                JobEvent::Warning(warning) => Some(warning),
                _ => None,
            })
            .collect();
        assert_eq!(warnings, ["the job's own", "after the job"]);
        assert!(matches!(outcome, Ok(JobOutcome::SuccessWithWarnings)));

        let clean = |_: &crate::local::Sink| Ok(JobOutcome::Success);
        let (_, outcome) = ended(crate::local::spawn(clean).then(|| Ok(Vec::new()))).await;
        assert!(matches!(outcome, Ok(JobOutcome::Success)));
        let failing = || {
            Err(JobError::Encode {
                errors: vec!["the file".to_owned()],
            })
        };
        let (_, outcome) = ended(crate::local::spawn(clean).then(failing)).await;
        assert!(matches!(outcome, Err(JobError::Encode { .. })));

        let failed = |_: &crate::local::Sink| Err(JobError::Cancelled);
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_after = std::sync::Arc::clone(&ran);
        let after = move || {
            ran_after.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(Vec::new())
        };
        let (_, outcome) = ended(crate::local::spawn(failed).then(after)).await;
        assert!(matches!(outcome, Err(JobError::Cancelled)));
        assert!(!ran.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_exe_marked_deleted_reads_as_replaced() {
        let exe = Path::new("/opt/remuxkit/remuxkit");
        assert!(replaced(exe, Path::new("/opt/remuxkit/remuxkit (deleted)")));
        assert!(!replaced(exe, exe));
        assert!(!replaced(exe, Path::new("/tmp/remuxkit (deleted)")));
    }
}
