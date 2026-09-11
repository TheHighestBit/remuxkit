use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use portable_pty::{ChildKiller, CommandBuilder, ExitStatus, PtyPair, PtySize, native_pty_system};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::backends::{Job, JobHandle};
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};

/// One chunk of the stream, a line or a redraw of a progress bar, as an
/// event
pub(crate) type Parser = fn(&str) -> Option<JobEvent>;

/// Wide enough that a progress bar never wraps
const SIZE: PtySize = PtySize {
    rows: 24,
    cols: 200,
    pixel_width: 0,
    pixel_height: 0,
};

/// ConPTY asks the terminal where its cursor is before it lets the child
/// start, and blocks the child until the terminal answers
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
const CURSOR_AT_HOME: &[u8] = b"\x1b[1;1R";

/// How long the stream may still deliver once the child is gone
const GRACE: Duration = Duration::from_secs(2);

/// Spawn `program` on a pseudo-terminal, for a tool that draws its
/// progress only on one. The stream carries stdout and stderr together;
/// `parse` sees it a chunk at a time. Must be called from within a tokio
/// runtime
// TODO: `dovi_tool::spawn`, with the chain
#[allow(dead_code)]
pub(crate) fn spawn(
    program: &Path,
    tool: &'static str,
    args: &[OsString],
    parse: Parser,
) -> Result<Job, Error> {
    let failed = |source| Error::JobSpawn {
        tool,
        source: std::io::Error::other(source),
    };

    // the child's console is the pseudo-terminal itself, headless, so a
    // GUI parent opens no window for it
    let PtyPair { master, slave } = native_pty_system().openpty(SIZE).map_err(failed)?;
    let mut cmd = CommandBuilder::new(program);
    cmd.args(args);
    let mut child = slave.spawn_command(cmd).map_err(failed)?;
    drop(slave);
    let killer = child.clone_killer();
    let reader = master.try_clone_reader().map_err(failed)?;
    let writer = master.take_writer().map_err(failed)?;

    let (events_tx, events) = mpsc::channel(256);
    let pumped = tokio::task::spawn_blocking(move || pump(reader, writer, parse, &events_tx));
    let waited = tokio::task::spawn_blocking(move || {
        let status = child.wait();
        // the reader sees the end of the stream only once the terminal
        // closes, which is when its last handle goes; ConPTY flushes what
        // the child wrote last
        drop(master);
        status
    });

    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    tokio::spawn(drive(waited, pumped, killer, Arc::clone(&cancel), done_tx));

    Ok(Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    })
}

/// Feeds the stream through `parse` to `events` until its end or until
/// nobody listens, and returns the `Error:` lines seen. A chunk ends at a
/// carriage return, a newline, or the end of a read.
fn pump(
    mut reader: Box<dyn Read + Send>,
    mut writer: Box<dyn Write + Send>,
    parse: Parser,
    events: &mpsc::Sender<JobEvent>,
) -> Vec<String> {
    let mut buf = [0u8; 4096];
    let mut errors = Vec::new();

    loop {
        let mut bytes = match reader.read(&mut buf) {
            Ok(0) | Err(_) => return errors,
            Ok(n) => buf[..n].to_vec(),
        };

        while let Some(at) = bytes
            .windows(CURSOR_QUERY.len())
            .position(|w| w == CURSOR_QUERY)
        {
            bytes.drain(at..at + CURSOR_QUERY.len());
            let _ = writer.write_all(CURSOR_AT_HOME);
        }

        for piece in bytes.split(|&b| b == b'\r' || b == b'\n') {
            let Some(event) = parse(&String::from_utf8_lossy(piece)) else {
                continue;
            };
            if let JobEvent::Error(message) = &event {
                errors.push(message.clone());
            }
            if events.blocking_send(event).is_err() {
                return errors;
            }
        }
    }
}

/// Reports the outcome through the handle once the child is gone, and
/// kills it when the job is cancelled or abandoned
async fn drive(
    mut waited: JoinHandle<std::io::Result<ExitStatus>>,
    pumped: JoinHandle<Vec<String>>,
    mut killer: Box<dyn ChildKiller + Send + Sync>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let exited = tokio::select! {
        status = &mut waited => Some(status),
        _ = cancel.notified() => None,
        _ = done.closed() => None,
    };

    let result = match exited {
        Some(Ok(status)) => {
            let errors = tokio::time::timeout(GRACE, pumped).await;
            outcome(status, errors.ok().and_then(Result::ok).unwrap_or_default())
        }
        Some(Err(join)) => Err(JobError::Io(std::io::Error::other(join))),
        None => {
            let _ = killer.kill();
            let _ = waited.await;
            Err(JobError::Cancelled)
        }
    };

    let _ = done.send(result);
}

