use std::ffi::OsString;
use std::path::Path;

use crate::backends::blocking_command;

/// The extension a Vulkan GPU decodes HEVC with
const VULKAN_HEVC_DECODE: &str = "VK_KHR_video_decode_h265";

/// How a job names ffmpeg's own decoder
pub(crate) const SOFTWARE_DECODER: &str = "software";

/// A hardware API that ffmpeg decodes HEVC through
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// A GPU in the list ffmpeg's Vulkan makes
#[derive(Debug, Clone, PartialEq, Eq)]
struct VulkanGpu {
    /// The GPU's place in the list. ffmpeg opens the GPU by it
    index: usize,
    name: String,
    discrete: bool,
}

/// What ffmpeg's Vulkan said when it opened a GPU
#[derive(Debug, Clone, PartialEq, Eq)]
struct VulkanProbe {
    gpus: Vec<VulkanGpu>,
    /// The index of the GPU that ffmpeg's Vulkan opened
    opened: usize,
    /// Whether the opened GPU decodes HEVC
    decodes_hevc: bool,
}

/// The hardware API a decode runs through, and the GPU it runs on
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HardwareDecoder {
    api: HardwareApi,
    /// The GPU ffmpeg opens. `None` leaves the choice to the API
    device: Option<usize>,
    /// How a job names the decoder: `NVIDIA GeForce RTX 3090 (Vulkan)`,
    /// or the API alone when the API picks the GPU
    pub(crate) name: String,
}

impl HardwareDecoder {
    /// ffmpeg's arguments for the decoder. They go before `-i`
    pub(crate) fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["-hwaccel".into(), self.api.ffmpeg_name().into()];
        if let Some(device) = self.device {
            args.extend(["-hwaccel_device".into(), device.to_string().into()]);
        }

        args
    }

    /// How a job names ffmpeg's software decoder once this one failed to
    /// start
    pub(crate) fn fallback_name(&self) -> String {
        format!("{SOFTWARE_DECODER} ({} failed)", self.api.label())
    }
}

/// The hardware decoder of this platform for HEVC, or `None` for ffmpeg's
/// software decoder. ffmpeg runs from the path `ffmpeg`.
///
/// On Windows and Linux it is Vulkan. It runs on the GPU whose name holds
/// `gpu`. Without `gpu` it runs on the first discrete GPU, else on the
/// first GPU. Without a Vulkan GPU that decodes HEVC, it is Direct3D 11 on
/// Windows and VA-API on Linux. The API then picks the GPU. On macOS it is
/// VideoToolbox. Fails when `gpu` names no GPU Vulkan lists
pub(crate) fn hardware_decoder(
    ffmpeg: &Path,
    gpu: Option<&str>,
) -> Result<Option<HardwareDecoder>, String> {
    if cfg!(target_os = "macos") {
        return Ok(platform_decoder(ffmpeg, HardwareApi::VideoToolbox));
    }

    let listed = run_vulkan_probe(ffmpeg, None);
    if let Some(listed) = &listed {
        let chosen = chosen_gpu(&listed.gpus, gpu)?;
        let decodes_hevc = if chosen.index == listed.opened {
            listed.decodes_hevc
        } else {
            run_vulkan_probe(ffmpeg, Some(chosen.index)).is_some_and(|probe| probe.decodes_hevc)
        };

        if decodes_hevc {
            let api = HardwareApi::Vulkan;
            return Ok(Some(HardwareDecoder {
                api,
                device: Some(chosen.index),
                name: format!("{} ({})", chosen.name, api.label()),
            }));
        }
    } else if let Some(gpu) = gpu {
        return Err(format!(
            "no GPU is named {gpu:?}. ffmpeg's Vulkan lists none"
        ));
    }

    if cfg!(windows) {
        Ok(platform_decoder(ffmpeg, HardwareApi::D3d11va))
    } else if cfg!(target_os = "linux") {
        Ok(platform_decoder(ffmpeg, HardwareApi::Vaapi))
    } else {
        Ok(None)
    }
}

/// The decoder of `api`, which picks its own GPU. `None` when ffmpeg opens
/// no device of `api`
fn platform_decoder(ffmpeg: &Path, api: HardwareApi) -> Option<HardwareDecoder> {
    let opens = probe_log(ffmpeg, api.ffmpeg_name(), "error").is_some();

    opens.then(|| HardwareDecoder {
        api,
        device: None,
        name: api.label().to_owned(),
    })
}

/// The GPU whose name holds `wanted`, ignoring case. Without `wanted` it
/// is the first discrete GPU, else the first GPU
fn chosen_gpu<'a>(gpus: &'a [VulkanGpu], wanted: Option<&str>) -> Result<&'a VulkanGpu, String> {
    let Some(wanted) = wanted else {
        let default_gpu = gpus.iter().find(|gpu| gpu.discrete).or(gpus.first());
        return default_gpu.ok_or_else(|| "ffmpeg's Vulkan lists no GPU".to_owned());
    };

    let wanted_lowercase = wanted.to_lowercase();
    let named = |gpu: &&VulkanGpu| gpu.name.to_lowercase().contains(&wanted_lowercase);
    gpus.iter().find(named).ok_or_else(|| {
        let names: Vec<&str> = gpus.iter().map(|gpu| gpu.name.as_str()).collect();
        format!(
            "no GPU is named {wanted:?}. ffmpeg's Vulkan lists {}",
            names.join(", ")
        )
    })
}

