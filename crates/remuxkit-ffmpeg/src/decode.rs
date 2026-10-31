use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::io::{self, Read};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};

/// ffmpeg's AV_LOG_ERROR
pub const LOG_ERROR: c_int = 16;

/// ffmpeg's AV_LOG_WARNING
pub const LOG_WARNING: c_int = 24;

/// The container of the bytes a `Decoder` reads
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Matroska,
    /// A bare HEVC stream
    Hevc,
    /// An IVF file of an AV1 track
    Ivf,
}

impl Container {
    /// The container's value in decode.c's `rk_container`
    fn c_value(self) -> c_int {
        match self {
            Container::Matroska => 1,
            Container::Hevc => 2,
            Container::Ivf => 3,
        }
    }
}

/// The codec of the track a `Decoder` decodes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Hevc,
    /// Decoded by ffmpeg's own AV1 decoder on a hardware device, else by
    /// dav1d. ffmpeg's own decodes through a hardware API alone
    Av1,
}

impl Codec {
    /// The codec's value in decode.c's `rk_codec`
    fn c_value(self) -> c_int {
        match self {
            Codec::Hevc => 1,
            Codec::Av1 => 2,
        }
    }
}

/// A hardware API that ffmpeg decodes through
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareApi {
    Vulkan,
    D3d11va,
    Vaapi,
    VideoToolbox,
}

impl HardwareApi {
    /// The API's value in decode.c's `rk_hardware`
    fn c_value(self) -> c_int {
        match self {
            HardwareApi::Vulkan => 1,
            HardwareApi::D3d11va => 2,
            HardwareApi::Vaapi => 3,
            HardwareApi::VideoToolbox => 4,
        }
    }
}

/// A hardware decoder's API and device
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareDevice {
    pub api: HardwareApi,
    /// ffmpeg's name of the device, such as the GPU's number in ffmpeg's
    /// Vulkan listing. `None` lets the API pick
    pub device: Option<String>,
}

/// Where a decoded frame's samples lie
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameLayout {
    /// yuv420p10le: a Y' plane, a Cb plane and a Cr plane of 10-bit codes
    /// in 16-bit samples
    Planar,
    /// A Y' plane, and a plane of Cb and Cr in turn. A sample holds its
    /// code in its top 10 bits
    P010,
    /// No planes in memory. The picture is in a P010 Vulkan image on the
    /// caller's device
    VulkanImage,
}

impl FrameLayout {
    /// How many planes in memory a frame of the layout has
    fn plane_count(self) -> usize {
        match self {
            FrameLayout::Planar => 3,
            FrameLayout::P010 => 2,
            FrameLayout::VulkanImage => 0,
        }
    }
}

/// What decodes a track, and what is done to its frames
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderConfig {
    pub container: Container,
    pub codec: Codec,
    /// `None` decodes on the CPU
    pub hardware: Option<HardwareDevice>,
    /// ffmpeg's filters after the container's crop, as one filter string
    pub filters: Option<String>,
    /// How many frames the caller holds at once
    pub frames_held: usize,
}

/// What happened while the decoder opened
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    /// The hardware device's error when it did not open. The CPU then
    /// decodes
    pub device_error: Option<FfmpegError>,
}

/// What a decoder counted so far
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeStats {
    pub frames: u64,
    /// Packets the decoder refused, and frames it failed to give
    pub decode_errors: u64,
    /// Frames the decoder gave with concealed errors
    pub corrupt_frames: u64,
    /// libavcodec left the hardware decoder for its software one
    pub software_fallback: bool,
}

/// An AVERROR of ffmpeg's
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FfmpegError(pub c_int);

impl fmt::Display for FfmpegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = [0 as c_char; 256];
        // SAFETY: `text` holds `text.len()` bytes, and rk_error_text writes a
        // NUL-terminated string of at most that many
        unsafe { rk_error_text(self.0, text.as_mut_ptr(), text.len()) };
        // SAFETY: rk_error_text left a NUL-terminated string in `text`
        let text = unsafe { CStr::from_ptr(text.as_ptr()) };

        f.write_str(&text.to_string_lossy())
    }
}

/// Why a decode stopped
#[derive(Debug)]
pub enum DecodeError {
    /// The bytes could not be read
    Read(io::Error),
    Ffmpeg(FfmpegError),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Read(error) => write!(f, "{error}"),
            DecodeError::Ffmpeg(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DecodeError::Read(error) => Some(error),
            DecodeError::Ffmpeg(_) => None,
        }
    }
}

