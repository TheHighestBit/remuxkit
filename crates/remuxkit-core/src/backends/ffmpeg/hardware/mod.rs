mod decode;
mod encode;
mod platform_devices;
mod step_encoder;

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) use decode::{
    HardwareDecoder, SOFTWARE_DECODER, device_setup_failed, hardware_decoder,
    platform_decoder_name, step_decoder, vulkan_decode_gpus,
};
pub(crate) use encode::survey_devices;
pub(crate) use step_encoder::step_encoder;

use crate::backends::blocking_command;
use crate::spec::VideoEncoder;
use platform_devices::{PlatformDevice, platform_devices, platform_gpus};

/// Why a GPU pick fails on a machine where ffmpeg finds no GPU
const NO_GPU_LISTED: &str = "ffmpeg lists no GPU";

/// The extension a Vulkan GPU decodes HEVC with
const VULKAN_HEVC_DECODE: &str = "VK_KHR_video_decode_h265";

/// The extensions ffmpeg's Vulkan encodes HEVC with. It needs all three
const VULKAN_HEVC_ENCODE: [&str; 3] = [
    "VK_KHR_video_encode_queue",
    "VK_KHR_video_encode_h265",
    "VK_KHR_video_maintenance1",
];

/// How ffmpeg's Vulkan ends the log line of the queue family it encodes on
const ENCODE_QUEUE: &str = " for encode";

/// How long a probe may run before it counts as failed. A hung driver
/// would otherwise hold the job
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// How often a probe's wait looks at the clock and the cancel flag
const PROBE_POLL: Duration = Duration::from_millis(20);

/// A platform whose GPUs the survey tries. Each has its own encoders
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Platform {
    Windows,
    Linux,
    MacOs,
}

impl Platform {
    pub(super) fn current() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Linux
        }
    }

    /// The GPU encoders remuxkit runs on the platform. The survey tries
    /// them in this order
    pub(super) fn gpu_encoders(self) -> &'static [VideoEncoder] {
        match self {
            Platform::Windows => &[
                VideoEncoder::Nvenc,
                VideoEncoder::Qsv,
                VideoEncoder::Amf,
                VideoEncoder::Vulkan,
            ],
            Platform::Linux => &[
                VideoEncoder::Nvenc,
                VideoEncoder::Qsv,
                VideoEncoder::Vulkan,
                VideoEncoder::Vaapi,
            ],
            Platform::MacOs => &[VideoEncoder::VideoToolbox],
        }
    }
}

/// A GPU of ffmpeg's Vulkan listing. When ffmpeg's Vulkan lists no GPU,
/// it is a GPU of the platform's own device space
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListedGpu {
    /// The GPU's place in its list. ffmpeg's Vulkan opens a GPU of the
    /// Vulkan listing by this place
    index: usize,
    /// From its second time in the list, a repeated name ends in `#2`,
    /// `#3` and so on
    name: String,
    /// `false` for a GPU of the platform's own device space, whose log does
    /// not say
    discrete: bool,
    /// The PCI device id, such as `0x2204`. `None` where the device space
    /// gives none
    device_id: Option<u16>,
}

/// This machine's GPUs, each with its device in the platform's own device
/// space where the listing read one
#[derive(Debug, Clone, PartialEq, Eq)]
struct GpuListing {
    /// The probe of ffmpeg's Vulkan. `None` when it lists no GPU
    vulkan: Option<VulkanProbe>,
    gpus: Vec<ListedGpu>,
    /// Each GPU's device, where it has one
    devices: Vec<Option<PlatformDevice>>,
}

/// What ffmpeg's Vulkan said when it opened a GPU
#[derive(Debug, Clone, PartialEq, Eq)]
struct VulkanProbe {
    gpus: Vec<ListedGpu>,
    /// The index of the GPU that ffmpeg's Vulkan opened
    opened: usize,
    /// Whether the opened GPU decodes HEVC
    decodes_hevc: bool,
    /// Whether the opened GPU has what ffmpeg's Vulkan encodes HEVC with
    encodes_hevc: bool,
}

/// How an ffmpeg run of a probe ended
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeRun {
    /// Whether ffmpeg exited with 0
    succeeded: bool,
    log: String,
}

