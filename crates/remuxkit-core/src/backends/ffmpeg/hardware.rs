use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use crate::backends::blocking_command;
use crate::tools::{DecodeGpu, DecodeOn};

/// The extension a Vulkan GPU decodes HEVC with
const VULKAN_HEVC_DECODE: &str = "VK_KHR_video_decode_h265";

/// How a job names ffmpeg's own decoder
pub(crate) const SOFTWARE_DECODER: &str = "CPU";

/// How long a probe may run before it counts as failed. A hung driver
/// would otherwise hold the job
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// How often a probe's wait looks at the clock and the cancel flag
const PROBE_POLL: Duration = Duration::from_millis(20);

/// How the error line starts that ffmpeg prints when the decode's own
/// device fails to open. ffmpeg then stops
const DEVICE_SETUP_FAILED: &str = "Hardware device setup failed";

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
/// `DecodeOn::Cpu` gives `None` without a probe. On Windows and Linux the
/// hardware decoder is Vulkan. With `DecodeOn::Gpu(name)` it runs on the
/// GPU called `name`. Else it runs on the first GPU whose name holds
/// `name`. With `DecodeOn::Default` it runs on the first discrete GPU,
/// else on the first GPU. Without a Vulkan GPU that decodes HEVC, it is
/// Direct3D 11 on Windows and VA-API on Linux. The API then picks the
/// GPU. On macOS it is VideoToolbox, which ignores `name`. Fails when
/// `name` matches no GPU Vulkan lists, or a GPU whose Vulkan does not
/// decode HEVC. Once `cancel` is set, a running probe stops and counts as
/// failed
pub(crate) fn hardware_decoder(
    ffmpeg: &Path,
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

    let listed = run_vulkan_probe(ffmpeg, None, cancel);
    if let Some(listed) = &listed {
        let chosen = chosen_gpu(&listed.gpus, gpu)?;
        let decodes_hevc = vulkan_decodes_hevc(ffmpeg, listed, chosen, cancel);

        if !decodes_hevc && let Some(gpu) = gpu {
            return Err(format!(
                "the GPU named {gpu:?} decodes no HEVC through Vulkan"
            ));
        }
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

/// How a job names the decoder of this platform's own hardware API. `CPU`
/// on a platform without one
pub(crate) fn platform_decoder_name() -> &'static str {
    platform_api().map_or(SOFTWARE_DECODER, HardwareApi::label)
}

/// The GPUs whose Vulkan decodes HEVC, in the order ffmpeg's Vulkan lists
/// them. Empty on macOS, where VideoToolbox picks the GPU
pub(crate) fn vulkan_decode_gpus(ffmpeg: &Path, cancel: &AtomicBool) -> Vec<DecodeGpu> {
    if cfg!(target_os = "macos") {
        return Vec::new();
    }

    let Some(listed) = run_vulkan_probe(ffmpeg, None, cancel) else {
        return Vec::new();
    };

    let default_index = chosen_gpu(&listed.gpus, None).ok().map(|gpu| gpu.index);
    (listed.gpus.iter())
        .filter(|gpu| vulkan_decodes_hevc(ffmpeg, &listed, gpu, cancel))
        .map(|gpu| DecodeGpu {
            name: gpu.name.clone(),
            decodes_by_default: Some(gpu.index) == default_index,
        })
        .collect()
}

/// Whether the Vulkan of `gpu` decodes HEVC. `listed` is the probe whose
/// list holds `gpu`
fn vulkan_decodes_hevc(
    ffmpeg: &Path,
    listed: &VulkanProbe,
    gpu: &VulkanGpu,
    cancel: &AtomicBool,
) -> bool {
    if gpu.index == listed.opened {
        return listed.decodes_hevc;
    }

    let probe = run_vulkan_probe(ffmpeg, Some(gpu.index), cancel);
    probe.is_some_and(|probe| probe.decodes_hevc)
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
/// device of it
fn platform_decoder(ffmpeg: &Path, cancel: &AtomicBool) -> Option<HardwareDecoder> {
    let api = platform_api()?;
    let opens = probe_log(ffmpeg, api.ffmpeg_name(), "error", cancel).is_some();

    opens.then(|| HardwareDecoder {
        api,
        device: None,
        name: api.label().to_owned(),
    })
}

/// The GPU named `wanted`, ignoring case. Else it is the first GPU whose
/// name holds `wanted`. Without `wanted` it is the first discrete GPU,
/// else the first GPU
fn chosen_gpu<'a>(gpus: &'a [VulkanGpu], wanted: Option<&str>) -> Result<&'a VulkanGpu, String> {
    let Some(wanted) = wanted else {
        let default_gpu = gpus.iter().find(|gpu| gpu.discrete).or(gpus.first());
        return default_gpu.ok_or_else(|| "ffmpeg's Vulkan lists no GPU".to_owned());
    };

    let wanted_lowercase = wanted.to_lowercase();
    let named = |gpu: &&VulkanGpu| gpu.name.to_lowercase() == wanted_lowercase;
    let holds = |gpu: &&VulkanGpu| gpu.name.to_lowercase().contains(&wanted_lowercase);
    let found = gpus.iter().find(named).or_else(|| gpus.iter().find(holds));
    found.ok_or_else(|| {
        let names: Vec<&str> = gpus.iter().map(|gpu| gpu.name.as_str()).collect();
        format!(
            "no GPU is named {wanted:?}. ffmpeg's Vulkan lists {}",
            names.join(", ")
        )
    })
}

