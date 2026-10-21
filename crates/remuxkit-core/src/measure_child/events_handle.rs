use std::fs::File;

/// The child's stdout, for its events alone. stdout is pointed at stderr
/// from now on, so a driver or a library that prints cannot break a line of
/// the events
pub(super) fn take_stdout() -> File {
    #[cfg(windows)]
    let events = {
        use std::os::windows::io::AsHandle as _;

        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };

        let events = std::io::stdout().as_handle().try_clone_to_owned();
        // SAFETY: the swap happens before any other thread of the child
        // starts. A failure leaves stdout as it was
        unsafe { SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE)) };
        events
    };
    #[cfg(unix)]
    let events = {
        use std::os::fd::AsFd as _;

        std::io::stdout().as_fd().try_clone_to_owned()
    };

    let events = events.expect("stdout duplicates");
    // C's descriptor 1, which ffmpeg and drivers write through
    // SAFETY: descriptors 1 and 2 are open, and the swap happens before any
    // other thread of the child starts
    unsafe { libc::dup2(2, 1) };

    File::from(events)
}
