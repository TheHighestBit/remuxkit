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
use super::{FrameMetadata, UnitPatch, encoded_frame_failure, write_unit};
use crate::gpu_stream::GpuStreamPatch;
use crate::spec::VideoCodec;
use crate::time_rounding::nearest_millis;

/// The pass that writes a patch into a GPU encode that carries nothing
/// dynamic. It reads the encode alone, outside the mux
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GpuStreamPass {
    /// The scratch Matroska file that holds the encode, and the encoded
    /// track's number there
    pub(crate) encoded: (PathBuf, u64),
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The track's own extraction, a bare stream. HEVC is written in Annex
    /// B, and AV1 in IVF. An IVF extraction warns of the steps its frames
    /// leave empty, and of frames at no steady frame rate
    pub(crate) output: PathBuf,
    /// The codec of the encoded frames
    pub(crate) codec: VideoCodec,
    /// The track's frame rate, as a numerator and a denominator. An IVF
    /// output counts its frames' times in it when the frames lie on its
    /// steps. `None` when the track declares none
    pub(crate) frame_rate: Option<(u32, u32)>,
    pub(crate) patch: GpuStreamPatch,
}

/// Writes the encode of `pass` with its patch as a bare stream. HEVC is
/// written in Annex B, and AV1 in IVF. Blocks until the stream is written.
/// Returns the pass's warnings. `cancel` is read once per frame
pub(crate) fn patch_gpu_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    match pass.codec {
        VideoCodec::Hevc => patch_hevc_stream(pass, progress, cancel),
        VideoCodec::Av1 => patch_av1_stream(pass, progress, cancel),
    }
}

/// `patch_gpu_stream` of an HEVC encode. Returns the warnings of the read
fn patch_hevc_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let (encoded, encoded_track) = &pass.encoded;
    let mut encoded = Source::open(encoded, Some(*encoded_track))?;
    let mut progress = Progress::new(encoded.len(), progress);
    let patch = UnitPatch::of(pass.patch);
    let no_metadata = FrameMetadata::default();

    let mut out = AnnexBWriter(BufWriter::with_capacity(CHUNK, File::create(&pass.output)?));
    let parameter_sets = encoded.parameter_sets().to_vec();
    let mut decoded = 0;
    while let Some(block) = encoded.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let nals = with_parameter_sets(block.nals, decoded == 0, &parameter_sets);
        write_unit(&mut out, decoded, &nals, &no_metadata, Some(&patch))?;

        decoded += 1;
        progress.at(encoded.bytes_read());
    }

    out.finish()?;
    progress.at(encoded.len());

    Ok(of_the_encode(pass, encoded.take_warnings()))
}

/// `patch_gpu_stream` of an AV1 encode. Each unit takes the static HDR10
/// values of the pass's patch. The IVF header takes the picture's size
/// from the scratch file. Its rate is the rate of the frames' times
/// (`IvfRate`). A frame's time counts its steps from 0, as in the bake's
/// own IVF file. Returns the warning of an extraction whose frames leave
/// steps empty or lie at no steady frame rate, then those of the read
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
    let mut decoded = 0;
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
        ivf.temporal_unit(decoded, &unit)?;
        decoded += 1;
        progress.at(source.bytes_read());
    }

    let (_, timing) = ivf.finish()?;
    progress.at(encoded_len);
    let written = timing.warning(&pass.output).into_iter();

    Ok(written
        .chain(of_the_encode(pass, source.take_warnings()))
        .collect())
}

/// `warnings`, warnings of the read of the encode of `pass`, each naming
/// the encode as the job's other texts do
fn of_the_encode(pass: &GpuStreamPass, warnings: Vec<String>) -> Vec<String> {
    let named = |warning| format!("the encode of {}: {warning}", pass.name);

    warnings.into_iter().map(named).collect()
}
