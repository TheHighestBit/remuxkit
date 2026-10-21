use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use remuxkit_ffmpeg::decode;

use super::platform_devices::{missing_libva_reason, render_node_paths};
use super::{ListedGpu, VulkanProbe, chosen_gpu, probe_log, read_gpu_probe, run_vulkan_probe};
use crate::job::JobError;
use crate::tools::{DecodeGpu, DecodeOn, ToolProgram};

/// How a job names ffmpeg's own decoder
pub(crate) const SOFTWARE_DECODER: &str = "CPU";

/// Why VA-API does not decode on a Linux machine without a render node
const NO_RENDER_NODE: &str = "/dev/dri has no render node";

/// How the error line starts that ffmpeg prints when the decode's own
/// device fails to open. ffmpeg then stops
const DEVICE_SETUP_FAILED: &str = "Hardware device setup failed";

/// A hardware API that ffmpeg decodes HEVC through
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum HardwareApi {
    Vulkan,
    D3d11va,
    Vaapi,
    VideoToolbox,
}

impl HardwareApi {
    /// ffmpeg's name of the API, for `-hwaccel` and `-init_hw_device`
    fn ffmpeg_name(self) -> &'static str {
        match self {
            HardwareApi::Vulkan => "vulkan",
            HardwareApi::D3d11va => "d3d11va",
            HardwareApi::Vaapi => "vaapi",
            HardwareApi::VideoToolbox => "videotoolbox",
        }
    }

    /// How a job names the API
    fn label(self) -> &'static str {
        match self {
            HardwareApi::Vulkan => "Vulkan",
            HardwareApi::D3d11va => "Direct3D 11",
            HardwareApi::Vaapi => "VA-API",
            HardwareApi::VideoToolbox => "VideoToolbox",
        }
    }
}

/// The hardware API a decode runs through, and the GPU it runs on
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HardwareDecoder {
    api: HardwareApi,
    /// The GPU ffmpeg opens. `None` leaves the choice to the API
    gpu: Option<DecodingGpu>,
    /// How a job names the decoder: `NVIDIA GeForce RTX 3090 (Vulkan)`,
    /// or the API alone when the API picks the GPU
    pub(crate) name: String,
}

/// A GPU of ffmpeg's Vulkan listing that a decode runs on
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DecodingGpu {
    /// The GPU's number in ffmpeg's Vulkan listing
    index: usize,
    pub(crate) identity: GpuIdentity,
}

/// A GPU of ffmpeg's Vulkan listing, as another listing of the same GPUs
/// finds it again. Names and their order are no key: wgpu hides some of the
/// GPUs that ffmpeg lists
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct GpuIdentity {
    /// The PCI device id. `None` where the listing gives none
    pub(crate) device_id: Option<u16>,
    /// How many GPUs before it in the listing have its device id
    pub(crate) twins_before: usize,
}

impl DecodingGpu {
    /// `gpu` of the Vulkan listing `gpus`
    fn of(gpu: &ListedGpu, gpus: &[ListedGpu]) -> DecodingGpu {
        let twins_before = (gpus.iter())
            .take_while(|listed| listed.index != gpu.index)
            .filter(|listed| listed.device_id == gpu.device_id)
            .count();

        DecodingGpu {
            index: gpu.index,
            identity: GpuIdentity {
                device_id: gpu.device_id,
                twins_before,
            },
        }
    }
}

impl HardwareDecoder {
    /// ffmpeg's arguments for the decoder. They go before `-i`
    pub(crate) fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["-hwaccel".into(), self.api.ffmpeg_name().into()];
        if let Some(gpu) = &self.gpu {
            args.extend(["-hwaccel_device".into(), gpu.index.to_string().into()]);
        }

