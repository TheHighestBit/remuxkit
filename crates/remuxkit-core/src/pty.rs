use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use portable_pty::{CommandBuilder, ExitStatus, PtyPair, PtySize, native_pty_system};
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
    let reader = master.try_clone_reader().map_err(failed)?;
    let writer = master.take_writer().map_err(failed)?;

    let (chunks_tx, chunks) = mpsc::channel(256);
    tokio::task::spawn_blocking(move || read_chunks(reader, writer, &chunks_tx));
    let waited = tokio::task::spawn_blocking(move || {
        let status = child.wait();
        // the reader sees the end of the stream only once the terminal
        // closes, which is when its last handle goes; ConPTY flushes what
        // the child wrote last
        drop(master);
        status
    });

    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    // TODO: cancel and abandon kill the child
    tokio::spawn(drive(chunks, waited, parse, events_tx, done_tx));

    Ok(Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    })
}

/// Feeds the stream to `chunks` until its end or until nobody listens.
/// A chunk ends at a carriage return, a newline, or the end of a read.
fn read_chunks(
    mut reader: Box<dyn Read + Send>,
    mut writer: Box<dyn Write + Send>,
    chunks: &mpsc::Sender<String>,
) {
    let mut buf = [0u8; 4096];

    loop {
        let mut bytes = match reader.read(&mut buf) {
            Ok(0) | Err(_) => return,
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
            if !piece.is_empty()
                && chunks
                    .blocking_send(String::from_utf8_lossy(piece).into_owned())
                    .is_err()
            {
                return;
            }
        }
    }
}

/// Pumps parsed chunks into the event channel and reports the outcome
/// through the handle
async fn drive(
    mut chunks: mpsc::Receiver<String>,
    waited: JoinHandle<std::io::Result<ExitStatus>>,
    parse: Parser,
    events: mpsc::Sender<JobEvent>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let mut errors: Vec<String> = Vec::new();

    let result = loop {
        tokio::select! {
            _ = done.closed() => return,
            chunk = chunks.recv() => match chunk {
                Some(chunk) => {
                    let Some(event) = parse(&chunk) else { continue };
                    if let JobEvent::Error(message) = &event {
                        errors.push(message.clone());
                    }

                    tokio::select! {
                        _ = events.send(event) => {}
                        _ = done.closed() => return,
                    }
                }
                None => break match waited.await {
                    Ok(status) => outcome(status, errors),
                    Err(join) => Err(JobError::Io(std::io::Error::other(join))),
                },
            }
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

    async fn drain(job: &mut Job) -> Vec<JobEvent> {
        let mut events = Vec::new();
        while let Some(e) = job.events.recv().await {
            events.push(e);
        }
        events
    }

    #[tokio::test]
    async fn a_script_under_the_pty_forwards_its_chunks_and_its_exit_code() {
        #[cfg(windows)]
        let failing = "echo 50% & echo Error: boom & exit 3";
        #[cfg(not(windows))]
        let failing = "echo '50%'; echo 'Error: boom'; exit 3";

        let mut job = script(failing).unwrap();
        assert_eq!(
            drain(&mut job).await,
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
        assert_eq!(drain(&mut job).await, vec![]);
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
}
