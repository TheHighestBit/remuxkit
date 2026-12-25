mod decode;
mod decode_trial;
mod encode;
mod platform_devices;
mod step_encoder;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) use decode::{
    DecodedStream, GpuIdentity, HARDWARE_AV1_DECODER, HardwareDecoder, HardwareDecoding,
    SOFTWARE_DECODER, StepDecoder, decoder_pick_codec, device_setup_failed, hardware_decoder,
    platform_decoder_name, step_decoder, stream_decoder_args, unlisted_decode_gpu,
    vulkan_decoder_name, wanted_gpu_name,
};
#[cfg(test)]
pub(crate) use decode::{HardwareApi, av1_decoder_through};
pub(crate) use encode::survey_devices;
pub(crate) use step_encoder::{StepEncoder, step_encoder, step_encoders};

use crate::backends::blocking_spawn_child;
use crate::spec::{VideoCodec, VideoEncoder};
use crate::tools::ToolProgram;
use platform_devices::{PlatformDevice, missing_libva_reason, paired_devices, platform_devices};

/// Why a GPU pick fails on a machine where ffmpeg finds no GPU
const NO_GPU_LISTED: &str = "no GPU found";

/// The extension a Vulkan GPU decodes HEVC with
const VULKAN_HEVC_DECODE: &str = "VK_KHR_video_decode_h265";

/// The extension a Vulkan GPU decodes AV1 with
const VULKAN_AV1_DECODE: &str = "VK_KHR_video_decode_av1";

/// The extensions ffmpeg's Vulkan encodes HEVC with. It needs all three
const VULKAN_HEVC_ENCODE: [&str; 3] = [
    "VK_KHR_video_encode_queue",
    "VK_KHR_video_encode_h265",
    "VK_KHR_video_maintenance1",
];

/// How long a probe may run before it counts as failed. A hung driver
/// would otherwise hold the job
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// How often a probe's wait looks at the clock and the cancel flag
const PROBE_POLL: Duration = Duration::from_millis(20);

/// A platform remuxkit runs on. Each has its own GPU encoders, and offers
/// its own codecs on them
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Platform {
    Windows,
    Linux,
    MacOs,
}

impl Platform {
    #[cfg(test)]
    pub(crate) const ALL: [Platform; 3] = [Platform::Windows, Platform::Linux, Platform::MacOs];

    pub(crate) fn current() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Linux
        }
    }

    /// The GPU encoders remuxkit runs on the platform. The survey tries
    /// them in this order. It lists a GPU's encoders in this order too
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
                VideoEncoder::Vulkan,
                VideoEncoder::Vaapi,
                VideoEncoder::Qsv,
            ],
            Platform::MacOs => &[VideoEncoder::VideoToolbox],
        }
    }
}

/// The GPU encoders remuxkit runs on this platform
pub(crate) fn platform_gpu_encoders() -> &'static [VideoEncoder] {
    Platform::current().gpu_encoders()
}

/// A GPU of ffmpeg's Vulkan listing, or a GPU of the platform's own device
/// space that no GPU of the Vulkan listing pairs with
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListedGpu {
    /// The GPU's number in ffmpeg's Vulkan listing. ffmpeg's Vulkan opens
    /// the GPU by this number. A GPU of the platform's own device space
    /// takes a number past the Vulkan listing's. It is not the GPU's place
    /// in a list of GPUs
    index: usize,
    /// From its second time in the list, a repeated name ends in `#2`,
    /// `#3` and so on
    name: String,
    /// `false` for a GPU of the platform's own device space, whose log does
    /// not say
    discrete: bool,
    /// The PCI device id, such as `0x2204`. `None` where the device space
    /// gives none, or gives one wider than 16 bits
    device_id: Option<u16>,
}

