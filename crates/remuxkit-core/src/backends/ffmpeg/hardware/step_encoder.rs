use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::encode::{
    Candidate, VulkanEncode, candidate, encoder_fits_vendor, takes_platform_device, trial,
};
use super::platform_devices::{PlatformDevice, missing_device};
use super::{ListedGpu, NO_GPU_LISTED, Platform, chosen_gpu, list_gpus, read_gpu_probe};
use crate::backends::ffmpeg::video_encoder_args::device_args;
use crate::job::JobError;
use crate::spec::{CodecEncoder, VideoEncoder};

/// What encodes a step's picture, once the step has started
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepEncoder {
    /// The arguments ahead of the run's input that open the GPU. Empty for
    /// the CPU
    pub(crate) device_args: Vec<OsString>,
    /// How a job names the encoder: `NVIDIA GeForce RTX 3090 (NVENC)`,
    /// `CPU (x265)`, `VideoToolbox`
    pub(crate) name: String,
}

/// The device arguments and the job's name of `encoder`, for a step that
/// starts now. ffmpeg runs from the path `ffmpeg`. A CPU encoder opens no
/// device. A GPU encoder runs on the GPU `encode_gpus` names for it, else
/// on its default GPU. Fails with `JobError::EncodeGpu` when no GPU tried
/// can encode. A resolve that fails once `cancel` is set fails with
/// `JobError::Cancelled`
pub(crate) fn step_encoder(
    ffmpeg: &Path,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
    encoder: CodecEncoder,
    cancel: &AtomicBool,
) -> Result<StepEncoder, JobError> {
    let CodecEncoder { encoder, codec } = encoder;
    if !encoder.on_gpu() {
        let library = encoder.codec_encoder_name(codec);
        return Ok(StepEncoder {
            device_args: Vec::new(),
            name: format!("{} ({library})", encoder.label()),
        });
    }

    let wanted = encode_gpus.get(&encoder).map(String::as_str);
    match hardware_encoder(ffmpeg, encoder, wanted, cancel) {
        Ok(found) => Ok(found),
        Err(_) if cancel.load(Relaxed) => Err(JobError::Cancelled),
        Err(reason) => Err(JobError::EncodeGpu { reason }),
    }
}

/// The GPU that `encoder` encodes HEVC on, with the arguments that open
/// it. ffmpeg runs from the path `ffmpeg`. `wanted` names the GPU, as
/// `Tools::encode_gpus` holds it. It lists the GPUs as `list_gpus` does.
/// An encoder that takes a platform device also reads the device of each
/// listed GPU in the platform's own device space. Vulkan also reads the
/// encode probe of each GPU it tries. The trials run on the GPUs
/// `passing_gpu` picks. Fails with the reason of each GPU tried.
/// VideoToolbox runs one trial with no GPU, since it picks its own GPU.
/// `wanted` goes unread for VideoToolbox. Once `cancel` is set, a running
/// probe stops and counts as failed
fn hardware_encoder(
    ffmpeg: &Path,
    encoder: VideoEncoder,
    wanted: Option<&str>,
    cancel: &AtomicBool,
) -> Result<StepEncoder, String> {
    let platform = Platform::current();
    let label = encoder.label();
    if !platform.gpu_encoders().contains(&encoder) {
        return Err(format!(
            "remuxkit does not encode through {label} on this platform"
        ));
    }

    if encoder == VideoEncoder::VideoToolbox {
        trial(ffmpeg, encoder, &[], cancel)
            .map_err(|reason| format!("{label} does not encode HEVC here ({reason})"))?;
        return Ok(StepEncoder {
            device_args: Vec::new(),
            name: label.to_owned(),
        });
    }

    let listing = list_gpus(platform, ffmpeg, takes_platform_device(encoder), cancel);
    if listing.gpus.is_empty() {
        return Err(format!(
            "no GPU encodes HEVC through {label} here. {NO_GPU_LISTED}"
        ));
    }

    let vendor_ids: Vec<Option<u16>> = (listing.devices.iter())
        .map(|device| device.as_ref().and_then(PlatformDevice::vendor_id))
        .collect();
    let run_trial = |at: usize| {
        let gpu = &listing.gpus[at];
        let vulkan_encode = match &listing.vulkan {
            None => VulkanEncode::Unlisted,
            Some(vulkan) => VulkanEncode::Listed {
                encodes_hevc: encoder == VideoEncoder::Vulkan
                    && read_gpu_probe(ffmpeg, vulkan, gpu, cancel, |probe| probe.encodes_hevc)
                        .unwrap_or(false),
            },
        };
        let device = listing.devices[at].as_ref();
        let found = candidate(encoder, gpu, vulkan_encode, device);
        let Some(Candidate { init, .. }) = found else {
            return Err(match listing.vulkan {
                Some(_) => missing_device(platform).to_owned(),
                None => format!("{label} does not run on it"),
            });
        };

        let init = init?;
        trial(ffmpeg, encoder, &init, cancel)?;
        Ok(init)
    };
    let (gpu, init) = passing_gpu(&listing.gpus, &vendor_ids, encoder, wanted, run_trial)?;

    Ok(StepEncoder {
        device_args: device_args(encoder, &init),
        name: format!("{} ({label})", gpu.name),
    })
}