        args
    }

    /// The GPU of ffmpeg's Vulkan listing that the decode runs on. `None`
    /// when the API picks the GPU
    pub(crate) fn gpu(&self) -> Option<&DecodingGpu> {
        self.gpu.as_ref()
    }

    /// How a job names ffmpeg's software decoder once this one failed to
    /// start
    pub(crate) fn fallback_name(&self) -> String {
        format!("{SOFTWARE_DECODER} ({} failed)", self.api.label())
    }

    /// The warning for the track `name` once ffmpeg's software decoder took
    /// over from this one: `video #0: NVIDIA GeForce RTX 3090 (Vulkan)
    /// failed decoding it, so the CPU decoded it`
    pub(crate) fn fallback_warning(&self, name: &str) -> String {
        format!(
            "{name}: {} failed decoding it, so the CPU decoded it",
            self.name
        )
    }

    /// A Vulkan decoder that the API places, for tests that need a decoder
    /// but never open it
    #[cfg(test)]
    pub(crate) fn unopened_vulkan() -> HardwareDecoder {
        HardwareDecoder {
            api: HardwareApi::Vulkan,
            gpu: None,
            name: "a GPU (Vulkan)".to_owned(),
        }
    }

    /// The decoder as the decoding shim opens it
    pub(crate) fn shim_device(&self) -> decode::HardwareDevice {
        let api = match self.api {
            HardwareApi::Vulkan => decode::HardwareApi::Vulkan,
            HardwareApi::D3d11va => decode::HardwareApi::D3d11va,
            HardwareApi::Vaapi => decode::HardwareApi::Vaapi,
            HardwareApi::VideoToolbox => decode::HardwareApi::VideoToolbox,
        };

        decode::HardwareDevice {
            api,
            device: self.gpu.as_ref().map(|gpu| gpu.index.to_string()),
        }
    }
}

/// How a job names a decode through Vulkan on the GPU called `gpu`:
/// `NVIDIA GeForce RTX 3090 (Vulkan)`
pub(crate) fn vulkan_decoder_name(gpu: &str) -> String {
    format!("{gpu} ({})", HardwareApi::Vulkan.label())
}

/// `name` as a GPU's name is matched: in lower case, and without the
/// ` (Vulkan)` that `vulkan_decoder_name` adds
pub(crate) fn wanted_gpu_name(name: &str) -> String {
    let lowercase = name.to_lowercase();
    let api = format!(" ({})", HardwareApi::Vulkan.label()).to_lowercase();

    match lowercase.strip_suffix(&api) {
        Some(bare) => bare.to_owned(),
        None => lowercase,
    }
}

/// What decodes an encode step's picture, once the step has started
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepDecoder {
    /// The arguments ahead of the run's input that pick the decoder. Empty
    /// for the CPU
    pub(crate) args: Vec<OsString>,
    /// How a job names the decoder: `NVIDIA GeForce RTX 3090 (Vulkan)`,
    /// `CPU`
    pub(crate) name: String,
    /// The hardware decoder that `args` pick. `None` for the CPU
    pub(crate) hardware: Option<HardwareDecoder>,
}

/// The hardware decoder a work's decodes run on, and what hears that
/// ffmpeg left it for its software decoder
#[derive(Clone, Copy)]
pub(crate) struct HardwareDecoding<'a> {
    pub(crate) decoder: &'a HardwareDecoder,
    /// Called once the work learns that ffmpeg left the decoder. It may be
    /// called from any of the work's threads, and more than once
    pub(crate) fell_back: &'a (dyn Fn() + Sync),
}

/// The decoder that `hardware_decoder` picks by `decode_on`, for a step
/// that starts now. The CPU decodes when it picks none. Fails with
/// `JobError::DecodeGpu` when `decode_on` names a GPU that cannot decode. A
/// resolve that fails once `cancel` is set fails with `JobError::Cancelled`
pub(crate) fn step_decoder(
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    cancel: &AtomicBool,
) -> Result<StepDecoder, JobError> {
    match hardware_decoder(ffmpeg, decode_on, cancel) {
        Ok(Some(hardware)) => Ok(StepDecoder {
            args: hardware.args(),
            name: hardware.name.clone(),
            hardware: Some(hardware),
        }),
        Ok(None) => Ok(StepDecoder {
            args: Vec::new(),
            name: SOFTWARE_DECODER.to_owned(),
            hardware: None,
        }),
        Err(_) if cancel.load(Relaxed) => Err(JobError::Cancelled),
        Err(reason) => Err(JobError::DecodeGpu { reason }),
    }
}

