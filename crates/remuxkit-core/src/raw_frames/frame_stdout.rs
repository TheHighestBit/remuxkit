use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, Command};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread;

use super::{CHUNK, ReceiveFrame, kill_running};
use crate::dovi::Failure;

/// The most frames that are read and not yet handed back
const FRAMES_IN_FLIGHT: usize = 3;

/// The most bytes a YUV4MPEG2 header line may take, the stream's or a
/// frame's
const LONGEST_HEADER_LINE: u64 = 1024;

/// How ffmpeg writes its frames on stdout
#[derive(Debug, Clone, Copy)]
pub(crate) enum FrameFormat {
    /// YUV4MPEG2 of yuv420p10le. Its header gives the frames' size
    Y4m,
    /// Raw P010 frames of this width and height. Both are even
    P010 { width: usize, height: usize },
}

/// Why the frames stopped short
pub(crate) enum FramesFailure {
    /// ffmpeg's output broke off or broke the format, or `cancel` was set
    Stream(Failure),
    /// The receiver of the frames failed
    Receiver(Failure),
}

impl From<FramesFailure> for Failure {
    fn from(failure: FramesFailure) -> Failure {
        match failure {
            FramesFailure::Stream(failure) | FramesFailure::Receiver(failure) => failure,
        }
    }
}

/// One frame read off ffmpeg's stdout
struct RawFrame {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

/// Sets the stdout of `command`, where ffmpeg writes its frames. On
/// Windows it is a named pipe of 1 MB, and its read end is returned. std's
/// pipe holds 4 KB there, and that slows a 4K decode to 76 frames a
/// second. Elsewhere it is std's pipe, and `None` is returned.
///
/// On Windows `command` holds the pipe's write end. Drop it once ffmpeg is
/// spawned, or the frames do not end when ffmpeg exits
#[cfg(windows)]
pub(crate) fn set_frame_stdout(command: &mut Command) -> io::Result<Option<File>> {
    let (read_end, write_end) = named_pipe::create()?;
    command.stdout(write_end);

    Ok(Some(read_end))
}

#[cfg(not(windows))]
pub(crate) fn set_frame_stdout(command: &mut Command) -> io::Result<Option<File>> {
    command.stdout(std::process::Stdio::piped());

    Ok(None)
}

#[cfg(windows)]
mod named_pipe {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    /// The bytes the pipe holds
    const BUFFER: u32 = 1 << 20;

    /// Tells the pipes of one process apart
    static NEXT_PIPE_NUMBER: AtomicU64 = AtomicU64::new(0);

    /// Creates a named pipe of `BUFFER` bytes. Returns its read end, then
    /// its write end. The write end is opened here, so nothing waits for a
    /// client
    pub(super) fn create() -> io::Result<(File, File)> {
        let number = NEXT_PIPE_NUMBER.fetch_add(1, Relaxed);
        let name = format!(r"\\.\pipe\remuxkit-frames-{}-{number}", std::process::id());
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();

        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives
        // the call. A null security-attributes pointer is allowed
        let read_end = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                BUFFER,
                BUFFER,
                0,
                ptr::null(),
            )
        };
        if read_end == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `read_end` is not INVALID_HANDLE_VALUE, so it is an open
        // handle. It was created above, and nothing else owns it
        let read_end = unsafe { OwnedHandle::from_raw_handle(read_end) };

        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives
        // the call. The security attributes and the template file may be
        // null
        let write_end = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if write_end == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `write_end` is not INVALID_HANDLE_VALUE, so it is an open
        // handle. It was opened above, and nothing else owns it
        let write_end = unsafe { OwnedHandle::from_raw_handle(write_end) };

        Ok((File::from(read_end), File::from(write_end)))
    }
}

/// Where the frames of `child` come from. `pipe_read_end` is what
/// `set_frame_stdout` returned for the command that spawned it
pub(crate) fn frame_reader(child: &mut Child, pipe_read_end: Option<File>) -> Box<dyn Read + Send> {
    match pipe_read_end {
        Some(read_end) => Box::new(read_end),
        None => Box::new(child.stdout.take().expect("stdout was piped")),
    }
}