/// Runs ffmpeg's Vulkan on the GPU at `index`. Without `index` Vulkan picks
/// the GPU. `None` when Vulkan opens no GPU
fn run_vulkan_probe(ffmpeg: &Path, index: Option<usize>) -> Option<VulkanProbe> {
    let device = index.map_or_else(|| "vulkan=gpu".to_owned(), |i| format!("vulkan=gpu:{i}"));
    let log = probe_log(ffmpeg, &device, "verbose")?;

    vulkan_probe_of_log(&log)
}

/// ffmpeg's log at `level` when it opens the device `device` and runs one
/// blank frame. `None` when the run fails
fn probe_log(ffmpeg: &Path, device: &str, level: &str) -> Option<String> {
    let probe = [
        "-nostdin",
        "-hide_banner",
        "-v",
        level,
        "-init_hw_device",
        device,
    ];
    let blank_frame = [
        "-f",
        "lavfi",
        "-i",
        "nullsrc=s=16x16",
        "-frames:v",
        "1",
        "-f",
        "null",
        "-",
    ];
    let output = blocking_command(ffmpeg)
        .args(probe)
        .args(blank_frame)
        .output()
        .ok()?;

    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stderr).into_owned())
}

/// What ffmpeg's verbose log of opening a Vulkan GPU says. `None` when the
/// log names no opened GPU
fn vulkan_probe_of_log(log: &str) -> Option<VulkanProbe> {
    // a line of the Vulkan context, without the context's tag
    let vulkan = log
        .lines()
        .filter_map(|line| line.strip_prefix("[Vulkan @ "))
        .filter_map(|line| Some(line.split_once("] ")?.1.trim()));
    let opened = vulkan.clone().find_map(|line| {
        let (index, _) = line.strip_prefix("Device ")?.split_once(" selected: ")?;
        index.parse().ok()
    })?;

    Some(VulkanProbe {
        gpus: vulkan.clone().filter_map(listed_gpu).collect(),
        opened,
        decodes_hevc: vulkan
            .clone()
            .any(|line| line.ends_with(VULKAN_HEVC_DECODE)),
    })
}

/// The GPU of a line of the GPU listing: `0: NVIDIA GeForce RTX 3090
/// (discrete) (0x2204)`
fn listed_gpu(line: &str) -> Option<VulkanGpu> {
    let (index, described) = line.split_once(": ")?;
    let (described, _) = described.rsplit_once(" (0x")?;
    let (name, kind) = described.rsplit_once(" (")?;

    Some(VulkanGpu {
        index: index.parse().ok()?,
        name: name.to_owned(),
        discrete: kind.strip_suffix(')')? == "discrete",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Vulkan lines of ffmpeg 8.1's log when it opens Vulkan's first
    /// GPU. The machine has an RTX 3090 and an integrated AMD GPU
    const OPENED: &str = "\
[Vulkan @ 00000288c4914700] GPU listing:
[Vulkan @ 00000288c4914700]     0: NVIDIA GeForce RTX 3090 (discrete) (0x2204)
[Vulkan @ 00000288c4914700]     1: AMD Radeon(TM) Graphics (integrated) (0x164e)
[Vulkan @ 00000288c4914700] Device 0 selected: NVIDIA GeForce RTX 3090 (discrete) (0x2204)
[Vulkan @ 00000288c4914700] Using device extension VK_KHR_video_queue
[Vulkan @ 00000288c4914700] Using device extension VK_KHR_video_decode_queue
[Vulkan @ 00000288c4914700] Using device extension VK_KHR_video_decode_h265
";

    fn gpu(index: usize, name: &str, discrete: bool) -> VulkanGpu {
        VulkanGpu {
            index,
            name: name.to_owned(),
            discrete,
        }
    }

    #[test]
    fn the_log_gives_the_gpus_the_one_opened_and_its_hevc_decode() {
        let probe = vulkan_probe_of_log(OPENED).unwrap();
        assert_eq!(
            probe.gpus,
            [
                gpu(0, "NVIDIA GeForce RTX 3090", true),
                gpu(1, "AMD Radeon(TM) Graphics", false),
            ]
        );
        assert_eq!((probe.opened, probe.decodes_hevc), (0, true));

        let without_hevc = OPENED.replace(VULKAN_HEVC_DECODE, "VK_KHR_video_decode_h264");
        assert!(!vulkan_probe_of_log(&without_hevc).unwrap().decodes_hevc);
        assert_eq!(vulkan_probe_of_log("[info] no Vulkan here"), None);
    }

    #[test]
    fn the_first_discrete_gpu_is_chosen_unless_one_is_named() {
        let integrated_first = [
            gpu(0, "AMD Radeon(TM) Graphics", false),
            gpu(1, "NVIDIA GeForce RTX 3090", true),
        ];
        assert_eq!(chosen_gpu(&integrated_first, None).unwrap().index, 1);
        assert_eq!(chosen_gpu(&integrated_first[..1], None).unwrap().index, 0);
        assert_eq!(
            chosen_gpu(&integrated_first, Some("radeon")).unwrap().index,
            0
        );

        let unknown = chosen_gpu(&integrated_first, Some("Arc")).unwrap_err();
        assert_eq!(
            unknown,
            "no GPU is named \"Arc\". ffmpeg's Vulkan lists AMD Radeon(TM) Graphics, NVIDIA GeForce RTX 3090"
        );
    }

    #[test]
    fn a_decoder_on_a_chosen_gpu_names_its_device() {
        let on_gpu = |device| HardwareDecoder {
            api: HardwareApi::Vulkan,
            device,
            name: "AMD Radeon(TM) Graphics (Vulkan)".to_owned(),
        };
        assert_eq!(
            on_gpu(Some(1)).args(),
            ["-hwaccel", "vulkan", "-hwaccel_device", "1"]
        );
        assert_eq!(on_gpu(None).args(), ["-hwaccel", "vulkan"]);
    }
}
