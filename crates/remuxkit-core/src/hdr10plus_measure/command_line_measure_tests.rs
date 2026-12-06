use std::sync::atomic::AtomicBool;

use super::{FrameMeasurement, Measurement, MeasuringGpu, write_measured_scenes};
use crate::backends::ffmpeg::{HardwareDecoder, HardwareDecoding, measured_leading_frames_warning};
use crate::dovi::Failure;
use crate::raw_frames::{self, DecodeFailure, DecodedWork};
use crate::tools::ToolProgram;

/// Measures the HDR10+ of `measurement`'s track and writes it as a JSON,
/// with frames that ffmpeg's command line decodes. A measuring child's
/// measurement must match it. `hardware` decodes the track when it is set.
/// `gpu` measures it when it is set, else the CPU does. `progress` receives
/// the share of the source read. Once `cancel` is set, the decode stops.
///
/// The JSON has an entry for each frame of the source. The decode leaves
/// out the RASL pictures of a CRA that starts the stream. Their entries
/// come first and take the first scene's values
pub(crate) fn measure_on_command_line(
    measurement: &Measurement,
    ffmpeg: &ToolProgram,
    hardware: Option<&HardwareDecoder>,
    gpu: Option<&MeasuringGpu>,
    progress: &(dyn Fn(f32) + Sync),
    cancel: &AtomicBool,
) -> Result<DecodedWork, DecodeFailure> {
    let name = &measurement.name;
    let track = measurement.decoded_track();
    let mut measuring = FrameMeasurement::new(name, measurement.picture, gpu);
    // no job names the decoder here
    let hardware = hardware.map(|decoder| HardwareDecoding {
        decoder,
        fell_back: &|| {},
    });
    let decoded = raw_frames::decode(
        ffmpeg,
        &track,
        &measurement.filters,
        hardware,
        cancel,
        progress,
        &mut |size, frame| measuring.add_packed_frame(size, frame),
    )?;
    let measured = measuring.finish().map_err(Failure::from)?;
    write_measured_scenes(name, &measurement.files, measured.scenes, decoded.leading)?;
    let gpu_fallback = measured.gpu_fallback;

    let leading =
        (decoded.leading > 0).then(|| measured_leading_frames_warning(name, decoded.leading));
    let warnings = (decoded.concealed.into_iter())
        .chain(gpu_fallback)
        .chain(leading)
        .chain(decoded.read_warnings)
        .collect();

    Ok(DecodedWork {
        warnings,
        software_fallback: decoded.software_fallback,
    })
}
