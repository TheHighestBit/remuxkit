use std::path::PathBuf;

use crate::backends::ffmpeg::fed_encode::EncodeRun;
use crate::dovi::Carry;
use crate::gpu_stream::GpuStreamPatch;

/// ffmpeg's encode of one track of another source of the job. The mux
/// feeds the track's packets to ffmpeg's stdin. ffmpeg writes the encoded
/// tracks that the output keeps to its stdout
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Encoding {
    /// The source the fed track is read from, by its place among the job's
    /// sources
    pub(crate) fed_source: usize,
    /// The fed track's number in its file, as `MuxedTrack::number` counts
    /// it
    pub(crate) fed_number: u64,
    /// The file of the fed source. Messages name the encode's failures by
    /// it
    pub(crate) fed_path: PathBuf,
    /// The encoded tracks that the output keeps beside the fed track, by
    /// their numbers in ffmpeg's stream. Every other encoded track takes
    /// the fed track's place
    pub(crate) derived: Vec<u64>,
    /// The carry of the fed track's Dolby Vision and HDR10+ into the
    /// encoded frames
    pub(crate) carry: Option<Carry>,
    /// What is written into the frames of a GPU encode that carries nothing
    /// dynamic
    pub(crate) gpu_stream_patch: Option<GpuStreamPatch>,
    /// The ffmpeg fed the track
    pub(crate) run: EncodeRun,
    /// The frame rate the fed track declares, a numerator and a
    /// denominator, for the tap of a kept AV1 encode. The tap's IVF file
    /// takes the rate that fits its frames' times, this one first, as the
    /// IVF file of an encode extracted alone does. `None` where the track
    /// declares none, and for every other encode
    pub(crate) ivf_rate: Option<(u32, u32)>,
    /// The aspect the encoded picture is shown at, a width over a height,
    /// where the fed track is a picture of an MP4 file. The MP4 reader's
    /// entry takes the shape `tkhd` states, else the one of `pasp`, else
    /// the stream's. It takes no display matrix, whose shape the probe
    /// gives the pixels. `None` for every other encode
    pub(crate) shown_aspect: Option<(u64, u64)>,
}