/// The hardware decoder of this platform for HEVC, or `None` for ffmpeg's
/// software decoder.
///
/// `DecodeOn::Cpu` gives `None` without a probe. On Windows and Linux the
/// hardware decoder is Vulkan. With `DecodeOn::Gpu(name)` it runs on the
/// GPU called `name`. Else it runs on the GPU whose name holds `name`.
/// When several names hold it, they must be twins, and the first is
/// picked. With `DecodeOn::Default` it runs on the first discrete GPU,
/// else on the first GPU. Without a Vulkan GPU that decodes HEVC, it is
/// Direct3D 11 on Windows and VA-API on Linux. The API then picks the
/// GPU. On macOS it is VideoToolbox, which ignores `name`. Fails when
/// `name` matches no GPU Vulkan lists, or a GPU whose Vulkan does not
/// decode HEVC, or the names of GPUs that are not twins. Once `cancel` is
/// set, a running probe stops and counts as failed
pub(crate) fn hardware_decoder(
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    cancel: &AtomicBool,
) -> Result<Option<HardwareDecoder>, String> {
    let gpu = match decode_on {
        DecodeOn::Cpu => return Ok(None),
        DecodeOn::Default => None,
        DecodeOn::Gpu(name) => Some(name.as_str()),
    };
    if cfg!(target_os = "macos") {
        return Ok(platform_decoder(ffmpeg, cancel));
    }

    // a listing of software devices alone counts as no listing
    let listed = run_vulkan_probe(ffmpeg, None, cancel).filter(|listed| !listed.gpus.is_empty());
    if let Some(listed) = &listed {
        let chosen = chosen_gpu(&listed.gpus, gpu)?;
        let decodes_hevc = vulkan_decodes_hevc(ffmpeg, listed, chosen, cancel);

        if !decodes_hevc && let Some(gpu) = gpu {
            return Err(format!(
                "the GPU named {gpu:?} decodes no HEVC through Vulkan"
            ));
        }
        if decodes_hevc {
            return Ok(Some(HardwareDecoder {
                api: HardwareApi::Vulkan,
                gpu: Some(DecodingGpu::of(chosen, &listed.gpus)),
                name: vulkan_decoder_name(&chosen.name),
            }));
        }
    } else if let Some(gpu) = gpu {
        return Err(format!(
            "no GPU is named {gpu:?}. ffmpeg's Vulkan lists none"
        ));
    }

    Ok(platform_decoder(ffmpeg, cancel))
}

/// The hardware API of this platform that picks the GPU itself. `None` on
/// a platform without one
fn platform_api() -> Option<HardwareApi> {
    if cfg!(target_os = "macos") {
        Some(HardwareApi::VideoToolbox)
    } else if cfg!(windows) {
        Some(HardwareApi::D3d11va)
    } else if cfg!(target_os = "linux") {
        Some(HardwareApi::Vaapi)
    } else {
        None
    }
}

/// Why the decoder of this platform's own hardware API does not decode
/// here. `None` when no reason is known. Installing libva does not help a
/// machine without a render node, so that reason comes first
// TODO: a VA-API driver that does not open while libva loads
pub(super) fn platform_decoder_refusal() -> Option<&'static str> {
    if platform_api() != Some(HardwareApi::Vaapi) {
        return None;
    }
    if render_node_paths().is_empty() {
        return Some(NO_RENDER_NODE);
    }

    missing_libva_reason()
}

/// How a job names the decoder of this platform's own hardware API. `CPU`
/// on a platform without one
pub(crate) fn platform_decoder_name() -> &'static str {
    platform_api().map_or(SOFTWARE_DECODER, HardwareApi::label)
}

/// The GPUs of `gpus` for which `decodes_hevc` holds. The default GPU of
/// the listing decodes by default
pub(super) fn decode_gpus(
    gpus: &[ListedGpu],
    decodes_hevc: impl Fn(&ListedGpu) -> bool,
) -> Vec<DecodeGpu> {
    let default_index = chosen_gpu(gpus, None).ok().map(|gpu| gpu.index);

    (gpus.iter())
        .filter(|gpu| decodes_hevc(gpu))
        .map(|gpu| DecodeGpu {
            name: gpu.name.clone(),
            decodes_by_default: Some(gpu.index) == default_index,
        })
        .collect()
}

/// Whether the Vulkan of `gpu` decodes HEVC. `listed` is the probe whose
/// list holds `gpu`
fn vulkan_decodes_hevc(
    ffmpeg: &ToolProgram,
    listed: &VulkanProbe,
    gpu: &ListedGpu,
    cancel: &AtomicBool,
) -> bool {
    read_gpu_probe(ffmpeg, listed, gpu, cancel, |probe| probe.decodes_hevc).unwrap_or(false)
}

