use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::AsyncBufReadExt as _;
use tokio::process::{Child, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::error::{Error, ExtractError, ProbeError};
use crate::job::{Job, JobError, JobEvent, JobHandle, JobOutcome, mkvmerge_event};

/// Timeout for tools that would wedge the GUI if they never return
pub const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// `cmd.output()` within `limit`
async fn run_with_timeout(
    limit: std::time::Duration,
    cmd: &mut tokio::process::Command,
) -> Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed> {
    tokio::time::timeout(limit, cmd.output()).await
}

/// The external binaries remuxkit shells out to.
///
/// All subprocess invocations live in this module. Construct one at startup
/// and call [`Tools::verify`] before doing anything else.
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffprobe: PathBuf,
    pub mkvmerge: PathBuf,
    pub mkvpropedit: PathBuf,
    pub mkvextract: PathBuf,
    pub mediainfo: PathBuf,
}

impl Default for Tools {
    /// Resolve every tool from `PATH`
    fn default() -> Self {
        Tools {
            ffprobe: "ffprobe".into(),
            mkvmerge: "mkvmerge".into(),
            mkvpropedit: "mkvpropedit".into(),
            mkvextract: "mkvextract".into(),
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
            mkvpropedit: locate("mkvpropedit"),
            mkvextract: locate("mkvextract"),
            mediainfo: locate("mediainfo"),
        }
    }

    /// Check that every tool can actually be launched
    pub async fn verify(&self) -> Result<(), Error> {
        check(&self.ffprobe, "ffprobe", &["-version"]).await?;
        check(&self.mkvmerge, "mkvmerge", &["--version"]).await?;
        check(&self.mkvpropedit, "mkvpropedit", &["--version"]).await?;
        check(&self.mkvextract, "mkvextract", &["--version"]).await?;
        check(&self.mediainfo, "mediainfo", &["--Version"]).await?;
        Ok(())
    }