/// The GPU of `gpus` whose trial of `encoder` passes, with the
/// `-init_hw_device` arguments that open it. `run_trial` runs the trial on
/// the GPU at a place of `gpus`. `vendor_ids` holds each GPU's PCI vendor
/// id, where it is known.
///
/// The GPU named `wanted` is tried alone. When it fails, the other GPUs
/// are tried. The error then names the first of them that passes. Without
/// `wanted`, the GPUs are tried in turn until one passes. The GPUs of the
/// encoder's own vendor go first. Discrete GPUs go ahead of integrated
/// ones within each group. Fails with the reason of each GPU tried
fn passing_gpu<'a>(
    gpus: &'a [ListedGpu],
    vendor_ids: &[Option<u16>],
    encoder: VideoEncoder,
    wanted: Option<&str>,
    mut run_trial: impl FnMut(usize) -> Result<Vec<String>, String>,
) -> Result<(&'a ListedGpu, Vec<String>), String> {
    let label = encoder.label();
    let mut order: Vec<usize> = (0..gpus.len()).collect();
    order.sort_by_key(|&at| {
        let fits = encoder_fits_vendor(encoder, vendor_ids.get(at).copied().flatten());
        (!fits, !gpus[at].discrete)
    });

    if let Some(wanted) = wanted {
        let gpu = chosen_gpu(gpus, Some(wanted))?;
        let reason = match run_trial(gpu.index) {
            Ok(init) => return Ok((gpu, init)),
            Err(reason) => reason,
        };
        let passing_other = (order.into_iter())
            .filter(|&other| other != gpu.index)
            .find(|&other| run_trial(other).is_ok());
        let does =
            passing_other.map_or_else(String::new, |other| format!(". {} does", gpus[other].name));

        return Err(format!(
            "{} does not encode HEVC through {label} ({reason}){does}",
            gpu.name
        ));
    }

    let mut refused = Vec::new();
    for at in order {
        match run_trial(at) {
            Ok(init) => return Ok((&gpus[at], init)),
            Err(reason) => refused.push(format!("{}: {reason}", gpus[at].name)),
        }
    }

    Err(format!(
        "no GPU encodes HEVC through {label} here. {}",
        refused.join(". ")
    ))
}

#[cfg(test)]
mod tests {
    use super::super::encode::tests::amd_and_nvidia;
    use super::super::platform_devices::{AMD_VENDOR_ID, NVIDIA_VENDOR_ID};
    use super::*;
    use crate::spec::VideoCodec;

    /// The `-init_hw_device` arguments a passing trial gives the GPU at
    /// `at`, in these tests
    fn init_of(at: usize) -> Vec<String> {
        vec![format!("gpu {at}")]
    }

    /// The place of the GPU `passing_gpu` picks, with its arguments, or its
    /// error
    type Found = Result<(usize, Vec<String>), String>;

    /// The GPU `passing_gpu` picks for `encoder`, then the places of the
    /// GPUs it tried, in turn. The trial passes on the GPU at `passing`
    /// alone
    fn tried_in_turn(
        encoder: VideoEncoder,
        vendor_ids: &[Option<u16>],
        wanted: Option<&str>,
        passing: Option<usize>,
    ) -> (Found, Vec<usize>) {
        let gpus = amd_and_nvidia();
        let mut tried = Vec::new();
        let found = passing_gpu(&gpus, vendor_ids, encoder, wanted, |at| {
            tried.push(at);
            match Some(at) == passing {
                true => Ok(init_of(at)),
                false => Err(format!("refused on {at}")),
            }
        });

        (found.map(|(gpu, init)| (gpu.index, init)), tried)
    }