/// Whether the linked libraries are the versions of the headers the shim
/// was compiled against
pub fn libraries_match_headers() -> bool {
    // SAFETY: rk_check_versions takes nothing and only reads versions
    unsafe { rk_check_versions() == 0 }
}

/// What takes ffmpeg's log: a line's AV_LOG_ level and its text
type LogSink = Box<dyn Fn(c_int, &str) + Send + Sync>;

static LOG_SINK: Mutex<Option<LogSink>> = Mutex::new(None);

/// Sends ffmpeg's log to `sink` from now on, for the whole process. Lines
/// above `level`, such as `LOG_WARNING`, are dropped
pub fn set_log(level: c_int, sink: impl Fn(c_int, &str) + Send + Sync + 'static) {
    *LOG_SINK.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(sink));
    // SAFETY: `forward_log_line` lives for the whole program
    unsafe { rk_set_log(forward_log_line, level) };
}

extern "C" fn forward_log_line(level: c_int, line: *const c_char) {
    // SAFETY: the shim hands over a NUL-terminated line that outlives the
    // call
    let line = unsafe { CStr::from_ptr(line) };
    let sink = LOG_SINK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(sink) = sink.as_ref() {
        sink(level, &line.to_string_lossy());
    }
}

/// What the shim's read callback reads from
struct Input {
    reader: Box<dyn Read + Send>,
    /// The error that ended the reading
    error: Option<io::Error>,
}

impl Input {
    /// The error of a decode that stopped with the AVERROR `ret`. A failed
    /// read comes first
    fn failure(&mut self, ret: c_int) -> DecodeError {
        match self.error.take() {
            Some(error) => DecodeError::Read(error),
            None => DecodeError::Ffmpeg(FfmpegError(ret)),
        }
    }
}

extern "C" fn read_input(opaque: *mut c_void, buf: *mut u8, size: c_int) -> c_int {
    // SAFETY: `opaque` is the decoder's `Input`, which outlives the shim's
    // decoder. Only the thread in a call into the shim calls back
    let input = unsafe { &mut *opaque.cast::<Input>() };
    let len = usize::try_from(size).expect("ffmpeg asks for a positive size");
    // SAFETY: the shim hands over a buffer of `size` bytes
    let buf = unsafe { std::slice::from_raw_parts_mut(buf, len) };
    loop {
        match input.reader.read(buf) {
            Ok(n) => return c_int::try_from(n).expect("a read fits the buffer"),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                input.error = Some(error);
                return -1;
            }
        }
    }
}

/// A video track's decoder that reads the track from a `Read`. Its frames
/// are those ffmpeg's command line decodes for a measurement
pub struct Decoder {
    raw: *mut RkDecoder,
    /// From `Box::into_raw`. The shim's decoder reads through it
    input: *mut Input,
    /// A failed read ended the track
    read_failed: bool,
}

// SAFETY: `Decoder` is not `Sync`, so one thread at a time calls into the
// shim's decoder. The shim's decoder keeps no thread-local state
unsafe impl Send for Decoder {}

impl Decoder {
    /// Opens the decoder of the first video stream of the bytes `input`
    /// gives. `Opened` reports a hardware device that did not open. The CPU
    /// then decodes
    pub fn open(
        config: &DecoderConfig,
        input: impl Read + Send + 'static,
    ) -> Result<(Decoder, Opened), DecodeError> {
        Decoder::open_on(config, None, input)
    }