    /// Run ffprobe with `args` on `input`, returning its stdout. Non-zero
    /// exits become [`ProbeError::Exit`] via the `-show_error` section.
    pub(crate) async fn run_ffprobe(
        &self,
        args: &[&str],
        input: &Path,
    ) -> Result<Vec<u8>, ProbeError> {
        let mut cmd = command(&self.ffprobe);
        cmd.args(args).arg(absolute_input(input));
        let output = run_with_timeout(TOOL_TIMEOUT, &mut cmd)
            .await
            .map_err(|_| ProbeError::Timeout {
                tool: "ffprobe",
                secs: TOOL_TIMEOUT.as_secs(),
            })?
            .map_err(ProbeError::Spawn)?;

        if !output.status.success() {
            let err = parse_error(&output.stdout);
            return Err(ProbeError::Exit {
                status: output.status,
                code: err.code.map(crate::error::AvError::from),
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
        let mut cmd = command(&self.mkvmerge);
        cmd.arg("-J").arg(absolute_input(input));
        let output = run_with_timeout(TOOL_TIMEOUT, &mut cmd).await.ok()?.ok()?;

        // 0 = clean, 1 = identified with warnings
        matches!(output.status.code(), Some(0 | 1)).then_some(output.stdout)
    }

    /// `mediainfo --Output=JSON`, best-effort per file: `None` when
    /// MediaInfo cannot read this particular input
    pub(crate) async fn mediainfo_json(&self, input: &Path) -> Option<Vec<u8>> {
        let mut cmd = command(&self.mediainfo);
        cmd.arg("--Output=JSON").arg(absolute_input(input));
        let output = run_with_timeout(TOOL_TIMEOUT, &mut cmd).await.ok()?.ok()?;

        output.status.success().then_some(output.stdout)
    }

    /// Write the attachment `id` of `input` to `dest`
    pub async fn extract_attachment(
        &self,
        input: &Path,
        id: u64,
        dest: &Path,
    ) -> Result<(), Error> {
        let fail = |source| Error::Extract {
            path: input.to_owned(),
            id,
            source,
        };

        let mut target = std::ffi::OsString::from(format!("{id}:"));
        target.push(absolute_input(dest));
        let mut cmd = command(&self.mkvextract);
        cmd.arg("--gui-mode")
            .arg(absolute_input(input))
            .arg("attachments")
            .arg(target);
        let output = run_with_timeout(TOOL_TIMEOUT, &mut cmd)
            .await
            .map_err(|_| {
                fail(ExtractError::Timeout {
                    secs: TOOL_TIMEOUT.as_secs(),
                })
            })?
            .map_err(|e| fail(ExtractError::Spawn(e)))?;

        // 0 = written, 1 = written with warnings
        if matches!(output.status.code(), Some(0 | 1)) {
            return Ok(());
        }

        let errors: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| match mkvmerge_event(line) {
                Some(JobEvent::Error(message)) => Some(message),
                _ => None,
            })
            .collect();

        Err(fail(ExtractError::Exit {
            status: output.status,
            message: errors.join("; "),
        }))
    }

    /// Spawn mkvmerge with `args` as a streaming job.
    ///
    /// The arguments are passed through a JSON options file;
    /// mkvmerge pre-expands any raw argv token starting with `@`
    /// as an options file, so user-controlled values like
    /// titles must not reach the raw command line.
    ///
    /// Must be called from within a tokio runtime.
    pub(crate) fn spawn_mkvmerge_job(&self, args: &[std::ffi::OsString]) -> Result<Job, Error> {
        let mut cmd = command(&self.mkvmerge);
        cmd.arg("--gui-mode");

        let scratch = args_via_options_file(&mut cmd, args, "mkvmerge")?;
        spawn_job(
            cmd,
            "mkvmerge",
            crate::job::mkvmerge_event,
            crate::job::mkvmerge_outcome,
            scratch,
        )
    }

    /// Spawn mkvpropedit with `args` as a streaming job.
    ///
    /// Must be called from within a tokio runtime.
    pub(crate) fn spawn_mkvpropedit_job(&self, args: &[std::ffi::OsString]) -> Result<Job, Error> {
        let mut cmd = command(&self.mkvpropedit);

        // leave the process orphaned on drop, otherwise the source
        // might get corrupted.
        cmd.kill_on_drop(false);
        cmd.arg("--gui-mode");

        let scratch = args_via_options_file(&mut cmd, args, "mkvpropedit")?;
        spawn_job(
            cmd,
            "mkvpropedit",
            crate::job::mkvmerge_event,
            crate::job::mkvmerge_outcome,
            scratch,
        )
    }

    /// Spawn mkvextract with `args` as a streaming job; it speaks mkvmerge's
    /// `--gui-mode` protocol.
    ///
    /// Must be called from within a tokio runtime.
    pub(crate) fn spawn_mkvextract_job(&self, args: &[std::ffi::OsString]) -> Result<Job, Error> {
        let mut cmd = command(&self.mkvextract);
        cmd.arg("--gui-mode");

        let scratch = args_via_options_file(&mut cmd, args, "mkvextract")?;
        spawn_job(
            cmd,
            "mkvextract",
            crate::job::mkvmerge_event,
            crate::job::mkvmerge_outcome,
            scratch,
        )
    }
}

/// Pass `args` through a JSON options file, whose tokens MKVToolNix takes
/// literally; a raw argv token starting with `@` would instead be
/// pre-expanded as an options file. Only non-UTF-8 arguments fall back to
/// the raw command line, since JSON cannot carry them.
fn args_via_options_file(
    cmd: &mut tokio::process::Command,
    args: &[std::ffi::OsString],
    tool: &'static str,
) -> Result<Option<tempfile::TempPath>, Error> {
    match options_json(args) {
        Some(json) => {
            let file =
                write_options_file(&json).map_err(|source| Error::JobSpawn { tool, source })?;

            let mut at = std::ffi::OsString::from("@");
            at.push(&*file);
            cmd.arg(at);
            Ok(Some(file))
        }
        None => {
            if let Some(bad) = args.iter().find(|a| a.to_string_lossy().starts_with('@')) {
                return Err(Error::JobSpawn {
                    tool,
                    source: std::io::Error::other(format!(
                        "refusing to pass {bad:?} on the raw command line: \
                         a leading `@` would be expanded as an options file"
                    )),
                });
            }

            cmd.args(args);
            Ok(None)
        }
    }
}

/// The arguments as a JSON options-file document; `None` if any argument
/// is not valid UTF-8
fn options_json(args: &[std::ffi::OsString]) -> Option<String> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str()).collect::<Option<_>>()?;
    serde_json::to_string(&args).ok()
}