/// This machine's GPUs, each with its device in the platform's own device
/// space where the listing read one
#[derive(Debug, Clone, PartialEq, Eq)]
struct GpuListing {
    /// The probe of ffmpeg's Vulkan. `None` when Vulkan opens no GPU
    vulkan: Option<VulkanProbe>,
    /// The GPUs of the Vulkan listing, then the GPUs of the platform's own
    /// device space that pair with none of them
    gpus: Vec<ListedGpu>,
    /// Each GPU's device, where it has one
    devices: Vec<Option<PlatformDevice>>,
}

impl GpuListing {
    /// The Vulkan probe whose list holds `gpu`. `None` for a GPU of the
    /// platform's own device space
    fn vulkan_probe_of(&self, gpu: &ListedGpu) -> Option<&VulkanProbe> {
        (self.vulkan.as_ref())
            .filter(|probe| probe.gpus.iter().any(|listed| listed.index == gpu.index))
    }
}

/// What ffmpeg's Vulkan said when it opened a GPU
#[derive(Debug, Clone, PartialEq, Eq)]
struct VulkanProbe {
    gpus: Vec<ListedGpu>,
    /// The index of the GPU that ffmpeg's Vulkan opened
    opened: usize,
    /// The codecs whose decode extension the opened GPU has, HEVC first
    decode_codecs: Vec<VideoCodec>,
    /// Whether the opened GPU has what ffmpeg's Vulkan encodes HEVC with
    encodes_hevc: bool,
}

/// How an ffmpeg run of a probe ended
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeRun {
    /// Whether ffmpeg exited with 0
    succeeded: bool,
    /// Whether a crash ended ffmpeg (`ended_by_crash`)
    crashed: bool,
    log: String,
}

/// This machine's GPUs, as `listing_of` lists them from ffmpeg's Vulkan
/// listing and `platform`'s own devices. Once `cancel` is set, a running
/// probe stops and counts as failed
fn list_gpus(platform: Platform, ffmpeg: &ToolProgram, cancel: &AtomicBool) -> GpuListing {
    let list_vulkan = || run_vulkan_probe(ffmpeg, None, cancel);
    let list_devices = |derive_vulkan| platform_devices(platform, ffmpeg, derive_vulkan, cancel);
    let (vulkan, devices) = match platform {
        Platform::Linux => {
            let vulkan = list_vulkan();
            let derive_vulkan = vulkan.as_ref().is_some_and(|probe| !probe.gpus.is_empty());
            (vulkan, list_devices(derive_vulkan))
        }
        // no device of these platforms derives a Vulkan device, so neither
        // listing waits for the other
        Platform::Windows | Platform::MacOs => thread::scope(|scope| {
            let devices = scope.spawn(|| list_devices(false));
            let vulkan = list_vulkan();
            (vulkan, devices.join().expect("a probe does not panic"))
        }),
    };

    listing_of(vulkan, devices)
}

/// The GPUs of `vulkan`'s listing, each with the device of `devices` that
/// pairs with it. `devices` are the platform's own. Each device that pairs
/// with no GPU becomes a GPU of its own, after the Vulkan listing's. Its
/// GPU has no Vulkan driver, or Vulkan lists no GPU
fn listing_of(vulkan: Option<VulkanProbe>, devices: Vec<PlatformDevice>) -> GpuListing {
    let listed = vulkan
        .as_ref()
        .map_or(&[][..], |probe| probe.gpus.as_slice());
    let (mut paired, unpaired) = paired_devices(listed, devices);
    let mut gpus = listed.to_vec();
    let first_free_index = listed.iter().map(|gpu| gpu.index + 1).max().unwrap_or(0);
    for (at, device) in unpaired.into_iter().enumerate() {
        let name = unique_name(device.listed_name(), &gpus);
        gpus.push(ListedGpu {
            index: first_free_index + at,
            name,
            discrete: false,
            device_id: device.device_id(),
        });
        paired.push(Some(device));
    }

    GpuListing {
        vulkan,
        gpus,
        devices: paired,
    }
}