/// How the frames on ffmpeg's stdout ended
pub(crate) struct ReceivedFrames {
    /// How many frames came, or why they stopped short
    pub(crate) frames: Result<u64, FramesFailure>,
    /// Whether ffmpeg was killed. Frames that stop short while it runs kill
    /// it
    pub(crate) killed: bool,
}

/// Hands each frame of ffmpeg's `stdout` to `frame`, in the order ffmpeg
/// writes them, as yuv420p10le. `format` is how ffmpeg writes them. Once
/// `cancel` is set, the frames stop. Frames that stop short while `child`
/// runs kill it. Returns once `stdout` is no longer read. The kill ends a
/// read that waits on it
pub(crate) fn receive_frames_off_stdout(
    child: &Mutex<Child>,
    stdout: Box<dyn Read + Send>,
    format: FrameFormat,
    cancel: &AtomicBool,
    frame: &mut ReceiveFrame,
) -> ReceivedFrames {
    let (read, received) = mpsc::sync_channel(FRAMES_IN_FLIGHT);
    let (handed_back, empty) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || read_frames(stdout, format, &read, &empty));
        let frames = receive_frames(received, handed_back, cancel, frame);
        let killed = frames.is_err() && kill_running(child);

        ReceivedFrames { frames, killed }
    })
}

/// Hands each frame of `received` to `frame`, then hands its buffer back
/// on `handed_back`. Returns how many frames came.
///
/// Both channels close when this returns. The thread that reads the
/// frames then stops, also while it waits for a buffer to come back
fn receive_frames(
    received: Receiver<Result<RawFrame, Failure>>,
    handed_back: Sender<Vec<u8>>,
    cancel: &AtomicBool,
    frame: &mut ReceiveFrame,
) -> Result<u64, FramesFailure> {
    let mut count = 0;
    for raw in received {
        if cancel.load(Relaxed) {
            return Err(FramesFailure::Stream(Failure::Cancelled));
        }

        let raw = raw.map_err(FramesFailure::Stream)?;
        frame((raw.width, raw.height), &raw.bytes).map_err(FramesFailure::Receiver)?;
        count += 1;
        let _ = handed_back.send(raw.bytes);
    }

    Ok(count)
}

/// Reads the frames off `stdout` into `read`, as yuv420p10le. `format` is
/// how ffmpeg writes them. At most `FRAMES_IN_FLIGHT` frames are read and
/// not yet handed back. A frame's buffer is one handed back on `empty`, or
/// a new one while fewer than `FRAMES_IN_FLIGHT` exist. Ends at the end of
/// `stdout`, at the first failure, or once the receiver stops taking
/// frames
fn read_frames(
    stdout: Box<dyn Read + Send>,
    format: FrameFormat,
    read: &SyncSender<Result<RawFrame, Failure>>,
    empty: &Receiver<Vec<u8>>,
) {
    let mut stdout = BufReader::with_capacity(CHUNK, stdout);
    // the P010 frames are read a staging buffer at a time
    let (header, mut staging) = match format {
        FrameFormat::Y4m => (read_header(&mut stdout), Vec::new()),
        FrameFormat::P010 { width, height } => (Ok(Some((width, height))), vec![0; CHUNK]),
    };
    let (width, height) = match header {
        Ok(Some(size)) => size,
        // ffmpeg wrote nothing, and its log says why
        Ok(None) => return,
        Err(failure) => {
            let _ = read.send(Err(failure));
            return;
        }
    };
    let mut buffers = 0;

    loop {
        let mut bytes = match empty.try_recv() {
            Ok(bytes) => bytes,
            Err(_) if buffers < FRAMES_IN_FLIGHT => {
                buffers += 1;
                vec![0; frame_len(width, height)]
            }
            Err(_) => match empty.recv() {
                Ok(bytes) => bytes,
                Err(_) => return,
            },
        };

        let frame_read = match format {
            FrameFormat::Y4m => read_frame(&mut stdout, &mut bytes),
            FrameFormat::P010 { width, height } => {
                read_p010_frame(&mut stdout, (width, height), &mut staging, &mut bytes)
            }
        };
        let frame = match frame_read {
            Ok(true) => RawFrame {
                width,
                height,
                bytes,
            },
            Ok(false) => return,
            Err(failure) => {
                let _ = read.send(Err(failure));
                return;
            }
        };
        if read.send(Ok(frame)).is_err() {
            return;
        }
    }
}