/// Whether ffmpeg's `errors` say that the decode's own device failed to
/// open, though its probe opened
pub(crate) fn device_setup_failed(errors: &[String]) -> bool {
    errors
        .iter()
        .any(|error| error.contains(DEVICE_SETUP_FAILED))
}

/// The decoder of this platform's own hardware API. The API picks the
/// GPU. `None` on a platform without such an API, or when ffmpeg opens no
/// device of it. It is `None` without a probe when
/// `platform_decoder_refusal` gives a reason
fn platform_decoder(ffmpeg: &ToolProgram, cancel: &AtomicBool) -> Option<HardwareDecoder> {
    let api = platform_api()?;
    if platform_decoder_refusal().is_some() {
        return None;
    }

    let opens = probe_log(ffmpeg, api.ffmpeg_name(), "error", cancel).is_some();

    opens.then(|| HardwareDecoder {
        api,
        gpu: None,
        name: api.label().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::gpu;
    use super::*;

    #[test]
    fn a_decode_on_the_cpu_needs_no_ffmpeg() {
        let missing = &ToolProgram::External("no-such-ffmpeg".into());
        let not_cancelled = AtomicBool::new(false);
        assert_eq!(
            hardware_decoder(missing, &DecodeOn::Cpu, &not_cancelled),
            Ok(None)
        );

        // a GPU by name needs ffmpeg's Vulkan to list it. VideoToolbox
        // takes no name
        if !cfg!(target_os = "macos") {
            let named = DecodeOn::Gpu("RTX".to_owned());
            assert!(hardware_decoder(missing, &named, &not_cancelled).is_err());
        }
    }

    #[test]
    fn a_step_decodes_on_the_cpu_with_no_ffmpeg_run() {
        let missing = &ToolProgram::External("no-such-ffmpeg".into());
        let not_cancelled = AtomicBool::new(false);
        let cpu = step_decoder(missing, &DecodeOn::Cpu, &not_cancelled).unwrap();
        let expected = StepDecoder {
            args: Vec::new(),
            name: SOFTWARE_DECODER.to_owned(),
            hardware: None,
        };
        assert_eq!(cpu, expected);
    }

    #[test]
    fn a_step_refuses_a_gpu_no_listing_names_unless_it_was_cancelled() {
        // VideoToolbox takes no GPU's name
        if cfg!(target_os = "macos") {
            return;
        }

        let missing = &ToolProgram::External("no-such-ffmpeg".into());
        let named = DecodeOn::Gpu("RTX".to_owned());
        let resolved = |cancel| step_decoder(missing, &named, &AtomicBool::new(cancel));
        let refused = resolved(false);
        assert!(
            matches!(refused, Err(JobError::DecodeGpu { .. })),
            "{refused:?}"
        );
        let cancelled = resolved(true);
        assert!(
            matches!(cancelled, Err(JobError::Cancelled)),
            "{cancelled:?}"
        );
    }

    #[test]
    fn a_device_that_fails_at_the_decode_is_told_by_its_error_line() {
        let failed = [
            "[vist#0:0/hevc] [dec:hevc] Hardware device setup failed for decoder: No such device"
                .to_owned(),
        ];
        assert!(device_setup_failed(&failed));
        assert!(!device_setup_failed(&[
            "[hevc] Could not find ref with POC 12".to_owned()
        ]));
    }

    #[test]
    fn a_decoder_on_a_chosen_gpu_names_its_device() {
        let gpus = [gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204)];
        let on_gpu = |gpu| HardwareDecoder {
            api: HardwareApi::Vulkan,
            gpu,
            name: "NVIDIA GeForce RTX 3090 (Vulkan)".to_owned(),
        };
        assert_eq!(
            on_gpu(Some(DecodingGpu::of(&gpus[0], &gpus))).args(),
            ["-hwaccel", "vulkan", "-hwaccel_device", "0"]
        );
        assert_eq!(on_gpu(None).args(), ["-hwaccel", "vulkan"]);
    }

    #[test]
    fn a_decoding_gpu_counts_the_twins_before_it() {
        let gpus = [
            gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204),
            gpu(1, "AMD Radeon(TM) Graphics", false, 0x164e),
            gpu(2, "NVIDIA GeForce RTX 3090 #2", true, 0x2204),
        ];
        let twins_before = |at: usize| DecodingGpu::of(&gpus[at], &gpus).identity.twins_before;

        assert_eq!([0, 1, 2].map(twins_before), [0, 0, 1]);
    }
}