/// `name`, or `name` with the lowest of `#2`, `#3` and so on after it that
/// no GPU of `gpus` is named
fn unique_name(name: String, gpus: &[ListedGpu]) -> String {
    let taken = |candidate: &str| gpus.iter().any(|gpu| gpu.name == candidate);
    if !taken(&name) {
        return name;
    }

    (2..)
        .map(|number| format!("{name} #{number}"))
        .find(|candidate| !taken(candidate))
        .expect("an endless range always finds a free number")
}

/// The GPU named `wanted`, ignoring case and a ` (Vulkan)` after the name.
/// Else it is the GPU whose name
/// holds `wanted`. When several names hold it and they are twins, it is
/// the first twin. Fails when they are not twins. Without `wanted` it is
/// the first discrete GPU, else the first GPU
fn chosen_gpu<'a>(gpus: &'a [ListedGpu], wanted: Option<&str>) -> Result<&'a ListedGpu, String> {
    let Some(wanted) = wanted else {
        return default_gpu(gpus.iter()).ok_or_else(|| NO_GPU_LISTED.to_owned());
    };

    let wanted_lowercase = wanted_gpu_name(wanted);
    let named = |gpu: &&ListedGpu| gpu.name.to_lowercase() == wanted_lowercase;
    if let Some(gpu) = gpus.iter().find(named) {
        return Ok(gpu);
    }

    let holding: Vec<&ListedGpu> = (gpus.iter())
        .filter(|gpu| gpu.name.to_lowercase().contains(&wanted_lowercase))
        .collect();
    let Some(&first) = holding.first() else {
        let listed = joined_names(gpus);
        return Err(format!("no GPU is named {wanted:?} (found {listed})"));
    };
    let twins = (holding.iter()).all(|gpu| twin_name(&gpu.name) == twin_name(&first.name));
    if !twins {
        let holding = joined_names(holding.iter().copied());
        return Err(format!("{wanted:?} matches more than one GPU: {holding}"));
    }

    Ok(first)
}

/// The names of `gpus`, joined by commas
fn joined_names<'a>(gpus: impl IntoIterator<Item = &'a ListedGpu>) -> String {
    let names: Vec<&str> = gpus.into_iter().map(|gpu| gpu.name.as_str()).collect();

    names.join(", ")
}

/// `name` without the `#2`, `#3` and so on that tells twins apart
fn twin_name(name: &str) -> &str {
    match name.rsplit_once(" #") {
        Some((twins, number)) if number.bytes().all(|b| b.is_ascii_digit()) => twins,
        _ => name,
    }
}