/// Runs ffmpeg's Vulkan on the GPU at `index`. Without `index` Vulkan picks
/// the GPU. `None` when Vulkan opens no GPU
fn run_vulkan_probe(
    ffmpeg: &Path,
    index: Option<usize>,
    cancel: &AtomicBool,
) -> Option<VulkanProbe> {
    let device = index.map_or_else(|| "vulkan=gpu".to_owned(), |i| format!("vulkan=gpu:{i}"));
    let log = probe_log(ffmpeg, &device, "verbose", cancel)?;

    vulkan_probe_of_log(&log)
}

/// ffmpeg's log at `level` when it opens the device `device` and runs one
/// blank frame. `None` when the run fails, outlasts `PROBE_TIMEOUT` or is
/// cancelled
fn probe_log(ffmpeg: &Path, device: &str, level: &str, cancel: &AtomicBool) -> Option<String> {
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
    let mut child = blocking_command(ffmpeg)
        .args(probe)
        .args(blank_frame)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // read on a thread, so a full pipe cannot stall ffmpeg
    let mut stderr = child.stderr.take()?;
    let reader = thread::spawn(move || {
        let mut log = Vec::new();
        stderr.read_to_end(&mut log).map(|_| log)
    });

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break Some(status);
        }
        if cancel.load(Relaxed) || started.elapsed() > PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(PROBE_POLL);
    };
    let log = reader.join().ok()?.ok()?;

    status?
        .success()
        .then(|| String::from_utf8_lossy(&log).into_owned())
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
    fn a_decode_on_the_cpu_needs_no_ffmpeg() {
        let missing = Path::new("no-such-ffmpeg");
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

        // the first name holds the second
        let twins = [gpu(0, "GPU X1 Pro", true), gpu(1, "GPU X1", true)];
        assert_eq!(chosen_gpu(&twins, Some("GPU X1")).unwrap().index, 1);
        assert_eq!(chosen_gpu(&twins, Some("x1")).unwrap().index, 0);

        let unknown = chosen_gpu(&integrated_first, Some("Arc")).unwrap_err();
        assert_eq!(
            unknown,
            "no GPU is named \"Arc\". ffmpeg's Vulkan lists AMD Radeon(TM) Graphics, NVIDIA GeForce RTX 3090"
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