/// This machine's GPUs, from ffmpeg's Vulkan listing. With `with_devices`
/// each also gets its device in `platform`'s own device space. When
/// ffmpeg's Vulkan lists no GPU, the GPUs come from the platform's own
/// device space, each with its device. ffmpeg runs from the path `ffmpeg`.
/// Once `cancel` is set, a running probe stops and counts as failed
fn list_gpus(
    platform: Platform,
    ffmpeg: &Path,
    with_devices: bool,
    cancel: &AtomicBool,
) -> GpuListing {
    let Some(vulkan) = run_vulkan_probe(ffmpeg, None, cancel) else {
        let (gpus, devices) = (platform_gpus(platform, ffmpeg, cancel).into_iter())
            .map(|(gpu, device)| (gpu, Some(device)))
            .unzip();
        return GpuListing {
            vulkan: None,
            gpus,
            devices,
        };
    };

    let devices = match with_devices {
        true => platform_devices(platform, ffmpeg, &vulkan.gpus, cancel),
        false => vec![None; vulkan.gpus.len()],
    };

    GpuListing {
        gpus: vulkan.gpus.clone(),
        devices,
        vulkan: Some(vulkan),
    }
}

/// The GPU named `wanted`, ignoring case. Else it is the first GPU whose
/// name holds `wanted`. Without `wanted` it is the first discrete GPU,
/// else the first GPU
fn chosen_gpu<'a>(gpus: &'a [ListedGpu], wanted: Option<&str>) -> Result<&'a ListedGpu, String> {
    let Some(wanted) = wanted else {
        return default_gpu(gpus.iter()).ok_or_else(|| NO_GPU_LISTED.to_owned());
    };

    let wanted_lowercase = wanted.to_lowercase();
    let named = |gpu: &&ListedGpu| gpu.name.to_lowercase() == wanted_lowercase;
    let holds = |gpu: &&ListedGpu| gpu.name.to_lowercase().contains(&wanted_lowercase);
    let found = gpus.iter().find(named).or_else(|| gpus.iter().find(holds));
    found.ok_or_else(|| {
        let names: Vec<&str> = gpus.iter().map(|gpu| gpu.name.as_str()).collect();
        format!(
            "no GPU is named {wanted:?}. ffmpeg lists {}",
            names.join(", ")
        )
    })
}

/// The place in `names` of the first name that picks no GPU of
/// `list_gpus`, with the reason. A name picks a GPU as `chosen_gpu` does.
/// It runs one listing for every name. ffmpeg runs from the path `ffmpeg`.
/// Once `cancel` is set, the listing stops and counts as failed
pub(crate) fn unlisted_gpu(
    ffmpeg: &Path,
    names: &[&str],
    cancel: &AtomicBool,
) -> Option<(usize, String)> {
    if names.is_empty() {
        return None;
    }

    let listing = list_gpus(Platform::current(), ffmpeg, false, cancel);
    if listing.gpus.is_empty() {
        return Some((0, NO_GPU_LISTED.to_owned()));
    }

    (names.iter().enumerate()).find_map(|(at, name)| {
        let chosen = chosen_gpu(&listing.gpus, Some(name));
        chosen.err().map(|reason| (at, reason))
    })
}

/// The first discrete GPU of `gpus`, else the first GPU. `None` when
/// `gpus` is empty
fn default_gpu<'a>(mut gpus: impl Iterator<Item = &'a ListedGpu> + Clone) -> Option<&'a ListedGpu> {
    gpus.clone()
        .find(|gpu| gpu.discrete)
        .or_else(|| gpus.next())
}

/// What `read` takes from the Vulkan probe of `gpu`. `listed` is the probe
/// whose list holds `gpu`. The GPU it opened needs no run of its own.
/// `None` when Vulkan opens no GPU
fn read_gpu_probe<T>(
    ffmpeg: &Path,
    listed: &VulkanProbe,
    gpu: &ListedGpu,
    cancel: &AtomicBool,
    read: impl FnOnce(&VulkanProbe) -> T,
) -> Option<T> {
    if gpu.index == listed.opened {
        return Some(read(listed));
    }

    run_vulkan_probe(ffmpeg, Some(gpu.index), cancel).map(|probe| read(&probe))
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
    let run = run_probe(ffmpeg, &blank_frame_args(&[device], level), cancel)?;

    run.succeeded.then_some(run.log)
}