/// The place in `names` of the first name that picks no GPU of `list_gpus`,
/// with the reason. A name picks a GPU as `chosen_gpu` does. It runs one
/// listing for every name. An empty listing's reason names a missing libva.
/// Once `cancel` is set, the listing stops and counts as failed
pub(crate) fn unlisted_gpu(
    ffmpeg: &ToolProgram,
    names: &[&str],
    cancel: &AtomicBool,
) -> Option<(usize, String)> {
    if names.is_empty() {
        return None;
    }

    let listing = list_gpus(Platform::current(), ffmpeg, cancel);
    if listing.gpus.is_empty() {
        let reason = match missing_libva_reason() {
            Some(libva) => format!("{NO_GPU_LISTED} ({libva})"),
            None => NO_GPU_LISTED.to_owned(),
        };
        return Some((0, reason));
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
    ffmpeg: &ToolProgram,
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
    ffmpeg: &ToolProgram,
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
fn probe_log(
    ffmpeg: &ToolProgram,
    device: &str,
    level: &str,
    cancel: &AtomicBool,
) -> Option<String> {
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
fn run_probe(ffmpeg: &ToolProgram, args: &[OsString], cancel: &AtomicBool) -> Option<ProbeRun> {
    run_fed_probe(ffmpeg, args, None, cancel)
}

/// `run_probe`, with `input` written to ffmpeg's stdin. `-nostdin` stops
/// ffmpeg reading keys from it, not reading `pipe:0`. Without `input`,
/// stdin is empty
fn run_fed_probe(
    ffmpeg: &ToolProgram,
    args: &[OsString],
    input: Option<&'static [u8]>,
    cancel: &AtomicBool,
) -> Option<ProbeRun> {
    let mut probe = ffmpeg.blocking_command();
    let stdin = match input {
        Some(_) => Stdio::piped(),
        None => Stdio::null(),
    };
    probe
        .args(["-nostdin", "-hide_banner"])
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = blocking_spawn_child(&mut probe).ok()?;
    // write and read on threads, so a full pipe cannot stall ffmpeg. A
    // write that fails leaves the run to fail. Dropping stdin ends ffmpeg's
    // input
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        thread::spawn(move || stdin.write_all(input));
    }
    let mut stderr = child.stderr.take()?;
    let reader = thread::spawn(move || {
        let mut log = Vec::new();
        stderr.read_to_end(&mut log).map(|_| log)
    });

    let started = Instant::now();
    let status = loop {
        let waited = child.try_wait();
        if let Ok(Some(status)) = waited {
            break Some(status);
        }
        // a wait that fails stops ffmpeg too, rather than leave it running
        if waited.is_err() || cancel.load(Relaxed) || started.elapsed() > PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(PROBE_POLL);
    };
    let log = reader.join().ok()?.ok()?;
    let status = status?;

    Some(ProbeRun {
        succeeded: status.success(),
        crashed: ended_by_crash(status),
        log: String::from_utf8_lossy(&log).into_owned(),
    })
}

/// What `run` gives for each of `items`, in their order. Each item runs on
/// a thread of its own, at the same time as the others
fn run_at_once<T: Send, R: Send>(
    items: impl IntoIterator<Item = T>,
    run: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let run = &run;

    thread::scope(|scope| {
        let running: Vec<_> = (items.into_iter())
            .map(|item| scope.spawn(move || run(item)))
            .collect();

        (running.into_iter())
            .map(|thread| thread.join().expect("a probe does not panic"))
            .collect()
    })
}

/// Whether a crash ended the process whose exit status is `status`. On
/// Windows its exit code is then the NTSTATUS of the exception, such as an
/// access violation. ffmpeg's own failures exit with 1 or a negative
/// AVERROR, which none of these equals. On Unix a crash ends it by a
/// signal
pub(crate) fn ended_by_crash(status: ExitStatus) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            STATUS_ACCESS_VIOLATION, STATUS_HEAP_CORRUPTION, STATUS_ILLEGAL_INSTRUCTION,
            STATUS_INTEGER_DIVIDE_BY_ZERO, STATUS_STACK_BUFFER_OVERRUN, STATUS_STACK_OVERFLOW,
        };

        let crashes = [
            STATUS_ACCESS_VIOLATION,
            STATUS_HEAP_CORRUPTION,
            STATUS_ILLEGAL_INSTRUCTION,
            STATUS_INTEGER_DIVIDE_BY_ZERO,
            STATUS_STACK_BUFFER_OVERRUN,
            STATUS_STACK_OVERFLOW,
        ];
        status.code().is_some_and(|code| crashes.contains(&code))
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        let crashes = [
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGILL,
            libc::SIGFPE,
            libc::SIGABRT,
        ];
        status
            .signal()
            .is_some_and(|signal| crashes.contains(&signal))
    }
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
    let decode_extensions = [
        (VideoCodec::Hevc, VULKAN_HEVC_DECODE),
        (VideoCodec::Av1, VULKAN_AV1_DECODE),
    ];
    let decode_codecs = (decode_extensions.into_iter())
        .filter(|&(_, extension)| a_line_ends_with(extension))
        .map(|(codec, _)| codec);
    // TODO: the entries two Vulkan drivers list for one render node merge into one GPU
    let gpus = with_repeats_numbered(vulkan.clone().filter_map(listed_gpu).collect());

    Some(VulkanProbe {
        gpus,
        opened,
        decode_codecs: decode_codecs.collect(),
        encodes_hevc: encodes_hevc && vulkan.clone().any(lists_encode_queue_family),
    })
}

