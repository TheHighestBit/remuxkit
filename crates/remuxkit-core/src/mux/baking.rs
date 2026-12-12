use std::path::{Path, PathBuf};

use super::{BareHevc, IvfFile};
use crate::dovi::Carry;
use crate::gpu_stream::GpuStreamPatch;
use crate::probe::Hdr10Info;

/// The number of a bake's one track in its source, as `MuxedTrack::number`
/// counts it. The entry that the reader of a bake's stream makes states it
pub(crate) const BAKED_TRACK_NUMBER: u64 = 1;

/// The stream that a bake wrote before the mux, by what reads it. Each
/// names the bake's times file
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BakedStream {
    /// A bare HEVC stream, which remuxkit's framer reads
    Hevc(BareHevc),
    /// An IVF file of AV1, which remuxkit's IVF reader reads
    Av1(IvfFile),
}

impl BakedStream {
    pub(crate) fn path(&self) -> &Path {
        match self {
            BakedStream::Hevc(stream) => &stream.path,
            BakedStream::Av1(ivf) => &ivf.path,
        }
    }
}

/// A bake's encode of one track of another source of the job, which a step
/// ahead of the mux wrote to a file. The output keeps it in the place of the
/// track the bake read
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Baking {
    /// The source of the track the bake read, by its place among the job's
    /// sources
    pub(crate) fed_source: usize,
    /// The number of the track the bake read in its file, as
    /// `MuxedTrack::number` counts it. The baked track's entry takes the
    /// track's flags, name, languages and Colour, and its frames lie where
    /// the track's frames lie
    pub(crate) fed_number: u64,
    /// The file of the track the bake read
    pub(crate) fed_path: PathBuf,
    /// How a message names the track the bake read: `video #0`
    pub(crate) label: String,
    pub(crate) stream: BakedStream,
    /// The carry of the Dolby Vision and HDR10+ of the track the bake read
    /// into the baked frames. The mux reads that track's frames for it
    pub(crate) carry: Option<Carry>,
    /// What is written into the frames of a bake on a GPU that carries
    /// nothing dynamic
    pub(crate) gpu_stream_patch: Option<GpuStreamPatch>,
    /// The static HDR10 values of the baked picture. The entry states each
    /// of them that the entry of the track the bake read states
    pub(crate) static_hdr10: Hdr10Info,
    /// The frame rate the track the bake read declares, a numerator and a
    /// denominator, for the tap of a kept AV1 bake. `None` where the track
    /// declares none, and for every other bake
    pub(crate) ivf_rate: Option<(u32, u32)>,
    /// The aspect the baked picture is shown at, a width over a height. The
    /// bake's frames reach its encoder without a pixel aspect, so its
    /// stream shows square pixels. An MP4 reader's entry takes the shape of
    /// `pasp` only where `tkhd` states none. `None` where the picture's own
    /// pixels give its shape
    pub(crate) shown_aspect: Option<(u64, u64)>,
    /// The line of the encoder's parameters, which the output holds as
    /// the tag `ENCODER_SETTINGS` of the baked track. `None` for x265,
    /// whose stream holds a record of its settings
    pub(crate) settings_tag: Option<String>,
}