/// The arguments of a run at `level` that opens the devices `devices`, in
/// turn, and runs one blank frame
fn blank_frame_args(devices: &[&str], level: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", level].map(OsString::from).into();
    for device in devices {
        args.extend(["-init_hw_device", device].map(OsString::from));
    }

    let input = ["-f", "lavfi", "-i", "nullsrc=s=16x16", "-frames:v", "1"];
    args.extend(input.map(OsString::from));
    args.extend(["-f", "null", "-"].map(OsString::from));

    args
}

/// Runs ffmpeg with `args` after `-nostdin -hide_banner`, and reads its
/// log. `None` when ffmpeg cannot start, outlasts `PROBE_TIMEOUT` or is
/// cancelled
fn run_probe(ffmpeg: &Path, args: &[OsString], cancel: &AtomicBool) -> Option<ProbeRun> {
    let mut child = blocking_command(ffmpeg)
        .args(["-nostdin", "-hide_banner"])
        .args(args)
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

    Some(ProbeRun {
        succeeded: status?.success(),
        log: String::from_utf8_lossy(&log).into_owned(),
    })
}

/// The messages of the lines of `log` in the context `context`, without
/// the context's tag. The log has no level tags
fn context_messages<'a>(
    log: &'a str,
    context: &'static str,
) -> impl Iterator<Item = &'a str> + Clone {
    let tag = format!("[{context} @ ");
    log.lines()
        .filter_map(move |line| line.strip_prefix(tag.as_str()))
        .filter_map(|line| Some(line.split_once("] ")?.1.trim()))
}

/// What ffmpeg's verbose log of opening a Vulkan GPU says. `None` when the
/// log names no opened GPU
fn vulkan_probe_of_log(log: &str) -> Option<VulkanProbe> {
    let vulkan = context_messages(log, "Vulkan");
    let opened = vulkan.clone().find_map(|line| {
        let (index, _) = line.strip_prefix("Device ")?.split_once(" selected: ")?;
        index.parse().ok()
    })?;
    let a_line_ends_with = |end: &str| vulkan.clone().any(|line| line.ends_with(end));
    let encodes_hevc = VULKAN_HEVC_ENCODE.into_iter().all(a_line_ends_with);
    // TODO: the entries two Vulkan drivers list for one render node merge into one GPU
    let gpus = with_repeats_numbered(vulkan.clone().filter_map(listed_gpu).collect());

    Some(VulkanProbe {
        gpus,
        opened,
        decodes_hevc: a_line_ends_with(VULKAN_HEVC_DECODE),
        encodes_hevc: encodes_hevc && a_line_ends_with(ENCODE_QUEUE),
    })
}

/// The GPU of a line of the GPU listing: `0: NVIDIA GeForce RTX 3090
/// (discrete) (0x2204)`
fn listed_gpu(line: &str) -> Option<ListedGpu> {
    let (index, described) = line.split_once(": ")?;
    let (described, device_id) = described.rsplit_once(" (0x")?;
    let (name, kind) = described.rsplit_once(" (")?;

    Some(ListedGpu {
        index: index.parse().ok()?,
        name: name.to_owned(),
        discrete: kind.strip_suffix(')')? == "discrete",
        device_id: Some(u16::from_str_radix(device_id.strip_suffix(')')?, 16).ok()?),
    })
}