/// Whether a line of the listing of a GPU's queue families names one that
/// encodes: `4: transfer encode sparse (queues: 1)`
fn lists_encode_queue_family(line: &str) -> bool {
    let Some((index, family)) = line.split_once(": ") else {
        return false;
    };
    let Some((does, _)) = family.rsplit_once(" (queues: ") else {
        return false;
    };

    index.parse::<u32>().is_ok() && does.split(' ').any(|kind| kind == "encode")
}

/// The GPU of a line of the GPU listing: `0: NVIDIA GeForce RTX 3090
/// (discrete) (0x2204)`. A device id past 16 bits pairs with no device of
/// the platform's own. `None` for a CPU's software device, such as
/// llvmpipe, which encodes and decodes no video
fn listed_gpu(line: &str) -> Option<ListedGpu> {
    let (index, described) = line.split_once(": ")?;
    let (described, device_id) = described.rsplit_once(" (0x")?;
    let (name, kind) = described.rsplit_once(" (")?;
    let kind = kind.strip_suffix(')')?;
    if kind == "software" {
        return None;
    }

    let device_id = u32::from_str_radix(device_id.strip_suffix(')')?, 16).ok()?;

    Some(ListedGpu {
        index: index.parse().ok()?,
        name: name.to_owned(),
        discrete: kind == "discrete",
        device_id: u16::try_from(device_id).ok(),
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

    /// The Vulkan lines of ffmpeg 9.1's log when it opens Vulkan's first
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
[Vulkan @ 000001561e69b100] Using device extension VK_KHR_video_decode_av1
[Vulkan @ 000001561e69b100] Queue families:
[Vulkan @ 000001561e69b100]     0: graphics compute transfer sparse (queues: 16)
[Vulkan @ 000001561e69b100]     3: transfer decode sparse (queues: 1)
[Vulkan @ 000001561e69b100]     4: transfer encode sparse (queues: 1)
[Vulkan @ 000001561e69b100] Using device: NVIDIA GeForce RTX 3090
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
    fn an_access_violation_or_a_segfault_ends_ffmpeg_by_a_crash() {
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;

            // Intel's Vulkan decode of AV1 on driver 32.0.101.8826
            assert!(ended_by_crash(ExitStatus::from_raw(0xC000_0005)));
            // ffmpeg's own failures: 1, and AVERROR(EIO)
            assert!(!ended_by_crash(ExitStatus::from_raw(1)));
            assert!(!ended_by_crash(ExitStatus::from_raw(
                (-5i32).cast_unsigned()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;

            // a wait status holds the signal that ended the process, and an
            // exit code a byte up
            assert!(ended_by_crash(ExitStatus::from_raw(libc::SIGSEGV)));
            assert!(!ended_by_crash(ExitStatus::from_raw(1 << 8)));
        }
    }

    #[test]
    fn the_log_gives_the_gpus_the_one_opened_and_its_decodes_and_hevc_encode() {
        let probe = vulkan_probe_of_log(OPENED).unwrap();
        assert_eq!(
            probe.gpus,
            [
                gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204),
                gpu(1, "AMD Radeon(TM) Graphics", false, 0x164e)
            ]
        );
        assert_eq!(
            (probe.opened, &probe.decode_codecs[..], probe.encodes_hevc),
            (0, &[VideoCodec::Hevc, VideoCodec::Av1][..], true)
        );

        // each codec's decode needs its own extension
        let decoded_without = |extension| {
            let log = OPENED.replace(extension, "VK_KHR_video_decode_h264");
            vulkan_probe_of_log(&log).unwrap().decode_codecs
        };
        assert_eq!(decoded_without(VULKAN_HEVC_DECODE), [VideoCodec::Av1]);
        assert_eq!(decoded_without(VULKAN_AV1_DECODE), [VideoCodec::Hevc]);
        // each of the three extensions is needed to encode
        for needed in VULKAN_HEVC_ENCODE {
            let without = OPENED.replace(needed, "left out");
            assert!(!vulkan_probe_of_log(&without).unwrap().encodes_hevc);
        }
        // so is a queue family that encodes
        let no_encode_family = OPENED.replace("transfer encode sparse", "transfer sparse");
        assert!(!vulkan_probe_of_log(&no_encode_family).unwrap().encodes_hevc);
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

        // the second can be picked by its name, and part of the twins'
        // name picks the first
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
        // the name as `devices` lists it
        let listed = Some("AMD Radeon(TM) Graphics (Vulkan)");
        assert_eq!(chosen_gpu(&integrated_first, listed).unwrap().index, 0);

        // the first name holds the second. Part of both names picks
        // neither
        let similar = [
            gpu(0, "GPU X1 Pro", true, 0x1111),
            gpu(1, "GPU X1", true, 0x2222),
        ];
        assert_eq!(chosen_gpu(&similar, Some("GPU X1")).unwrap().index, 1);
        assert_eq!(
            chosen_gpu(&similar, Some("x1")).unwrap_err(),
            "\"x1\" matches more than one GPU: GPU X1 Pro, GPU X1"
        );

        let unknown = chosen_gpu(&integrated_first, Some("Arc")).unwrap_err();
        assert_eq!(
            unknown,
            "no GPU is named \"Arc\" (found AMD Radeon(TM) Graphics, NVIDIA GeForce RTX 3090)"
        );
    }

    #[test]
    fn a_software_device_is_left_out_and_a_wide_device_id_is_dropped() {
        let log = "\
[Vulkan @ 0000017a] GPU listing:
[Vulkan @ 0000017a]     0: Adreno X1-85 (integrated) (0x36334330)
[Vulkan @ 0000017a]     1: llvmpipe (LLVM 17.0.6, 256 bits) (software) (0x0)
[Vulkan @ 0000017a] Device 0 selected: Adreno X1-85 (integrated) (0x36334330)
";
        let probe = vulkan_probe_of_log(log).unwrap();
        let adreno = ListedGpu {
            device_id: None,
            ..gpu(0, "Adreno X1-85", false, 0)
        };
        assert_eq!(probe.gpus, [adreno]);
    }

    #[test]
    fn a_platform_device_without_its_vulkan_gpu_is_a_gpu_of_its_own() {
        use super::platform_devices::tests::{adapter, cuda};
        use super::platform_devices::{AMD_VENDOR_ID, NVIDIA_VENDOR_ID};

        // Vulkan lists the iGPU alone. The RTX has no Vulkan driver
        let vulkan = VulkanProbe {
            gpus: vec![gpu(0, "AMD Radeon(TM) Graphics", false, 0x164e)],
            opened: 0,
            decode_codecs: vec![VideoCodec::Hevc],
            encodes_hevc: false,
        };
        let devices = [
            adapter(0, NVIDIA_VENDOR_ID, 0x2204),
            adapter(1, AMD_VENDOR_ID, 0x164e),
        ]
        .map(PlatformDevice::D3d11)
        .to_vec();
        let listing = listing_of(Some(vulkan), devices.clone());
        let gpus: Vec<(usize, &str)> = (listing.gpus.iter())
            .map(|gpu| (gpu.index, gpu.name.as_str()))
            .collect();
        assert_eq!(gpus, [(0, "AMD Radeon(TM) Graphics"), (1, "adapter 0")]);
        assert_eq!(
            listing.devices,
            [Some(devices[1].clone()), Some(devices[0].clone())]
        );
        assert!(listing.vulkan_probe_of(&listing.gpus[0]).is_some());
        assert!(listing.vulkan_probe_of(&listing.gpus[1]).is_none());

        // without a Vulkan listing every device is a GPU of its own, and
        // twins are numbered
        let twins = [cuda(0, "GPU X"), cuda(1, "GPU X")].map(PlatformDevice::Cuda);
        let listing = listing_of(None, twins.to_vec());
        let names: Vec<&str> = listing.gpus.iter().map(|gpu| gpu.name.as_str()).collect();
        assert_eq!(names, ["GPU X", "GPU X #2"]);
    }
}
