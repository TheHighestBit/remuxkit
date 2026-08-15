use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::AsyncBufReadExt as _;
use tokio::process::{Child, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::error::Error;
use crate::job::{Job, JobError, JobEvent, JobHandle, JobOutcome};

/// The external binaries remuxkit shells out to.
///
/// All subprocess invocations live in this module. Construct one at startup
/// and call [`Tools::verify`] before doing anything else.
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffprobe: PathBuf,
    pub mkvmerge: PathBuf,
    pub mediainfo: PathBuf,
}

impl Default for Tools {
    /// Resolve every tool from `PATH`
    fn default() -> Self {
        Tools {
            ffprobe: "ffprobe".into(),
            mkvmerge: "mkvmerge".into(),
            mediainfo: "mediainfo".into(),
        }
    }
}

impl Tools {
    /// Locate each tool with the standard policy: a `tools` directory next
    /// to the running executable (the shipped layout), then a `tools`
    /// directory under the current directory (the dev layout), then `PATH`.
    ///
    /// Explicit user-provided paths take precedence over all of thi
    pub fn discover() -> Tools {
        Tools {
            ffprobe: locate("ffprobe"),
            mkvmerge: locate("mkvmerge"),
            mediainfo: locate("mediainfo"),
        }
    }

    /// Check that every tool can actually be launched
    pub async fn verify(&self) -> Result<(), Error> {
        check(&self.ffprobe, "ffprobe", &["-version"]).await?;
        check(&self.mkvmerge, "mkvmerge", &["--version"]).await?;
        check(&self.mediainfo, "mediainfo", &["--Version"]).await?;
        Ok(())
    }

    /// Run ffprobe with `args` on `input`, returning its stdout. Non-zero
    /// exits become [`Error::ProbeExit`] via the `-show_error` section.
    pub(crate) async fn run_ffprobe(&self, args: &[&str], input: &Path) -> Result<Vec<u8>, Error> {
        let output = command(&self.ffprobe)
            .args(args)
            .arg(absolute_input(input))
            .output()
            .await
            .map_err(Error::ProbeSpawn)?;

        if !output.status.success() {
            let err = parse_error(&output.stdout);
            return Err(Error::ProbeExit {
                status: output.status,
                code: err.code,
                message: err
                    .string
                    .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).trim().to_owned()),
            });
        }

        Ok(output.stdout)
    }

    /// `mkvmerge -J` identification, best-effort per file: `None` when
    /// mkvmerge cannot read this particular input
    pub(crate) async fn mkvmerge_identify(&self, input: &Path) -> Option<Vec<u8>> {
        let output = command(&self.mkvmerge)
            .arg("-J")
            .arg(absolute_input(input))
            .output()
            .await
            .ok()?;

        // 0 = clean, 1 = identified with warnings
        matches!(output.status.code(), Some(0 | 1)).then_some(output.stdout)
    }

    /// `mediainfo --Output=JSON`, best-effort per file: `None` when
    /// MediaInfo cannot read this particular input
    pub(crate) async fn mediainfo_json(&self, input: &Path) -> Option<Vec<u8>> {
        let output = command(&self.mediainfo)
            .arg("--Output=JSON")
            .arg(absolute_input(input))
            .output()
            .await
            .ok()?;

        output.status.success().then_some(output.stdout)
    }

    /// Spawn mkvmerge with `args` as a streaming job.
    ///
    /// Must be called from within a tokio runtime.
    #[allow(dead_code)]
    pub(crate) fn spawn_mkvmerge_job(&self, args: &[std::ffi::OsString]) -> Result<Job, Error> {
        let mut cmd = command(&self.mkvmerge);
        cmd.arg("--gui-mode").args(args);
        spawn_job(
            cmd,
            "mkvmerge",
            crate::job::mkvmerge_event,
            crate::job::mkvmerge_outcome,
        )
    }
}

/// Spawn `cmd` as a job: a driver task pumps parsed stdout lines into the
/// event channel and reports the outcome through the handle. `parse` and
/// `outcome` define the tool's protocol: how its stdout lines map to
/// events, and what its exit codes mean
fn spawn_job(
    mut cmd: tokio::process::Command,
    tool: &'static str,
    parse: fn(&str) -> Option<JobEvent>,
    outcome: fn(Option<i32>, Vec<String>) -> Result<JobOutcome, JobError>,
) -> Result<Job, Error> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|source| Error::JobSpawn { tool, source })?;
    let stdout = child.stdout.take().expect("stdout was piped");

    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    tokio::spawn(drive_job(
        child,
        stdout,
        parse,
        outcome,
        events_tx,
        Arc::clone(&cancel),
        done_tx,
    ));

    Ok(Job {
        events,
        handle: JobHandle::new(cancel, done_rx),
    })
}

async fn drive_job(
    mut child: Child,
    stdout: ChildStdout,
    parse: fn(&str) -> Option<JobEvent>,
    outcome: fn(Option<i32>, Vec<String>) -> Result<JobOutcome, JobError>,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut errors: Vec<String> = Vec::new();

    let result = loop {
        tokio::select! {
            _ = cancel.notified() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                break Err(JobError::Cancelled);
            }
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    let Some(event) = parse(&line) else { continue };
                    if let JobEvent::Error(message) = &event {
                        errors.push(message.clone());
                    }

                    // Even if receiver is dropped, we still want to keep reading stdout
                    // to avoid blocking the child process
                    let _ = events.send(event).await;
                }
                Ok(None) => match child.wait().await {
                    Ok(status) => break outcome(status.code(), errors),
                    Err(e) => break Err(JobError::Io(e)),
                },
                Err(e) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    break Err(JobError::Io(e));
                }
            }
        }
    };

    let _ = done.send(result);
}

