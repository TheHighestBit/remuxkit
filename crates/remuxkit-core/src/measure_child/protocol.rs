use serde::{Deserialize, Serialize};

use crate::backends::ffmpeg::HardwareDecoder;
use crate::dovi::StreamFormat;
use crate::hdr10plus_measure::{MeasuredPicture, MeasuredScene};
use crate::spec::VideoCodec;
use crate::tools::DecodeOn;

/// The version of the spec and of the events. A child refuses a spec of
/// another version. An update in place can start a new child under an
/// old parent
pub(super) const PROTOCOL: u32 = 2;

/// How many frames apart a child says how far it got
pub(super) const FRAMES_EVENT_STEP: u64 = 100;

/// The protocol of a spec, read before the rest. A spec of another protocol
/// can have another shape
#[derive(Deserialize)]
struct SpecProtocol {
    protocol: u32,
}

/// The spec in `json`. Fails with a message when it does not read, or when
/// it is of another protocol
pub(super) fn read_spec(json: &str) -> Result<MeasureSpec, String> {
    let unreadable = |e| format!("the measuring child's spec does not read: {e}");
    let SpecProtocol { protocol } = serde_json::from_str(json).map_err(unreadable)?;
    if protocol != PROTOCOL {
        return Err(format!(
            "the measuring child speaks protocol {PROTOCOL}, and its spec {protocol}. Restart \
             remuxkit"
        ));
    }

    serde_json::from_str(json).map_err(unreadable)
}

/// What a measuring child measures, and on what. It names no file: the
/// parent feeds the track on the child's stdin
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct MeasureSpec {
    pub(super) protocol: u32,
    /// How a message names the track: `video #0`
    pub(super) name: String,
    /// The container of the fed track. A Matroska track comes as a stream
    /// of its own
    pub(super) container: StreamFormat,
    /// The codec of the fed track, which picks its decoder
    pub(super) codec: VideoCodec,
    /// ffmpeg's filters on the decoded picture
    pub(super) filters: Vec<String>,
    pub(super) picture: MeasuredPicture,
    /// The hardware decoder that `hardware_decoder` picked. `None` decodes
    /// in software
    pub(super) hardware: Option<HardwareDecoder>,
    /// The pick the hardware decoder came from. It also picks what measures
    pub(super) decode_on: DecodeOn,
    /// Whether a Vulkan decode may share the measuring GPU's device. The
    /// decoder's frames then stay on the GPU
    pub(super) share_gpu: bool,
}

/// An event of a measuring child. Each is one line of JSON on the child's
/// stdout
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ChildEvent {
    /// How a job names the decoder
    Decoder(String),
    /// How a job names the device that measures, and whether it is a GPU.
    /// A second one names the CPU once the CPU kernel takes over from the
    /// GPU kernel
    MeasuringDevice {
        name: String,
        on_gpu: bool,
    },
    /// What the child does: the decoder opens, the GPU is picked, then the
    /// frames are measured. A child that shares the GPU's device picks the
    /// GPU first
    Phase(ChildPhase),
    /// The decoder and the GPU kernel share the GPU's device from now on
    SharedGpu,
    /// How many frames were measured so far
    Frames(u64),
    Warning(String),
    Ended(MeasuredTrack),
    Failed(ChildFailure),
}

/// What a measuring child does
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ChildPhase {
    /// The decoder and its device open, and it decodes the first frame. A
    /// hardware decoder's session starts there
    OpeningDecoder,
    /// wgpu lists the GPUs and picks the one that measures
    PickingGpu,
    /// The device that the decoder and the GPU kernel share opens
    SharingGpu,
    /// The GPU kernel's device and pipelines open, and it takes the first
    /// frame
    OpeningKernel,
    /// The other frames are decoded and measured
    Measuring,
}

/// What a measuring child found once its track ended
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct MeasuredTrack {
    /// How many frames the decode gave
    pub(super) frames: u64,
    pub(super) scenes: Vec<MeasuredScene>,
    /// How many decode errors ffmpeg concealed
    pub(super) concealed: u64,
}

/// Why a measuring child stopped short
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ChildFailure {
    /// The child cannot take its spec: none came, it does not read, or it
    /// is of another protocol. Or the linked libraries are not the shim's
    Refused(String),
    /// The fed bytes could not be read
    Read {
        message: String,
        /// The OS error code, when the error has one
        code: Option<i32>,
    },
    /// ffmpeg failed
    Decode {
        /// ffmpeg's error, as text
        message: String,
        /// The last error lines of ffmpeg's log
        errors: Vec<String>,
    },
    /// The measurement failed: a frame of another size, a failed check
    Measure(String),
    /// The GPU's shared device failed while it held decoded frames. A
    /// decode on a device of the decoder's own can measure them
    GpuLost(String),
}
