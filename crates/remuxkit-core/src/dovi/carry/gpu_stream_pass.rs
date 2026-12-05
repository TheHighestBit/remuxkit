use std::fs::{self, File};
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::super::ivf::{IvfUnitWriter, ivf_file, ivf_picture};
use super::super::matroska::with_parameter_sets;
use super::super::obu;
use super::super::source::{Av1Source, Source};
use super::super::writer::{AnnexBWriter, UnitTime, UnitWriter};
use super::super::{CHUNK, Failure, Progress};
use super::{
    FrameMetadata, UnitPatch, encoded_frame_failure, require_mkvmerge_readable, write_unit,
};
use crate::backends::mkvmerge::nearest_millis;
use crate::fel::frame_times::write_frame_times;
use crate::gpu_stream::GpuStreamPatch;
use crate::spec::VideoCodec;

/// The pass that writes a patch into a GPU encode that carries nothing
/// dynamic. It reads the encode alone, outside the copy
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GpuStreamPass {
    /// The scratch Matroska file that holds the encode, and the encoded
    /// track's number there
    pub(crate) encoded: (PathBuf, u64),
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The bare stream written. HEVC is written in Annex B, and AV1 in IVF
    pub(crate) output: PathBuf,
    /// Whether `output` is the track's own extraction, a file the job
    /// leaves. Scratch for the remux is not. An IVF extraction warns of the
    /// steps its frames leave empty, and of frames at no steady frame rate
    pub(crate) output_is_extraction: bool,
    /// The codec of the encoded frames
    pub(crate) codec: VideoCodec,
    /// The file of the written frames' times, for mkvmerge. `None` when
    /// mkvmerge does not read the bare stream
    pub(crate) timestamps: Option<PathBuf>,
    /// The nanoseconds one frame of the track lasts. `None` when the track
    /// declares no frame rate
    pub(crate) frame_duration: Option<u64>,
    /// The track's frame rate, as a numerator and a denominator. An IVF
    /// output counts its frames' times in it when the frames lie on its
    /// steps. `None` when the track declares none
    pub(crate) frame_rate: Option<(u32, u32)>,
    pub(crate) patch: GpuStreamPatch,
}

/// Writes the encode of `pass` with its patch as a bare stream, and the
/// file of its frames' times. HEVC is written in Annex B, and AV1 in IVF.
/// Blocks until both are written. Returns the pass's warnings. `cancel` is
/// read once per frame
pub(crate) fn patch_gpu_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    match pass.codec {
        VideoCodec::Hevc => {
            patch_hevc_stream(pass, progress, cancel)?;
            Ok(Vec::new())
        }
        VideoCodec::Av1 => patch_av1_stream(pass, progress, cancel),
    }
}

/// `patch_gpu_stream` of an HEVC encode
fn patch_hevc_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), Failure> {
    let (encoded, encoded_track) = &pass.encoded;
    let mut encoded = Source::open(encoded, Some(*encoded_track))?;
    let mut progress = Progress::new(encoded.len(), progress);
    let patch = UnitPatch::of(pass.patch);
    let no_metadata = FrameMetadata::default();

    let mut out = AnnexBWriter(BufWriter::with_capacity(CHUNK, File::create(&pass.output)?));
    let tick = encoded.timestamp_scale();
    let parameter_sets = encoded.parameter_sets().to_vec();
    let mut times = Vec::new();
    let mut decoded = 0;
    while let Some(block) = encoded.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let nals = with_parameter_sets(block.nals, decoded == 0, &parameter_sets);
        write_unit(&mut out, decoded, &nals, &no_metadata, Some(&patch))?;

        times.push(block.timestamp * tick);
        decoded += 1;
        progress.at(encoded.bytes_read());
    }

    out.finish()?;
    require_mkvmerge_readable(decoded, pass.timestamps.is_some())?;

    if let Some(path) = &pass.timestamps {
        times.sort_unstable();
        write_frame_times(path, &times, pass.frame_duration)?;
    }

    progress.at(encoded.len());

    Ok(())
}

/// `patch_gpu_stream` of an AV1 encode. Each unit takes the static HDR10
/// values of the pass's patch. The IVF header takes the picture's size
/// from the scratch file. Its rate is the rate of the frames' times
/// (`IvfRate`). A frame's time counts its steps from 0, as in the bake's
/// own IVF file. Returns the warning of an extraction whose frames leave
/// steps empty or lie at no steady frame rate
fn patch_av1_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let (encoded, encoded_track) = &pass.encoded;
    let encoded_len = fs::metadata(encoded)?.len();
    let mut source = Av1Source::open(encoded, Some(*encoded_track))?;
    let mut progress = Progress::new(encoded_len, progress);
    let written = (pass.patch.static_hdr10).map(obu::static_hdr10_obus);
    let picture = ivf_picture(source.picture_size())?;
    let mut ivf = IvfUnitWriter::fitting_rate(ivf_file(&pass.output)?, picture, pass.frame_rate)?;
    let tick = source.timestamp_scale();
    let mut times = Vec::new();
    while let Some(block) = source.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let time = block.timestamp * tick;
        let unit = match &written {
            Some(obus) => obu::with_static_hdr10_obus(block.unit, obus)
                .map_err(|reason| encoded_frame_failure(nearest_millis(time), &reason))?,
            // the encoder's own values stay
            None => block.unit.to_vec(),
        };
        ivf.time_next_unit(UnitTime::MatroskaNanos(time));
        ivf.temporal_unit(times.len() as u64, &unit)?;
        times.push(time);
        progress.at(source.bytes_read());
    }

    let (_, timing) = ivf.finish()?;
    if let Some(path) = &pass.timestamps {
        times.sort_unstable();
        write_frame_times(path, &times, pass.frame_duration)?;
    }

    progress.at(encoded_len);
    let warning = (pass.output_is_extraction)
        .then(|| timing.warning(&pass.output))
        .flatten();

    Ok(warning.into_iter().collect())
}