    /// Opens the decoder as `open` does. A `shared_device` is a Vulkan
    /// device from rk_vulkan_device_adopt. The decoder decodes on it in place
    /// of `config.hardware`
    pub(crate) fn open_on(
        config: &DecoderConfig,
        shared_device: Option<NonNull<c_void>>,
        input: impl Read + Send + 'static,
    ) -> Result<(Decoder, Opened), DecodeError> {
        let c_string = |text: &str| CString::new(text).expect("the string holds no NUL");
        let device = (config.hardware.as_ref())
            .and_then(|hardware| hardware.device.as_deref())
            .map(c_string);
        let filters = config.filters.as_deref().map(c_string);
        let c_pointer =
            |text: &Option<CString>| text.as_ref().map_or(ptr::null(), |text| text.as_ptr());
        let input = Box::into_raw(Box::new(Input {
            reader: Box::new(input),
            error: None,
        }));
        let raw_config = RkDecoderConfig {
            container: config.container.c_value(),
            codec: config.codec.c_value(),
            read: read_input,
            read_opaque: input.cast(),
            hardware: (config.hardware.as_ref())
                .map_or(RK_SOFTWARE, |hardware| hardware.api.c_value()),
            device: c_pointer(&device),
            shared_device: shared_device.map_or(ptr::null_mut(), NonNull::as_ptr),
            filters: c_pointer(&filters),
            frames_held: c_int::try_from(config.frames_held).expect("the frames held fit a C int"),
        };
        let mut raw = ptr::null_mut();
        let mut opened = RkOpened::default();
        // SAFETY: the shim copies the strings, and takes a reference of its
        // own to `shared_device`. It keeps `input` alone, which lives until
        // the decoder is dropped
        let ret = unsafe { rk_decoder_open(&mut raw, &raw_config, &mut opened) };
        if ret < 0 {
            // SAFETY: `input` came from `Box::into_raw`, and the shim freed
            // the decoder that read through it
            let mut input = unsafe { Box::from_raw(input) };
            return Err(input.failure(ret));
        }

        let decoder = Decoder {
            raw,
            input,
            read_failed: false,
        };
        let opened = Opened {
            device_error: (opened.device_error < 0).then_some(FfmpegError(opened.device_error)),
        };
        Ok((decoder, opened))
    }

    /// The next frame in display order. `None` at the end of the track.
    /// Once a call failed, each later call fails
    pub fn next_frame(&mut self) -> Result<Option<DecodedFrame>, DecodeError> {
        if self.read_failed {
            return Err(DecodeError::Ffmpeg(FfmpegError(EIO_ERROR)));
        }

        let mut frame = RkFrame::default();
        // SAFETY: `self.raw` is an open decoder, used from this thread alone
        let ret = unsafe { rk_decoder_receive(self.raw, &mut frame) };
        // SAFETY: the call into the shim has returned, so nothing reads
        // through `self.input` now
        let input = unsafe { &mut *self.input };
        match ret {
            RK_FRAME => Ok(Some(DecodedFrame::new(frame))),
            // a demuxer can take a failed read for the end of its bytes
            RK_END => match input.error.take() {
                Some(error) => {
                    self.read_failed = true;
                    Err(DecodeError::Read(error))
                }
                None => Ok(None),
            },
            error => Err(input.failure(error)),
        }
    }

