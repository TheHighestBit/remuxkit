use std::ffi::OsString;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::AsyncBufReadExt as _;
use tokio::process::{Child, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};

/// An MKVToolNix tool running in `--gui-mode`: the live event stream plus
/// the control handle
pub(crate) struct Job {
    pub(crate) events: mpsc::Receiver<JobEvent>,
    pub(crate) handle: JobHandle,
}

/// Control side of a running job
pub(crate) struct JobHandle {
    cancel: Arc<Notify>,
    outcome: oneshot::Receiver<Result<JobOutcome, JobError>>,
}

impl JobHandle {
    /// Ask the job to stop; the child process is killed. Idempotent
    pub(crate) fn cancel(&self) {
        self.cancel.notify_one();
    }

    /// Wait for the job to finish
    pub(crate) async fn wait(self) -> Result<JobOutcome, JobError> {
        self.outcome.await.unwrap_or_else(|_| {
            Err(JobError::Io(std::io::Error::other(
                "the job driver vanished",
            )))
        })
    }
}

/// Spawn `cmd` as a job speaking the `--gui-mode` protocol. The arguments
/// go through a JSON options file, whose tokens the tool takes literally;
/// a raw argv token starting with `@` would instead be pre-expanded as an
/// options file, so user-controlled values like titles must not reach the
/// raw command line.
///
/// Must be called from within a tokio runtime
pub(crate) fn spawn(
    mut cmd: tokio::process::Command,
    tool: &'static str,
    args: &[OsString],
) -> Result<Job, Error> {
    cmd.arg("--gui-mode");
    let scratch = args_via_options_file(&mut cmd, args, tool)?;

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
        // the options file lives until the job ends
        let _scratch = scratch;
        drive(child, stdout, events_tx, driver_cancel, done_tx).await;
    });

    Ok(Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    })
}

/// A shell one-liner playing a tool
#[cfg(test)]
pub(crate) fn spawn_script(script: &str) -> Result<Job, Error> {
    use std::path::Path;

    #[cfg(windows)]
    let (shell, flag) = ("cmd", "/C");
    #[cfg(not(windows))]
    let (shell, flag) = ("sh", "-c");

    let mut cmd = super::command(Path::new(shell));
    cmd.args([flag, script]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|source| Error::JobSpawn {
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

/// Pass `args` through a JSON options file. Only non-UTF-8 arguments fall
/// back to the raw command line, since JSON cannot carry them
fn args_via_options_file(
    cmd: &mut tokio::process::Command,
    args: &[OsString],
    tool: &'static str,
) -> Result<Option<tempfile::TempPath>, Error> {
    match options_json(args) {
        Some(json) => {
            let file =
                write_options_file(&json).map_err(|source| Error::JobSpawn { tool, source })?;

            let mut at = OsString::from("@");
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
fn options_json(args: &[OsString]) -> Option<String> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str()).collect::<Option<_>>()?;
    serde_json::to_string(&args).ok()
}

fn write_options_file(json: &str) -> std::io::Result<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("remuxkit-mkvmerge-")
        .suffix(".json")
        .tempfile()?;
    std::io::Write::write_all(&mut file, json.as_bytes())?;

    // close the handle but keep the path (deleted on drop), so the tool
    // can open the file without sharing restrictions
    Ok(file.into_temp_path())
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
                    let Some(event) = event(&line) else { continue };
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

/// Map one stdout line of the `--gui-mode` protocol to an event:
/// `#GUI#progress 42%`, `#GUI#warning …`, `#GUI#error …`
pub(crate) fn event(line: &str) -> Option<JobEvent> {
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
            let got = match event(line) {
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
            event("#GUI#warning the FLAC header extraction failed"),
            Some(JobEvent::Warning(
                "the FLAC header extraction failed".to_owned()
            )),
        );
        assert_eq!(
            event("#GUI#error quitting: file not found"),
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
            assert_eq!(event(line), None, "line: {line:?}");
        }
    }

    fn fake_job(script: &str) -> Job {
        spawn_script(script).unwrap()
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
        let mut cmd = super::super::command(std::path::Path::new("mkvmerge"));
        let args: Vec<std::ffi::OsString> = vec!["--title".into(), "@literal".into()];
        let safe = args_via_options_file(&mut cmd, &args, "mkvmerge");
        assert!(matches!(safe, Ok(Some(_))), "expected an options file");

        // a non-UTF-8 path alone still runs, on the raw command line
        let mut cmd = super::super::command(std::path::Path::new("mkvmerge"));
        let plain = args_via_options_file(&mut cmd, &[non_utf8_arg()], "mkvmerge");
        assert!(matches!(plain, Ok(None)), "the plain fallback must work");

        // ...but not alongside a value the tool would expand
        let mut cmd = super::super::command(std::path::Path::new("mkvmerge"));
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
}