/// Exit semantics: 0 clean, everything else failure with the `Error:`
/// lines seen
fn outcome(
    status: std::io::Result<ExitStatus>,
    errors: Vec<String>,
) -> Result<JobOutcome, JobError> {
    let status = status.map_err(JobError::Io)?;
    if status.success() {
        return Ok(JobOutcome::Success);
    }

    let code = match status.signal() {
        Some(_) => None,
        None => i32::try_from(status.exit_code()).ok(),
    };
    Err(JobError::Failed { code, errors })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::dovi_tool;

    /// A shell one-liner playing a pty-driven tool
    fn script(script: &str) -> Result<Job, Error> {
        #[cfg(windows)]
        let (shell, flag) = ("cmd", "/C");
        #[cfg(not(windows))]
        let (shell, flag) = ("sh", "-c");

        let args = [flag.into(), script.into()];
        spawn(Path::new(shell), "script", &args, dovi_tool::event)
    }

    async fn drain(events: &mut mpsc::Receiver<JobEvent>) -> Vec<JobEvent> {
        let mut seen = Vec::new();
        while let Some(e) = events.recv().await {
            seen.push(e);
        }

        seen
    }

    /// A script that reports once, then runs on
    fn hanging() -> Job {
        #[cfg(windows)]
        let script = "echo 10% & ping -n 60 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo '10%'; sleep 60";

        self::script(script).unwrap()
    }

    #[tokio::test]
    async fn a_script_under_the_pty_forwards_its_chunks_and_its_exit_code() {
        #[cfg(windows)]
        let failing = "echo 50% & echo Error: boom & exit 3";
        #[cfg(not(windows))]
        let failing = "echo '50%'; echo 'Error: boom'; exit 3";

        let mut job = script(failing).unwrap();
        assert_eq!(
            drain(&mut job.events).await,
            vec![JobEvent::Progress(0.5), JobEvent::Error("boom".to_owned())]
        );
        match job.handle.wait().await {
            Err(JobError::Failed {
                code: Some(3),
                errors,
            }) => assert_eq!(errors, ["boom"]),
            other => panic!("expected Failed with code 3, got: {other:?}"),
        }

        let mut job = script("exit 0").unwrap();
        assert_eq!(drain(&mut job.events).await, vec![]);
        assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));
    }

    #[tokio::test]
    async fn a_spawn_failure_is_reported() {
        let program = Path::new("definitely-not-a-real-tool");
        match spawn(program, "tool", &[], dovi_tool::event) {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "tool"),
            Ok(_) => panic!("expected JobSpawn, got a running job"),
            Err(other) => panic!("expected JobSpawn, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancel_kills_a_hanging_script() {
        let Job { mut events, handle } = hanging();
        assert_eq!(events.recv().await, Some(JobEvent::Progress(0.1)));

        handle.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.wait())
            .await
            .expect("cancellation must not hang");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );

        // the child is gone, and the terminal with it
        let ended = tokio::time::timeout(Duration::from_secs(10), drain(&mut events)).await;
        assert!(
            ended.is_ok(),
            "the stream must end once the child is killed"
        );
    }

    #[tokio::test]
    async fn dropping_the_job_kills_the_child() {
        let Job { mut events, handle } = hanging();
        assert_eq!(events.recv().await, Some(JobEvent::Progress(0.1)));

        // e.g. a GUI task aborted without waiting for the outcome
        drop(handle);

        let ended = tokio::time::timeout(Duration::from_secs(10), drain(&mut events)).await;
        assert!(
            ended.is_ok(),
            "the stream must end once the handle is dropped"
        );
    }

    #[tokio::test]
    async fn cancel_works_while_the_event_channel_is_full() {
        // far more events than the channel's capacity, then a long run
        #[cfg(windows)]
        let script = "(for /L %i in (1,1,400) do @echo 50%) & ping -n 60 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "i=0; while [ $i -lt 400 ]; do echo '50%'; i=$((i+1)); done; sleep 60";

        let Job { mut events, handle } = self::script(script).unwrap();
        assert!(events.recv().await.is_some(), "the job is running");

        // stop draining and let the reader fill the channel to the brim
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.cancel();

        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.wait())
            .await
            .expect("cancel must not wait for a reader blocked on a full channel");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );
    }
}