/// `gpus` with `#2`, `#3` and so on after a name from its second time in
/// the list. Two identical GPUs can then each be named
fn with_repeats_numbered(mut gpus: Vec<ListedGpu>) -> Vec<ListedGpu> {
    let names: Vec<String> = gpus.iter().map(|gpu| gpu.name.clone()).collect();
    for (at, gpu) in gpus.iter_mut().enumerate() {
        let earlier = names[..at].iter().filter(|name| **name == gpu.name).count();
        if earlier > 0 {
            gpu.name = format!("{} #{}", gpu.name, earlier + 1);
        }
    }

    gpus
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Vulkan lines of ffmpeg 8.1's log when it opens Vulkan's first
    /// GPU. The machine has an RTX 3090 and an integrated AMD GPU
    const OPENED: &str = "\
[Vulkan @ 000001561e69b100] GPU listing:
[Vulkan @ 000001561e69b100]     0: NVIDIA GeForce RTX 3090 (discrete) (0x2204)
[Vulkan @ 000001561e69b100]     1: AMD Radeon(TM) Graphics (integrated) (0x164e)
[Vulkan @ 000001561e69b100] Device 0 selected: NVIDIA GeForce RTX 3090 (discrete) (0x2204)
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_maintenance1
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_queue
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_encode_queue
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_decode_queue
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_encode_h265
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_decode_h265
[Vulkan @ 000001561e69b100]     0: graphics compute transfer sparse (queues: 16)
[Vulkan @ 000001561e69b100]     3: transfer decode sparse (queues: 1)
[Vulkan @ 000001561e69b100]     4: transfer encode sparse (queues: 1)
[Vulkan @ 000001561e69b100] Using queue family 3 (queues: 1) for decode
[Vulkan @ 000001561e69b100] Using queue family 4 (queues: 1) for encode
";

    pub(super) fn gpu(index: usize, name: &str, discrete: bool, device_id: u16) -> ListedGpu {
        ListedGpu {
            index,
            name: name.to_owned(),
            discrete,
            device_id: Some(device_id),
        }
    }

    #[test]
    fn the_log_gives_the_gpus_the_one_opened_and_its_hevc_decode_and_encode() {
        let probe = vulkan_probe_of_log(OPENED).unwrap();
        assert_eq!(
            probe.gpus,
            [
                gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204),
                gpu(1, "AMD Radeon(TM) Graphics", false, 0x164e)
            ]
        );
        assert_eq!(
            (probe.opened, probe.decodes_hevc, probe.encodes_hevc),
            (0, true, true)
        );

        let without_hevc = OPENED.replace(VULKAN_HEVC_DECODE, "VK_KHR_video_decode_h264");
        assert!(!vulkan_probe_of_log(&without_hevc).unwrap().decodes_hevc);
        // each of the three extensions and the queue are needed to encode
        for needed in VULKAN_HEVC_ENCODE.into_iter().chain([ENCODE_QUEUE]) {
            let without = OPENED.replace(needed, " left out");
            assert!(!vulkan_probe_of_log(&without).unwrap().encodes_hevc);
        }
        assert_eq!(vulkan_probe_of_log("[info] no Vulkan here"), None);
    }

    #[test]
    fn a_name_the_listing_repeats_is_numbered_from_its_second_time() {
        let twins = OPENED.replace(
            "AMD Radeon(TM) Graphics (integrated) (0x164e)",
            "NVIDIA GeForce RTX 3090 (discrete) (0x2204)",
        );
        let probe = vulkan_probe_of_log(&twins).unwrap();
        let names: Vec<&str> = probe.gpus.iter().map(|gpu| gpu.name.as_str()).collect();
        assert_eq!(
            names,
            ["NVIDIA GeForce RTX 3090", "NVIDIA GeForce RTX 3090 #2"]
        );

        // the second can be picked by its name, and part of a name picks
        // the first
        assert_eq!(
            chosen_gpu(&probe.gpus, Some("nvidia geforce rtx 3090 #2"))
                .unwrap()
                .index,
            1
        );
        assert_eq!(chosen_gpu(&probe.gpus, Some("3090")).unwrap().index, 0);
    }

    #[test]
    fn the_first_discrete_gpu_is_chosen_unless_one_is_named() {
        let integrated_first = [
            gpu(0, "AMD Radeon(TM) Graphics", false, 0x164e),
            gpu(1, "NVIDIA GeForce RTX 3090", true, 0x2204),
        ];
        assert_eq!(chosen_gpu(&integrated_first, None).unwrap().index, 1);
        assert_eq!(chosen_gpu(&integrated_first[..1], None).unwrap().index, 0);
        assert_eq!(
            chosen_gpu(&integrated_first, Some("radeon")).unwrap().index,
            0
        );

        // the first name holds the second
        let twins = [
            gpu(0, "GPU X1 Pro", true, 0x1111),
            gpu(1, "GPU X1", true, 0x2222),
        ];
        assert_eq!(chosen_gpu(&twins, Some("GPU X1")).unwrap().index, 1);
        assert_eq!(chosen_gpu(&twins, Some("x1")).unwrap().index, 0);

        let unknown = chosen_gpu(&integrated_first, Some("Arc")).unwrap_err();
        assert_eq!(
            unknown,
            "no GPU is named \"Arc\". ffmpeg lists AMD Radeon(TM) Graphics, NVIDIA GeForce RTX 3090"
        );
    }
}