    #[test]
    fn a_step_tries_its_encoders_vendor_first_then_discrete_gpus() {
        let vendor_ids = [Some(AMD_VENDOR_ID), Some(NVIDIA_VENDOR_ID)];

        // AMF tries the AMD GPU first, and its pass ends the search
        assert_eq!(
            tried_in_turn(VideoEncoder::Amf, &vendor_ids, None, Some(0)),
            (Ok((0, init_of(0))), vec![0])
        );
        // Vulkan fits both, and the discrete GPU goes first
        assert_eq!(
            tried_in_turn(VideoEncoder::Vulkan, &vendor_ids, None, Some(0)),
            (Ok((0, init_of(0))), vec![1, 0])
        );
        // with no vendor known, NVENC fits none, and the discrete GPU goes
        // first
        let (refused, tried) = tried_in_turn(VideoEncoder::Nvenc, &[None, None], None, None);
        assert_eq!(tried, [1, 0]);
        assert_eq!(
            refused.unwrap_err(),
            "no GPU encodes HEVC through NVENC here. \
             NVIDIA GeForce RTX 3090: refused on 1. AMD Radeon(TM) Graphics: refused on 0"
        );
    }

    #[test]
    fn a_named_gpu_is_tried_alone_and_its_refusal_names_one_that_passes() {
        let vendor_ids = [Some(AMD_VENDOR_ID), Some(NVIDIA_VENDOR_ID)];
        let named = |wanted, passing| {
            tried_in_turn(VideoEncoder::Vulkan, &vendor_ids, Some(wanted), passing)
        };

        // Vulkan's order puts the RTX 3090 first. Named, the Radeon goes
        // alone
        assert_eq!(named("radeon", Some(0)), (Ok((0, init_of(0))), vec![0]));
        let (refused, tried) = named("RTX 3090", Some(0));
        assert_eq!(tried, [1, 0]);
        assert_eq!(
            refused.unwrap_err(),
            "NVIDIA GeForce RTX 3090 does not encode HEVC through Vulkan (refused on 1). \
             AMD Radeon(TM) Graphics does"
        );
        // without a GPU that passes, the refusal names none
        assert_eq!(
            named("RTX 3090", None).0.unwrap_err(),
            "NVIDIA GeForce RTX 3090 does not encode HEVC through Vulkan (refused on 1)"
        );
        let (unknown, tried) = named("Arc", Some(0));
        assert!(tried.is_empty());
        assert_eq!(
            unknown.unwrap_err(),
            "no GPU is named \"Arc\". \
             ffmpeg lists AMD Radeon(TM) Graphics, NVIDIA GeForce RTX 3090"
        );
    }

    #[test]
    fn a_cpu_encoder_opens_no_device_and_goes_by_its_library() {
        let cpu = |codec| {
            let encoder = CodecEncoder {
                encoder: VideoEncoder::Cpu,
                codec,
            };
            // no ffmpeg runs
            let ffmpeg = Path::new("no ffmpeg here");
            step_encoder(ffmpeg, &BTreeMap::new(), encoder, &AtomicBool::new(false)).unwrap()
        };

        let x265 = StepEncoder {
            device_args: Vec::new(),
            name: "CPU (x265)".to_owned(),
        };
        assert_eq!(cpu(VideoCodec::Hevc), x265);
        assert_eq!(cpu(VideoCodec::Av1).name, "CPU (SVT-AV1)");
    }

    #[test]
    fn a_gpu_encoder_that_finds_no_gpu_fails_the_job_unless_it_was_cancelled() {
        // VideoToolbox runs no GPU listing. Its trial fails without ffmpeg
        let (encoder, expected) = match Platform::current() {
            Platform::MacOs => (
                VideoEncoder::VideoToolbox,
                "VideoToolbox does not encode HEVC here (the trial did not finish)",
            ),
            Platform::Windows | Platform::Linux => (
                VideoEncoder::Nvenc,
                "no GPU encodes HEVC through NVENC here. ffmpeg lists no GPU",
            ),
        };
        let encoder = CodecEncoder {
            encoder,
            codec: VideoCodec::Hevc,
        };
        let ffmpeg = Path::new("no ffmpeg here");
        let resolved =
            |cancel| step_encoder(ffmpeg, &BTreeMap::new(), encoder, &AtomicBool::new(cancel));

        let reason = match resolved(false) {
            Err(JobError::EncodeGpu { reason }) => reason,
            other => panic!("got: {other:?}"),
        };
        assert_eq!(reason, expected);
        assert!(matches!(resolved(true), Err(JobError::Cancelled)));
    }
}