fn write_options_file(json: &str) -> std::io::Result<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("remuxkit-mkvmerge-")
        .suffix(".json")
        .tempfile()?;
    std::io::Write::write_all(&mut file, json.as_bytes())?;

    // close the handle but keep the path (deleted on drop), so mkvmerge
    // can open the file without sharing restrictions
    Ok(file.into_temp_path())
}

/// Spawn `cmd` as a job: a driver task pumps parsed stdout lines into the
/// event channel and reports the outcome through the handle. `parse` and
/// `outcome` define the tool's protocol: how its stdout lines map to
/// events, and what its exit codes mean. `scratch` is any temp file the
/// command references (e.g. an options file); it lives until the job ends
pub(crate) fn spawn_job(
    mut cmd: tokio::process::Command,
    tool: &'static str,
    parse: fn(&str) -> Option<JobEvent>,
    outcome: fn(Option<i32>, Vec<String>) -> Result<JobOutcome, JobError>,
    scratch: Option<tempfile::TempPath>,
) -> Result<Job, Error> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|source| Error::JobSpawn { tool, source })?;
    let stdout = child.stdout.take().expect("stdout was piped");

    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(async move {
        let _scratch = scratch;
        drive_job(
            child,
            stdout,
            parse,
            outcome,
            events_tx,
            driver_cancel,
            done_tx,
        )
        .await;
    });

    Ok(Job {
        events,
        handle: JobHandle::new(cancel, done_rx),
    })
}

/// Spawn a shell one-liner as a job
#[cfg(test)]
pub(crate) fn spawn_script_job(script: &str) -> Result<Job, Error> {
    #[cfg(windows)]
    let mut cmd = command(Path::new("cmd"));
    #[cfg(windows)]
    cmd.args(["/C", script]);

    #[cfg(not(windows))]
    let mut cmd = command(Path::new("sh"));
    #[cfg(not(windows))]
    cmd.args(["-c", script]);

    spawn_job(
        cmd,
        "script",
        crate::job::mkvmerge_event,
        crate::job::mkvmerge_outcome,
        None,
    )
}

async fn drive_job(
    mut child: Child,
    stdout: ChildStdout,
    parse: fn(&str) -> Option<JobEvent>,
    outcome: fn(Option<i32>, Vec<String>) -> Result<JobOutcome, JobError>,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut errors: Vec<String> = Vec::new();

    let result = loop {
        tokio::select! {
            _ = cancel.notified() => {
                kill(&mut child).await;
                break Err(JobError::Cancelled);
            }
            _ = done.closed() => {
                kill(&mut child).await;
                return;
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
                            kill(&mut child).await;
                            break Err(JobError::Cancelled);
                        }
                        _ = done.closed() => {
                            kill(&mut child).await;
                            return;
                        }
                    }
                }
                Ok(None) => match child.wait().await {
                    Ok(status) => break outcome(status.code(), errors),
                    Err(e) => break Err(JobError::Io(e)),
                },
                Err(e) => {
                    kill(&mut child).await;
                    break Err(JobError::Io(e));
                }
            }
        }
    };

    let _ = done.send(result);
}