fn locate(name: &str) -> PathBuf {
    let dirs = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("tools")))
        .into_iter()
        .chain(std::iter::once(PathBuf::from("tools")));

    locate_in(dirs, name)
}

/// First `dirs` entry containing the tool wins; bare name (resolved via
/// `PATH` at spawn time) otherwise
fn locate_in(dirs: impl IntoIterator<Item = PathBuf>, name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);

    for dir in dirs {
        let path = dir.join(&file);
        if path.is_file() {
            return std::path::absolute(&path).unwrap_or(path);
        }
    }

    name.into()
}

/// A path like `-weird.mkv` must reach the tool as a path, not get parsed
/// as an option
fn absolute_input(input: &Path) -> PathBuf {
    std::path::absolute(input).unwrap_or_else(|_| input.to_owned())
}

fn command(program: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);

    // Keep a console window from flashing when spawned from a GUI process
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    cmd
}

async fn check(path: &Path, tool: &'static str, args: &[&str]) -> Result<(), Error> {
    let output = command(path)
        .args(args)
        .output()
        .await
        .map_err(|e| Error::ToolUnavailable {
            tool,
            path: path.to_owned(),
            source: Some(e),
        })?;

    if output.status.success() {
        Ok(())
    } else {
        Err(Error::ToolUnavailable {
            tool,
            path: path.to_owned(),
            source: None,
        })
    }
}

/// Error section of the ffprobe output document, populated by `-show_error`
/// on failure
#[derive(Debug, Default, serde::Deserialize)]
struct RawError {
    code: Option<i32>,
    string: Option<String>,
}

fn parse_error(json: &[u8]) -> RawError {
    #[derive(serde::Deserialize)]
    struct Doc {
        error: RawError,
    }

    serde_json::from_slice::<Doc>(json)
        .map(|d| d.error)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verify_fails_for_missing_tool() {
        let tools = Tools {
            ffprobe: "definitely-not-a-real-ffprobe".into(),
            ..Default::default()
        };

        match tools.verify().await {
            Err(Error::ToolUnavailable { tool, .. }) => assert_eq!(tool, "ffprobe"),
            other => panic!("expected ToolUnavailable, got: {other:?}"),
        }
    }

    #[test]
    fn locate_prefers_tools_dir() {
        let dir = std::env::temp_dir().join("remuxkit-locate-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!("fakeprobe{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.join(&file), b"").unwrap();

        let found = locate_in([dir.clone()], "fakeprobe");
        assert_eq!(found, dir.join(&file));
        assert!(found.is_absolute());

        assert_eq!(
            locate_in([dir], "missing-tool"),
            PathBuf::from("missing-tool"),
            "falls back to PATH resolution"
        );
    }

    /// A stand-in for a real tool: a shell one-liner whose stdout and exit
    /// code the test controls
    fn fake_tool(script: &str) -> tokio::process::Command {
        #[cfg(windows)]
        {
            let mut cmd = command(Path::new("cmd"));
            cmd.args(["/C", script]);
            cmd
        }
        #[cfg(not(windows))]
        {
            let mut cmd = command(Path::new("sh"));
            cmd.args(["-c", script]);
            cmd
        }
    }

    /// Run the fake under the mkvmerge protocol
    fn fake_job(script: &str) -> Job {
        spawn_job(
            fake_tool(script),
            "fake",
            crate::job::mkvmerge_event,
            crate::job::mkvmerge_outcome,
        )
        .unwrap()
    }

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

        let mut job = fake_job(script);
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

        let mut job = fake_job(ok_script);
        drain(&mut job).await;
        assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));

        #[cfg(windows)]
        let fail_script = "echo #GUI#error boom & exit 2";
        #[cfg(not(windows))]
        let fail_script = "echo '#GUI#error boom'; exit 2";

        let mut job = fake_job(fail_script);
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

        let mut job = fake_job(script);
        assert!(job.events.recv().await.is_some(), "the job is running");

        // cancel through the detached signal, as a GUI would
        job.handle.canceller().cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), job.handle.wait())
            .await
            .expect("cancellation must not hang");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn job_spawn_failure_is_reported() {
        let tools = Tools {
            mkvmerge: "definitely-not-a-real-mkvmerge".into(),
            ..Default::default()
        };

        match tools.spawn_mkvmerge_job(&[]) {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvmerge"),
            Ok(_) => panic!("expected JobSpawn error, got a running job"),
            Err(other) => panic!("expected JobSpawn, got: {other:?}"),
        }
    }

    #[test]
    fn parses_error_section() {
        let err = parse_error(br#"{"error": {"code": -2, "string": "No such file or directory"}}"#);
        assert_eq!(err.code, Some(-2));
        assert_eq!(err.string.as_deref(), Some("No such file or directory"));

        let empty = parse_error(b"not json at all");
        assert_eq!(empty.code, None);
        assert_eq!(empty.string, None);
    }
}
