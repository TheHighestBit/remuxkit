//! Quitting on macOS. Cmd+Q, `Quit` in the Dock and a logout do not close
//! the window. They ask NSApplication to end the process, and winit has it
//! do so at once. That cuts a running job off, and leaves its unfinished
//! output behind

use std::ffi::CStr;
use std::mem::transmute;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use iced::futures::channel::mpsc::UnboundedSender;
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel};

/// What `applicationShouldTerminate:` answers with
const TERMINATE_CANCEL: usize = 0;
const TERMINATE_NOW: usize = 1;

/// The types of `applicationShouldTerminate:`: an `NSUInteger` for an object
const TYPES: &CStr = c"Q@:@";

type ShouldTerminate = extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize;

/// Whether a job runs or waits
static BUSY: AtomicBool = AtomicBool::new(false);
static ASKED: OnceLock<UnboundedSender<()>> = OnceLock::new();

/// Says whether a job runs or waits, which the process may not end over
pub fn set_busy(busy: bool) {
    BUSY.store(busy, Ordering::Relaxed);
}

/// Has the process go on when it is to end while a job runs or waits, and
/// tells `asked` instead. Call it on the main thread, once the app runs
pub fn ask_first(asked: UnboundedSender<()>) {
    if ASKED.set(asked).is_err() {
        return;
    }

    // SAFETY: the main thread asks for the delegate, which winit set when it
    // made its event loop. The function has the arguments and the result
    // that `TYPES` tells. A class that answers already keeps its own answer
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let delegate: *mut AnyObject = msg_send![app, delegate];
        let Some(delegate) = delegate.as_ref() else {
            return;
        };
        class_addMethod(
            ptr::from_ref::<AnyClass>(delegate.class()).cast_mut(),
            sel!(applicationShouldTerminate:),
            transmute::<ShouldTerminate, Imp>(should_terminate),
            TYPES.as_ptr(),
        );
    }
}

extern "C-unwind" fn should_terminate(_: &AnyObject, _: Sel, _: *mut AnyObject) -> usize {
    answer(BUSY.load(Ordering::Relaxed), ASKED.get())
}

/// Has the process go on only where `asked` hears of it. It could not be
/// quit otherwise
fn answer(busy: bool, asked: Option<&UnboundedSender<()>>) -> usize {
    match busy && asked.is_some_and(|asked| asked.unbounded_send(()).is_ok()) {
        true => TERMINATE_CANCEL,
        false => TERMINATE_NOW,
    }
}

#[cfg(test)]
mod tests {
    use iced::futures::channel::mpsc::unbounded;

    use super::*;

    #[test]
    fn the_process_ends_at_once_unless_a_job_is_busy_and_the_app_can_ask() {
        let (asked, mut received) = unbounded();
        assert_eq!(answer(false, Some(&asked)), TERMINATE_NOW);
        assert!(received.try_recv().is_err(), "nothing to ask about");
        assert_eq!(answer(true, Some(&asked)), TERMINATE_CANCEL);
        assert!(received.try_recv().is_ok());

        assert_eq!(answer(true, None), TERMINATE_NOW);
        drop(received);
        assert_eq!(answer(true, Some(&asked)), TERMINATE_NOW);
    }
}