async fn kill(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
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
    let unavailable = |source| Error::ToolUnavailable {
        tool,
        path: path.to_owned(),
        source,
    };

    let mut cmd = command(path);
    cmd.args(args);
    let output = run_with_timeout(TOOL_TIMEOUT, &mut cmd)
        .await
        .map_err(|_| unavailable(Some(std::io::ErrorKind::TimedOut.into())))?
        .map_err(|e| unavailable(Some(e)))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(unavailable(None))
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

    #[tokio::test]
    async fn extract_reports_a_missing_tool() {
        let tools = Tools {
            mkvextract: "definitely-not-a-real-mkvextract".into(),
            ..Default::default()
        };
        let dest = std::env::temp_dir().join("remuxkit-extract-test.bin");

        match tools.extract_attachment(Path::new("x.mkv"), 1, &dest).await {
            Err(Error::Extract {
                path,
                id: 1,
                source: ExtractError::Spawn(_),
            }) => assert_eq!(path, Path::new("x.mkv")),
            other => panic!("expected Extract, got: {other:?}"),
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

    fn fake_job(script: &str) -> Job {
        spawn_script_job(script).unwrap()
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
    async fn cancel_works_while_event_channel_is_full() {
        // far more events than the channel's capacity, then a long sleep
        #[cfg(windows)]
        let script =
            "(for /L %i in (1,1,400) do @echo #GUI#progress 50%) & ping -n 60 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script =
            "i=0; while [ $i -lt 400 ]; do echo '#GUI#progress 50%'; i=$((i+1)); done; sleep 60";

        let mut job = fake_job(script);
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

        let mut job = fake_job(script);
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
        let out = run_with_timeout(std::time::Duration::from_millis(200), &mut cmd).await;
        assert!(out.is_err(), "a stalled child must not be awaited forever");
    }

    #[test]
    fn options_json_encodes_args() {
        let args: Vec<std::ffi::OsString> = vec!["--title".into(), "@we\"ird\\".into()];
        assert_eq!(options_json(&args).unwrap(), r#"["--title","@we\"ird\\"]"#);
    }

    /// An OsString no options file can carry, forcing the argv fallback
    fn non_utf8_arg() -> std::ffi::OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            std::ffi::OsString::from_vec(vec![b'/', b'x', 0xff])
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            std::ffi::OsString::from_wide(&[0xD800])
        }
    }

    #[test]
    fn argv_fallback_refuses_expandable_values() {
        // UTF-8 arguments take the options file, where `@` is literal
        let mut cmd = command(Path::new("mkvmerge"));
        let args: Vec<std::ffi::OsString> = vec!["--title".into(), "@literal".into()];
        let safe = args_via_options_file(&mut cmd, &args, "mkvmerge");
        assert!(matches!(safe, Ok(Some(_))), "expected an options file");

        // a non-UTF-8 path alone still runs, on the raw command line
        let mut cmd = command(Path::new("mkvmerge"));
        let plain = args_via_options_file(&mut cmd, &[non_utf8_arg()], "mkvmerge");
        assert!(matches!(plain, Ok(None)), "the plain fallback must work");

        // ...but not alongside a value the tool would expand
        let mut cmd = command(Path::new("mkvmerge"));
        let args: Vec<std::ffi::OsString> = vec!["--title".into(), "@evil".into(), non_utf8_arg()];
        match args_via_options_file(&mut cmd, &args, "mkvmerge") {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvmerge"),
            other => panic!("expected JobSpawn, got: {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn options_json_rejects_non_utf8() {
        use std::os::windows::ffi::OsStringExt as _;

        // an unpaired surrogate cannot be encoded as UTF-8
        let bad = std::ffi::OsString::from_wide(&[0xD800]);
        assert!(options_json(&[bad]).is_none());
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