/// How many bytes a yuv420p10le frame of `width` by `height` takes
pub(crate) fn frame_len(width: usize, height: usize) -> usize {
    let chroma_plane = width.div_ceil(2) * height.div_ceil(2);

    2 * (width * height + 2 * chroma_plane)
}

/// Reads the header of the frames ffmpeg writes. Returns their width and
/// height. `None` when ffmpeg wrote nothing
fn read_header(stdout: &mut impl BufRead) -> Result<Option<(usize, usize)>, Failure> {
    let Some(line) = read_line(stdout)? else {
        return Ok(None);
    };
    let mut words = line.split(' ');
    let not_y4m = || Failure::Stream(format!("ffmpeg's frames start with {line:?}"));
    if words.next() != Some("YUV4MPEG2") {
        return Err(not_y4m());
    }

    let (mut width, mut height, mut colour_space) = (None, None, None);
    for word in words {
        match word.split_at_checked(1) {
            Some(("W", value)) => width = value.parse().ok(),
            Some(("H", value)) => height = value.parse().ok(),
            Some(("C", value)) => colour_space = Some(value),
            _ => {}
        }
    }

    match (width, height, colour_space) {
        (Some(width), Some(height), Some("420p10")) => Ok(Some((width, height))),
        _ => Err(not_y4m()),
    }
}

/// Reads one frame into `bytes`, which is as long as a frame. Returns
/// false at the end of the frames
fn read_frame(stdout: &mut impl BufRead, bytes: &mut [u8]) -> Result<bool, Failure> {
    let Some(line) = read_line(stdout)? else {
        return Ok(false);
    };
    if line.split(' ').next() != Some("FRAME") {
        return Err(Failure::Stream(format!(
            "a frame of ffmpeg's starts with {line:?}"
        )));
    }

    read_frame_bytes(stdout, bytes)?;

    Ok(true)
}

/// Reads `bytes` whole off `stdout`. Fails for a frame cut short
fn read_frame_bytes(stdout: &mut impl Read, bytes: &mut [u8]) -> Result<(), Failure> {
    stdout.read_exact(bytes).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => {
            Failure::Stream("ffmpeg's last frame is cut short".to_owned())
        }
        _ => Failure::Io(e),
    })
}

/// Reads one raw P010 frame off `stdout` into `bytes` as yuv420p10le.
/// The frame is `width` by `height`, and both are even. `bytes` is as long
/// as a frame. P010 holds each 10-bit code in a sample's top bits. Its
/// chroma plane holds Cb and Cr in turn. `staging` takes one read at a
/// time. Its length is a multiple of 4. Returns false at the end of the
/// frames
fn read_p010_frame(
    stdout: &mut impl BufRead,
    (width, height): (usize, usize),
    staging: &mut [u8],
    bytes: &mut [u8],
) -> Result<bool, Failure> {
    if stdout.fill_buf()?.is_empty() {
        return Ok(false);
    }

    let (luma, chroma) = bytes.split_at_mut(2 * width * height);
    let (cb, cr) = chroma.split_at_mut(chroma.len() / 2);
    for luma_part in luma.chunks_mut(staging.len()) {
        let p010 = &mut staging[..luma_part.len()];
        read_frame_bytes(stdout, p010)?;
        let samples = luma_part.as_chunks_mut().0.iter_mut();
        for (sample, &p010_sample) in samples.zip(p010.as_chunks().0) {
            *sample = ten_bit_sample(p010_sample);
        }
    }

    // 4 bytes of P010 chroma give one Cb and one Cr sample. A read of
    // `staging` so fills half its length of `cb` and of `cr`
    let part_len = staging.len() / 2;
    for (cb_part, cr_part) in cb.chunks_mut(part_len).zip(cr.chunks_mut(part_len)) {
        let p010 = &mut staging[..2 * cb_part.len()];
        read_frame_bytes(stdout, p010)?;
        let parts = cb_part
            .as_chunks_mut()
            .0
            .iter_mut()
            .zip(cr_part.as_chunks_mut().0);
        for ((cb_sample, cr_sample), pair) in parts.zip(p010.as_chunks::<4>().0) {
            let [cb_low, cb_high, cr_low, cr_high] = *pair;
            *cb_sample = ten_bit_sample([cb_low, cb_high]);
            *cr_sample = ten_bit_sample([cr_low, cr_high]);
        }
    }

    Ok(true)
}