    /// What the decoder counted so far
    pub fn stats(&self) -> DecodeStats {
        let mut stats = RkStats::default();
        // SAFETY: `self.raw` is an open decoder
        unsafe { rk_decoder_stats(self.raw, &mut stats) };

        DecodeStats {
            frames: stats.frames,
            decode_errors: stats.decode_errors,
            corrupt_frames: stats.corrupt_frames,
            software_fallback: stats.software_fallback != 0,
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` is an open decoder, closed here once
        unsafe { rk_decoder_close(self.raw) };
        // SAFETY: `self.input` came from `Box::into_raw`, and the shim's
        // decoder that read through it is closed
        drop(unsafe { Box::from_raw(self.input) });
    }
}

/// Holds ffmpeg's picture until it is dropped. Any thread may drop it
pub struct DecodedFrame {
    raw: RkFrame,
    width: usize,
    height: usize,
    layout: FrameLayout,
}

// SAFETY: ffmpeg's frames are reference counted with atomics. A frame may
// be read and freed on another thread than the decoder's
unsafe impl Send for DecodedFrame {}

impl DecodedFrame {
    fn new(raw: RkFrame) -> DecodedFrame {
        let size = |value| usize::try_from(value).expect("a frame's size is positive");
        let layout = match raw.layout {
            RK_PLANAR => FrameLayout::Planar,
            RK_P010 => FrameLayout::P010,
            RK_VULKAN_IMAGE => FrameLayout::VulkanImage,
            layout => unreachable!("decode.c gives no layout {layout}"),
        };

        DecodedFrame {
            width: size(raw.width),
            height: size(raw.height),
            layout,
            raw,
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn layout(&self) -> FrameLayout {
        self.layout
    }

    /// ffmpeg's AVFrame
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn av_frame(&self) -> *mut c_void {
        self.raw.frame
    }

    /// The bytes of plane `index` and the bytes from one row's start to the
    /// next's. The last row ends where its samples end. A P010 frame has
    /// two planes. A Vulkan image has none in memory
    pub fn plane(&self, index: usize) -> (&[u8], usize) {
        let planes = self.layout.plane_count();
        assert!(
            index < planes,
            "a {:?} frame has {planes} planes",
            self.layout
        );
        let rows = match index {
            0 => self.height,
            _ => self.height.div_ceil(2),
        };
        let stride = usize::try_from(self.raw.strides[index]).expect("rows run downward");
        let len = stride * (rows - 1) + self.row_len(index);
        // SAFETY: plane `index` of an ffmpeg frame of this layout holds
        // `rows` rows `stride` bytes apart, the last of at least `row_len`
        // bytes, while the frame lives
        let bytes = unsafe { std::slice::from_raw_parts(self.raw.planes[index], len) };

        (bytes, stride)
    }

    /// The samples of each row of plane `index`, top to bottom, without the
    /// bytes between the rows
    pub fn rows(&self, index: usize) -> impl Iterator<Item = &[u8]> {
        let (bytes, stride) = self.plane(index);
        let row_len = self.row_len(index);

        bytes.chunks(stride).map(move |row| &row[..row_len])
    }

    /// The bytes of a row's samples in plane `index`
    fn row_len(&self, index: usize) -> usize {
        let samples = match (self.layout, index) {
            (FrameLayout::VulkanImage, _) => unreachable!("a Vulkan image has no planes in memory"),
            (_, 0) => self.width,
            (FrameLayout::P010, _) => 2 * self.width.div_ceil(2),
            (FrameLayout::Planar, _) => self.width.div_ceil(2),
        };

        2 * samples
    }
}

impl Drop for DecodedFrame {
    fn drop(&mut self) {
        // SAFETY: the frame came from rk_decoder_receive and is freed here
        // once
        unsafe { rk_frame_release(&mut self.raw) };
    }
}

/// rk_decoder_receive's result for a frame
const RK_FRAME: c_int = 0;

/// rk_decoder_receive's result at the end of the track
const RK_END: c_int = 1;

/// ffmpeg's AVERROR(EIO)
const EIO_ERROR: c_int = -5;

/// decode.c's `rk_hardware` value of ffmpeg's software decoder
const RK_SOFTWARE: c_int = 0;

/// decode.c's `rk_layout` value of a planar frame
const RK_PLANAR: c_int = 1;

/// decode.c's `rk_layout` value of a P010 frame
const RK_P010: c_int = 2;

/// decode.c's `rk_layout` value of a frame in a Vulkan image
const RK_VULKAN_IMAGE: c_int = 3;

/// decode.c's opaque decoder
#[repr(C)]
struct RkDecoder {
    _private: [u8; 0],
}

/// decode.c's `RkDecoderConfig`
#[repr(C)]
struct RkDecoderConfig {
    container: c_int,
    codec: c_int,
    read: extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int,
    read_opaque: *mut c_void,
    hardware: c_int,
    device: *const c_char,
    shared_device: *mut c_void,
    filters: *const c_char,
    frames_held: c_int,
}

/// decode.c's `RkOpened`
#[repr(C)]
#[derive(Default)]
struct RkOpened {
    device_error: c_int,
}

/// decode.c's `RkFrame`
#[repr(C)]
struct RkFrame {
    width: c_int,
    height: c_int,
    layout: c_int,
    planes: [*const u8; 3],
    strides: [c_int; 3],
    frame: *mut c_void,
}

impl Default for RkFrame {
    fn default() -> RkFrame {
        RkFrame {
            width: 0,
            height: 0,
            layout: 0,
            planes: [ptr::null(); 3],
            strides: [0; 3],
            frame: ptr::null_mut(),
        }
    }
}

/// decode.c's `RkStats`
#[repr(C)]
#[derive(Default)]
struct RkStats {
    frames: u64,
    decode_errors: u64,
    corrupt_frames: u64,
    software_fallback: c_int,
}

unsafe extern "C" {
    fn rk_set_log(sink: extern "C" fn(c_int, *const c_char), level: c_int);
    fn rk_check_versions() -> c_int;
    fn rk_error_text(error: c_int, buf: *mut c_char, size: usize);
    fn rk_decoder_open(
        decoder: *mut *mut RkDecoder,
        config: *const RkDecoderConfig,
        opened: *mut RkOpened,
    ) -> c_int;
    fn rk_decoder_receive(decoder: *mut RkDecoder, frame: *mut RkFrame) -> c_int;
    fn rk_frame_release(frame: *mut RkFrame);
    fn rk_decoder_stats(decoder: *const RkDecoder, stats: *mut RkStats);
    fn rk_decoder_close(decoder: *mut RkDecoder);
}
