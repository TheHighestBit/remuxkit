mod child;
mod events_handle;
#[cfg(test)]
mod measure_child_tests;
mod measure_job;
mod parent;
mod protocol;

use std::ffi::OsStr;
use std::io;

use child::{run_child_work, write_event};
pub(crate) use measure_job::run_measurement;
use protocol::{ChildEvent, ChildFailure, read_spec};

/// The first argument that makes a remuxkit binary a measuring child. The
/// spec, as JSON, is the second
pub const SELECTOR: &str = "--run-measure";

/// Runs the measuring child, then exits, when the first argument is its
/// selector. Without the selector the call returns.
///
/// Call it at the top of `main`, after
/// `remuxkit_ffmpeg::run_tool_if_selected`, before a runtime or a window
/// starts. The child reads the track on stdin and writes its events on
/// stdout. Anything else that writes to stdout goes to stderr
pub fn run_if_selected() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() != Some(OsStr::new(SELECTOR)) {
        return;
    }

    remuxkit_ffmpeg::prepare_process();
    let mut events = events_handle::take_stdout();
    let spec = arguments
        .next()
        .ok_or_else(|| "the measuring child got no spec".to_owned())
        .and_then(|spec| read_spec(&spec.to_string_lossy()));
    let code = match spec {
        Ok(spec) => run_child_work(&spec, io::stdin(), &mut events),
        Err(message) => {
            let refused = ChildEvent::Failed(ChildFailure::Refused(message));
            let _ = write_event(&mut events, &refused);
            1
        }
    };

    std::process::exit(code)
}