/// The little-endian yuv420p10le sample of the P010 sample `sample`
fn ten_bit_sample(sample: [u8; 2]) -> [u8; 2] {
    (u16::from_le_bytes(sample) >> 6).to_le_bytes()
}

/// The next line of `stdout`, without its line feed. `None` at the end
fn read_line(stdout: &mut impl BufRead) -> Result<Option<String>, Failure> {
    let mut line = Vec::new();
    stdout
        .take(LONGEST_HEADER_LINE)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }

    if line.pop() != Some(b'\n') {
        let line = String::from_utf8_lossy(&line);
        return Err(Failure::Stream(format!(
            "ffmpeg's frames have a line {line:?} with no end"
        )));
    }

    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The width and height of the test frames
    const SIZE: (usize, usize) = (64, 48);

    #[test]
    fn the_frames_header_gives_their_size() {
        let header = |text: &str| read_header(&mut text.as_bytes());

        let size = header("YUV4MPEG2 W64 H48 F24:1 Ip A1:1 C420p10 XYSCSS=420P10\n");
        assert_eq!(size.unwrap(), Some(SIZE));
        assert_eq!(header("").unwrap(), None);
        assert!(
            header("YUV4MPEG2 W64 H48 C420jpeg\n").is_err(),
            "8-bit frames"
        );
        assert!(header("RIFF W64 H48 C420p10\n").is_err());
    }

    #[test]
    fn a_p010_frame_is_read_as_planar_ten_bit_samples() {
        // a 4 by 2 frame: 8 luma samples, then 2 pairs of Cb and Cr
        let codes: [u16; 12] = [64, 65, 940, 1023, 0, 1, 2, 3, 512, 300, 700, 1000];
        let p010: Vec<u8> = codes
            .iter()
            .flat_map(|code| (code << 6).to_le_bytes())
            .collect();
        let planar: Vec<u8> = [&codes[..8], &[512, 700], &[300, 1000]]
            .concat()
            .iter()
            .flat_map(|code| code.to_le_bytes())
            .collect();
        let frames = [p010.clone(), p010].concat();

        // a staging buffer smaller than a plane reads it in parts
        for staging_len in [4, 8, 1024] {
            let mut stdout: &[u8] = &frames;
            let mut staging = vec![0; staging_len];
            let mut bytes = vec![0; frame_len(4, 2)];
            for _ in 0..2 {
                let read = read_p010_frame(&mut stdout, (4, 2), &mut staging, &mut bytes);
                assert!(read.unwrap());
                assert_eq!(bytes, planar, "staging {staging_len}");
            }

            let ended = read_p010_frame(&mut stdout, (4, 2), &mut staging, &mut bytes);
            assert!(!ended.unwrap());
        }

        // after a whole frame, the next cut inside a read, at the end of a
        // read, and between its luma and chroma
        for cut_at in [30, 32, 40] {
            let mut cut: &[u8] = &frames[..cut_at];
            let mut bytes = vec![0; frame_len(4, 2)];
            let mut read = || read_p010_frame(&mut cut, (4, 2), &mut [0; 8], &mut bytes);
            assert!(read().unwrap());
            let failed = read().unwrap_err();
            assert!(
                matches!(failed, Failure::Stream(ref m) if m.contains("cut short")),
                "{cut_at}: {failed:?}"
            );
        }
    }

    #[test]
    fn a_frame_cut_short_fails() {
        let mut bytes = [0; 4];
        let mut whole: &[u8] = b"FRAME\n0123";
        let mut cut: &[u8] = b"FRAME\n012";

        assert!(read_frame(&mut whole, &mut bytes).unwrap());
        assert_eq!(&bytes, b"0123");
        assert!(!read_frame(&mut whole, &mut bytes).unwrap());
        let failed = read_frame(&mut cut, &mut bytes).unwrap_err();
        assert!(
            matches!(failed, Failure::Stream(ref m) if m.contains("cut short")),
            "{failed:?}"
        );
    }
}
