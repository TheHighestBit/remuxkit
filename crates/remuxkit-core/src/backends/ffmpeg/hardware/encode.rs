use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread;

use super::decode::decode_gpus;
use super::{
    VulkanGpu, VulkanProbe, blank_frame_args, default_gpu, read_gpu_probe, run_probe,
    run_vulkan_probe,
};
use crate::backends::ffmpeg::log::LogLine;
use crate::backends::ffmpeg::video_encoder_args::{
    ENCODE_DEVICE, device_args, encoder_args, gpu_frame_filters,
};
use crate::spec::{VideoCodec, VideoEncode, VideoEncoder};
use crate::tools::{Devices, EncodeDevice, RefusedEncode};

/// One gray frame of 640 by 384 pixels, the trial's picture. 640 is a
/// multiple of 64, RADV's HEVC width alignment. RADV's largest minimum
/// size is 384 by 128 pixels
const TRIAL_PICTURE: &str = "color=c=gray:s=640x384:d=0.04";

/// The contexts of ffmpeg's hardware devices. Their error lines say why a
/// trial failed
const DEVICE_CONTEXTS: [&str; 4] = ["CUDA", "D3D11VA", "AVHWDeviceContext", "Vulkan"];

/// The reason of a GPU whose Vulkan lacks what ffmpeg encodes HEVC with.
/// No trial runs on it
const NO_VULKAN_ENCODE: &str = "no Vulkan HEVC encode in this driver";

/// The reason of a trial whose ffmpeg did not start, outlasted
/// `PROBE_TIMEOUT` or was cancelled
const TRIAL_STOPPED: &str = "the trial did not finish";

/// The most Direct3D 11 adapters the survey walks
const MOST_D3D11_ADAPTERS: usize = 16;

/// The PCI vendor id of Microsoft's Basic Render Driver, which encodes
/// nothing
const MICROSOFT_VENDOR_ID: u16 = 0x1414;

pub(super) const NVIDIA_VENDOR_ID: u16 = 0x10de;

pub(super) const AMD_VENDOR_ID: u16 = 0x1002;

const INTEL_VENDOR_ID: u16 = 0x8086;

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
            // TODO: Quick Sync joins Windows' encoders
            Platform::Windows => &[VideoEncoder::Nvenc, VideoEncoder::Amf, VideoEncoder::Vulkan],
            // TODO: VA-API and Quick Sync join Linux's encoders
            Platform::Linux => &[VideoEncoder::Nvenc, VideoEncoder::Vulkan],
            Platform::MacOs => &[],
        }
    }
}

/// A Direct3D 11 adapter that opened, by its place in DXGI's list
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct D3d11Adapter {
    index: usize,
    pub(super) vendor_id: u16,
    device_id: u16,
}

/// One encoder on one GPU, as a trial runs it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    encoder: VideoEncoder,
    /// The `-init_hw_device` arguments that open the device. `Err` holds
    /// why no trial runs
    pub(super) init: Result<Vec<String>, String>,
}

/// What the survey found on one GPU
#[derive(Debug, Clone, PartialEq, Eq)]
struct TriedGpu {
    /// The GPU's place in the Vulkan listing
    index: usize,
    decodes_hevc: bool,
    /// The PCI vendor id, where a Direct3D 11 adapter gave it
    vendor_id: Option<u16>,
    /// The encoders whose trial passed
    passed: Vec<VideoEncoder>,
    /// The encoders that cannot encode on it, each with the reason
    refused: Vec<(VideoEncoder, String)>,
}

/// What this machine decodes and encodes on. ffmpeg runs from the path
/// `ffmpeg`. The survey reads one Vulkan listing and, on Windows, the
/// Direct3D 11 adapters. It then runs a one-frame trial of each encoder on
/// each GPU. Each GPU is tried on a thread of its own. The encoders of one
/// GPU are tried in turn. Once `cancel` is set, a running probe stops and
/// counts as failed
pub(crate) fn survey_devices(ffmpeg: &Path, cancel: &AtomicBool) -> Devices {
    let platform = Platform::current();
    // TODO: VideoToolbox's trial, once and with no GPU
    if platform == Platform::MacOs {
        return Devices::default();
    }

    // TODO: without a Vulkan listing, candidates from the platform's device spaces
    let Some(listed) = run_vulkan_probe(ffmpeg, None, cancel) else {
        return Devices::default();
    };
    let adapters = match platform {
        Platform::Windows => d3d11_adapters(ffmpeg, cancel),
        Platform::Linux | Platform::MacOs => Vec::new(),
    };
    let paired = paired_adapters(&listed.gpus, &adapters);
    let tried_gpus = thread::scope(|scope| {
        let listed = &listed;
        let running: Vec<_> = (listed.gpus.iter().zip(paired))
            .map(|(gpu, adapter)| {
                scope.spawn(move || tried_gpu(platform, ffmpeg, listed, gpu, adapter, cancel))
            })
            .collect();

        (running.into_iter())
            .map(|thread| thread.join().expect("a GPU's trials do not panic"))
            .collect()
    });

    devices_of(&listed.gpus, tried_gpus)
}

/// What the survey finds on `gpu` on `platform`. `listed` is the Vulkan
/// probe whose list holds `gpu`. `adapter` is the GPU's Direct3D 11
/// adapter, on Windows
fn tried_gpu(
    platform: Platform,
    ffmpeg: &Path,
    listed: &VulkanProbe,
    gpu: &VulkanGpu,
    adapter: Option<D3d11Adapter>,
    cancel: &AtomicBool,
) -> TriedGpu {
    let read = |probe: &VulkanProbe| (probe.decodes_hevc, probe.encodes_hevc);
    let read = read_gpu_probe(ffmpeg, listed, gpu, cancel, read);
    let (decodes_hevc, encodes_hevc) = read.unwrap_or_default();
    let mut tried = TriedGpu {
        index: gpu.index,
        decodes_hevc,
        // TODO: the vendor on Linux, from the GPU's render node
        vendor_id: adapter.map(|adapter| adapter.vendor_id),
        passed: Vec::new(),
        refused: Vec::new(),
    };
    for Candidate { encoder, init } in candidates(platform, gpu, encodes_hevc, adapter) {
        match init.and_then(|init| trial(ffmpeg, encoder, &init, cancel)) {
            Ok(()) => tried.passed.push(encoder),
            Err(reason) => tried.refused.push((encoder, reason)),
        }
    }

    tried
}

/// The devices of `gpus`, a Vulkan listing, from what the survey found on
/// each. An encoder's default GPU is the first discrete GPU whose trial
/// passed, else the first GPU whose trial passed
fn devices_of(gpus: &[VulkanGpu], tried_gpus: Vec<TriedGpu>) -> Devices {
    let found = |gpu: &VulkanGpu| tried_gpus.iter().find(|entry| entry.index == gpu.index);
    let decode_gpus = decode_gpus(gpus, |gpu| found(gpu).is_some_and(|t| t.decodes_hevc));
    let default_index = |encoder| {
        let passed =
            move |gpu: &&VulkanGpu| found(gpu).is_some_and(|t| t.passed.contains(&encoder));
        default_gpu(gpus.iter().filter(passed)).map(|gpu| gpu.index)
    };

    let mut devices = Devices {
        decode_gpus,
        ..Devices::default()
    };
    for gpu in gpus {
        let Some(tried) = found(gpu) else {
            continue;
        };

        devices
            .encode
            .extend(tried.passed.iter().map(|&encoder| EncodeDevice {
                gpu: Some(gpu.name.clone()),
                encoder,
                codecs: vec![VideoCodec::Hevc],
                encodes_by_default: default_index(encoder) == Some(gpu.index),
            }));
        devices
            .refused
            .extend(tried.refused.iter().map(|(encoder, reason)| RefusedEncode {
                gpu: Some(gpu.name.clone()),
                encoder: *encoder,
                reason: reason.clone(),
                encoder_fits_gpu: encoder_fits_vendor(*encoder, tried.vendor_id),
            }));
    }

    devices
}

/// The encoders the survey tries on `gpu` on `platform`. `encodes_hevc` is
/// whether the GPU's Vulkan has what ffmpeg encodes HEVC with. `adapter`
/// is the GPU's Direct3D 11 adapter, on Windows
fn candidates(
    platform: Platform,
    gpu: &VulkanGpu,
    encodes_hevc: bool,
    adapter: Option<D3d11Adapter>,
) -> Vec<Candidate> {
    (platform.gpu_encoders().iter())
        .filter_map(|&encoder| candidate(encoder, gpu, encodes_hevc, adapter))
        .collect()
}

/// `encoder` on `gpu`, as a trial runs it. `encodes_hevc` is whether the
/// GPU's Vulkan has what ffmpeg encodes HEVC with. `adapter` is the GPU's
/// Direct3D 11 adapter, on Windows. `None` for AMF without an adapter, and
/// for the CPU, Quick Sync, VA-API and VideoToolbox
pub(super) fn candidate(
    encoder: VideoEncoder,
    gpu: &VulkanGpu,
    encodes_hevc: bool,
    adapter: Option<D3d11Adapter>,
) -> Option<Candidate> {
    let init = match encoder {
        // CUDA is derived from the GPU's Vulkan device, by its UUID
        VideoEncoder::Nvenc => Ok(init_args(&[
            format!("vulkan=gpu:{}", gpu.index),
            format!("cuda={ENCODE_DEVICE}@gpu"),
        ])),
        VideoEncoder::Amf => Ok(init_args(&[format!(
            "d3d11va={ENCODE_DEVICE}:{}",
            adapter?.index
        )])),
        VideoEncoder::Vulkan => encodes_hevc
            .then(|| init_args(&[format!("vulkan={ENCODE_DEVICE}:{}", gpu.index)]))
            .ok_or_else(|| NO_VULKAN_ENCODE.to_owned()),
        // TODO: Quick Sync's, VA-API's and VideoToolbox's devices
        VideoEncoder::Cpu
        | VideoEncoder::Qsv
        | VideoEncoder::Vaapi
        | VideoEncoder::VideoToolbox => {
            return None;
        }
    };

    Some(Candidate { encoder, init })
}

/// `-init_hw_device` before each of `devices`
fn init_args(devices: &[String]) -> Vec<String> {
    (devices.iter())
        .flat_map(|device| ["-init_hw_device".to_owned(), device.clone()])
        .collect()
}

/// Runs the one-frame trial of `encoder` on the device `init` opens.
/// `Err` holds why it failed. A failed trial whose log names no reason
/// runs once more without `-profile`. Given the profile, AMD's Vulkan
/// driver logs no line that says why
pub(super) fn trial(
    ffmpeg: &Path,
    encoder: VideoEncoder,
    init: &[String],
    cancel: &AtomicBool,
) -> Result<(), String> {
    let ffmpeg_encoder =
        (encoder.ffmpeg_encoder(VideoCodec::Hevc)).expect("every GPU encoder encodes HEVC");
    let Some(run) = run_probe(ffmpeg, &trial_args(encoder, init, true), cancel) else {
        return Err(TRIAL_STOPPED.to_owned());
    };
    if run.succeeded {
        return Ok(());
    }

    if let Some(reason) = trial_reason(&run.log, ffmpeg_encoder) {
        return Err(reason);
    }

    let rerun = run_probe(ffmpeg, &trial_args(encoder, init, false), cancel);
    let reason = rerun.and_then(|run| trial_reason(&run.log, ffmpeg_encoder));

    Err(reason.unwrap_or_else(|| format!("{ffmpeg_encoder} failed to open")))
}

/// The arguments of the trial of `encoder` on the device that `init`
/// opens. The trial encodes one 10-bit frame into nothing, at the
/// encoder's start and its default preset. `with_profile` says whether the
/// encoder is given its profile
fn trial_args(encoder: VideoEncoder, init: &[String], with_profile: bool) -> Vec<OsString> {
    let codec = VideoCodec::Hevc;
    let ten_bit = true;
    let encode = VideoEncode {
        codec,
        encoder,
        quality: encoder.quality_scale(codec).start,
        preset: encoder.default_preset(codec),
        crop: None,
        scale: None,
        fel: None,
    };
    let mut encoding = encoder_args(encode, ten_bit, 0);
    if !with_profile && let Some(at) = encoding.iter().position(|arg| arg == "-profile:v:0") {
        encoding.drain(at..at + 2);
    }

    let mut args: Vec<OsString> = ["-v", "level+warning"].map(OsString::from).into();
    args.extend(device_args(encoder, init));
    let input = ["-f", "lavfi", "-i", TRIAL_PICTURE, "-frames:v", "1"];
    args.extend(input.map(OsString::from));
    args.extend(encoding.into_iter().map(OsString::from));
    let filters = gpu_frame_filters(encoder, ten_bit).join(",");
    args.extend(["-filter:v:0".into(), filters.into()]);
    args.extend(["-f", "null", "-"].map(OsString::from));

    args
}

/// Why a trial failed, from its log at `level+warning`. The reason is the
/// first error line of `ffmpeg_encoder` or of a hardware device. It starts
/// with the encoder's last warning before that line, when there is one. A
/// line of an output stream, a filter or an output names more than one
/// context or another one, and says nothing. `None` when the log has no
/// such line
fn trial_reason(log: &str, ffmpeg_encoder: &str) -> Option<String> {
    let mut warning = None;
    for line in log.lines().filter_map(LogLine::parse) {
        let own = line.contexts == [ffmpeg_encoder];
        let device = matches!(line.contexts[..], [context] if DEVICE_CONTEXTS.contains(&context));
        let message = line.message.trim().trim_end_matches('.');
        match line.level {
            "warning" if own => warning = Some(message),
            "error" | "fatal" if own || device => {
                return Some(match warning {
                    Some(warning) => format!("{warning}. {message}"),
                    None => message.to_owned(),
                });
            }
            _ => {}
        }
    }

    None
}

/// The Direct3D 11 adapters that DXGI lists and that open. Microsoft's
/// Basic Render Driver is left out. The walk ends at the first index that
/// names no adapter
pub(super) fn d3d11_adapters(ffmpeg: &Path, cancel: &AtomicBool) -> Vec<D3d11Adapter> {
    let mut adapters = Vec::new();
    for index in 0..MOST_D3D11_ADAPTERS {
        let device = format!("d3d11va=dx:{index}");
        let Some(run) = run_probe(ffmpeg, &blank_frame_args(&device, "level+info"), cancel) else {
            break;
        };
        // past the last adapter, ffmpeg opens the default one and names none
        let Some((vendor_id, device_id)) = d3d11_ids_of_log(&run.log) else {
            break;
        };

        if run.succeeded && vendor_id != MICROSOFT_VENDOR_ID {
            adapters.push(D3d11Adapter {
                index,
                vendor_id,
                device_id,
            });
        }
    }

    adapters
}

/// The PCI vendor and device ids of the adapter a Direct3D 11 log opened:
/// `Using device 10de:2204 (NVIDIA GeForce RTX 3090).`
fn d3d11_ids_of_log(log: &str) -> Option<(u16, u16)> {
    log.lines()
        .filter(|line| line.starts_with("[D3D11VA @ "))
        .find_map(|line| {
            let (_, ids) = line.split_once("Using device ")?;
            let (vendor_id, rest) = ids.split_once(':')?;
            let (device_id, _) = rest.split_once(' ')?;
            let hex = |id| u16::from_str_radix(id, 16).ok();
            Some((hex(vendor_id)?, hex(device_id)?))
        })
}

/// The Direct3D 11 adapter of each GPU of `gpus`, by PCI device id. GPUs
/// of one device id pair with its adapters in listing order
pub(super) fn paired_adapters(
    gpus: &[VulkanGpu],
    adapters: &[D3d11Adapter],
) -> Vec<Option<D3d11Adapter>> {
    (gpus.iter().enumerate())
        .map(|(at, gpu)| {
            let same_id = |other: &&VulkanGpu| other.device_id == gpu.device_id;
            let earlier = gpus[..at].iter().filter(same_id).count();
            (adapters.iter())
                .filter(|adapter| adapter.device_id == gpu.device_id)
                .nth(earlier)
                .copied()
        })
        .collect()
}

/// Whether `encoder` is made by the GPU's vendor, `vendor_id`, or is a
/// common API. `None` is a vendor the survey does not know. Only a common
/// API fits it
pub(super) fn encoder_fits_vendor(encoder: VideoEncoder, vendor_id: Option<u16>) -> bool {
    match encoder {
        VideoEncoder::Cpu | VideoEncoder::Vulkan | VideoEncoder::VideoToolbox => true,
        VideoEncoder::Nvenc => vendor_id == Some(NVIDIA_VENDOR_ID),
        VideoEncoder::Amf => vendor_id == Some(AMD_VENDOR_ID),
        VideoEncoder::Qsv => vendor_id == Some(INTEL_VENDOR_ID),
        VideoEncoder::Vaapi => matches!(vendor_id, Some(AMD_VENDOR_ID | INTEL_VENDOR_ID)),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::gpu;
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::strs;

    /// The lines of ffmpeg 8.1's trial of NVENC on an AMD iGPU, at
    /// `level+warning`, without those of the encode's set-up
    const NVENC_ON_AMD: &str = "\
[CUDA @ 000001b15c30e440] [error] Could not derive CUDA device.
[warning] There are 2 hardware devices. device enc of type cuda is picked for filters by default. Set hardware device explicitly with the filter_hw_device option if device enc is not usable for filters.
[hevc_nvenc @ 000001b1a5d0f080] [error] OpenEncodeSessionEx failed: invalid ptr (6): (no details)
[vost#0:0/hevc_nvenc @ 000001b1a5d0ee00] [enc:hevc_nvenc @ 000001b1a5d0dfc0] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
";

    /// ffmpeg 8.1's trial of AMF on the RTX 3090's Direct3D 11 adapter
    const AMF_ON_NVIDIA: &str = "\
[D3D11VA @ 0000028317c9af40] [error] AMF failed to initialise on the given D3D11 device: 4.
[hevc_amf @ 000002839e44cfc0] [error] Failed to create derived AMF device context: No such device
[vf#0:0 @ 000002839e5635c0] [error] Error sending frames to consumers: No such device
";

    /// ffmpeg 8.1's trial of Vulkan on an AMD iGPU whose driver has no
    /// 10-bit HEVC encode, given `-profile:v main10`
    const VULKAN_MAIN10_REFUSED: &str = "\
[vost#0:0/hevc_vulkan @ 0000017cb020e440] [enc:hevc_vulkan @ 0000017c67243200] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
[vf#0:0 @ 0000017cb020ea40] [error] Error sending frames to consumers: Generic error in an external library
[out#0/null @ 0000017c67249f40] [error] Nothing was written into output file, because at least one of its streams received no packets.
";

    /// ffmpeg 8.1's trial of Vulkan on an AMD iGPU whose driver has no
    /// 10-bit HEVC encode, without `-profile`
    const VULKAN_REFUSED: &str = "\
[hevc_vulkan @ 00000196c9bde640] [error] No supported profiles for given format
[vost#0:0/hevc_vulkan @ 00000196c9bde3c0] [enc:hevc_vulkan @ 00000196c0d9d6c0] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
";

    /// ffmpeg 8.1's trial of NVENC with a 4:2:2 picture. The warning says
    /// why
    const NVENC_REFUSED_422: &str = "\
[hevc_nvenc @ 00000200204c2040] [warning] YUV422P not supported
[hevc_nvenc @ 00000200204c2040] [fatal] No capable devices found
";

    fn adapter(index: usize, vendor_id: u16, device_id: u16) -> D3d11Adapter {
        D3d11Adapter {
            index,
            vendor_id,
            device_id,
        }
    }

    #[test]
    fn a_trial_fails_for_the_reason_its_encoder_or_its_device_gives() {
        let reason = |log| trial_reason(log, "hevc_nvenc");
        assert_eq!(
            reason(NVENC_ON_AMD).as_deref(),
            Some("Could not derive CUDA device")
        );
        assert_eq!(
            reason(NVENC_REFUSED_422).as_deref(),
            Some("YUV422P not supported. No capable devices found")
        );
        assert_eq!(
            trial_reason(AMF_ON_NVIDIA, "hevc_amf").as_deref(),
            Some("AMF failed to initialise on the given D3D11 device: 4")
        );

        // the lines of the output stream, the filter and the output say
        // nothing
        assert_eq!(trial_reason(VULKAN_MAIN10_REFUSED, "hevc_vulkan"), None);
        assert_eq!(
            trial_reason(VULKAN_REFUSED, "hevc_vulkan").as_deref(),
            Some("No supported profiles for given format")
        );
    }

    #[test]
    fn a_trial_encodes_one_frame_on_its_device_at_the_encoders_start() {
        let init = init_args(&["vulkan=enc:1".to_owned()]);
        let args =
            |with_profile| strs(&trial_args(VideoEncoder::Vulkan, &init, with_profile)).join(" ");
        assert_eq!(
            args(true),
            "-v level+warning -init_hw_device vulkan=enc:1 -filter_hw_device enc \
             -f lavfi -i color=c=gray:s=640x384:d=0.04 -frames:v 1 \
             -c:v:0 hevc_vulkan -rc_mode:v:0 cqp -qp:v:0 16 -quality:v:0 0 -tune:v:0 hq \
             -profile:v:0 main10 -filter:v:0 format=p010le,hwupload -f null -"
        );
        assert!(!args(false).contains("-profile"));

        // NVENC at its start and its default preset
        let nvenc = trial_args(VideoEncoder::Nvenc, &[], true);
        let nvenc = strs(&nvenc);
        assert!(nvenc.windows(2).any(|pair| pair == ["-cq:v:0", "22"]));
        assert!(nvenc.windows(2).any(|pair| pair == ["-preset:v:0", "p7"]));
    }

    #[test]
    fn each_platform_tries_its_own_encoders() {
        let rtx = gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204);
        let its_adapter = Some(adapter(3, NVIDIA_VENDOR_ID, 0x2204));
        let tried =
            |platform, encodes_hevc, adapter| candidates(platform, &rtx, encodes_hevc, adapter);
        let encoders = |candidates: &[Candidate]| {
            (candidates.iter())
                .map(|candidate| candidate.encoder)
                .collect::<Vec<_>>()
        };
        let init = |args: &[&str]| Ok(args.iter().map(|arg| arg.to_string()).collect());

        let windows = tried(Platform::Windows, true, its_adapter);
        let inits: Vec<_> = windows
            .iter()
            .map(|candidate| candidate.init.clone())
            .collect();
        assert_eq!(
            encoders(&windows),
            [VideoEncoder::Nvenc, VideoEncoder::Amf, VideoEncoder::Vulkan]
        );
        assert_eq!(
            inits,
            [
                init(&[
                    "-init_hw_device",
                    "vulkan=gpu:0",
                    "-init_hw_device",
                    "cuda=enc@gpu"
                ]),
                init(&["-init_hw_device", "d3d11va=enc:3"]),
                init(&["-init_hw_device", "vulkan=enc:0"]),
            ]
        );
        // a GPU without an adapter gets no AMF. A GPU whose Vulkan has no
        // HEVC encode gets no Vulkan trial
        let windows = tried(Platform::Windows, false, None);
        assert_eq!(
            encoders(&windows),
            [VideoEncoder::Nvenc, VideoEncoder::Vulkan]
        );
        assert_eq!(windows[1].init, Err(NO_VULKAN_ENCODE.to_owned()));

        let linux = tried(Platform::Linux, true, None);
        assert_eq!(
            encoders(&linux),
            [VideoEncoder::Nvenc, VideoEncoder::Vulkan]
        );
        assert!(tried(Platform::MacOs, true, None).is_empty());
    }

    #[test]
    fn a_direct3d_adapter_is_named_by_its_vendor_and_device() {
        let log = "\
[D3D11VA @ 0000023c2488fb80] [verbose] Selecting d3d11va adapter 0
[D3D11VA @ 0000023c2488fb80] [info] Using device 10de:2204 (NVIDIA GeForce RTX 3090).
";
        assert_eq!(d3d11_ids_of_log(log), Some((NVIDIA_VENDOR_ID, 0x2204)));
        let render_driver = "[D3D11VA @ 000002bb03511cc0] [info] Using device 1414:008c (Microsoft Basic Render Driver).";
        assert_eq!(
            d3d11_ids_of_log(render_driver),
            Some((MICROSOFT_VENDOR_ID, 0x008c))
        );
        // past the last adapter
        let past = "[D3D11VA @ 0000029be9820980] [verbose] Selecting d3d11va adapter 3";
        assert_eq!(d3d11_ids_of_log(past), None);
    }

    #[test]
    fn gpus_pair_with_adapters_by_device_id_and_twins_by_order() {
        let gpus = [
            gpu(0, "GPU X", true, 0x1111),
            gpu(1, "iGPU", false, 0x2222),
            gpu(2, "GPU X #2", true, 0x1111),
        ];
        let adapters = [
            adapter(0, AMD_VENDOR_ID, 0x2222),
            adapter(1, NVIDIA_VENDOR_ID, 0x1111),
            adapter(2, NVIDIA_VENDOR_ID, 0x1111),
        ];
        let indices: Vec<Option<usize>> = (paired_adapters(&gpus, &adapters).into_iter())
            .map(|adapter| adapter.map(|adapter| adapter.index))
            .collect();
        assert_eq!(indices, [Some(1), Some(0), Some(2)]);
        assert_eq!(paired_adapters(&gpus, &[]), [None, None, None]);
    }

    /// This machine's listing: an integrated AMD GPU, then an RTX 3090
    pub(crate) fn amd_and_nvidia() -> [VulkanGpu; 2] {
        [
            gpu(0, "AMD Radeon(TM) Graphics", false, 0x164e),
            gpu(1, "NVIDIA GeForce RTX 3090", true, 0x2204),
        ]
    }

    #[test]
    fn an_encoder_encodes_by_default_on_the_first_discrete_gpu_it_passed_on() {
        let gpus = amd_and_nvidia();
        let tried_gpus = vec![
            TriedGpu {
                index: 0,
                decodes_hevc: true,
                vendor_id: Some(AMD_VENDOR_ID),
                passed: vec![VideoEncoder::Amf, VideoEncoder::Vulkan],
                refused: vec![(
                    VideoEncoder::Nvenc,
                    "Could not derive CUDA device".to_owned(),
                )],
            },
            TriedGpu {
                index: 1,
                decodes_hevc: true,
                vendor_id: Some(NVIDIA_VENDOR_ID),
                passed: vec![VideoEncoder::Nvenc, VideoEncoder::Vulkan],
                refused: vec![(
                    VideoEncoder::Amf,
                    "AMF failed to initialise on the given D3D11 device: 4".to_owned(),
                )],
            },
        ];
        let devices = devices_of(&gpus, tried_gpus);

        let encode: Vec<(&str, VideoEncoder, bool)> = (devices.encode.iter())
            .map(|device| {
                let gpu = device.gpu.as_deref().unwrap();
                (gpu, device.encoder, device.encodes_by_default)
            })
            .collect();
        assert_eq!(
            encode,
            [
                ("AMD Radeon(TM) Graphics", VideoEncoder::Amf, true),
                ("AMD Radeon(TM) Graphics", VideoEncoder::Vulkan, false),
                ("NVIDIA GeForce RTX 3090", VideoEncoder::Nvenc, true),
                ("NVIDIA GeForce RTX 3090", VideoEncoder::Vulkan, true),
            ]
        );
        // NVENC on an AMD GPU and AMF on an NVIDIA GPU are no refusals a
        // driver could lift
        let refused: Vec<(VideoEncoder, bool)> = (devices.refused.iter())
            .map(|refused| (refused.encoder, refused.encoder_fits_gpu))
            .collect();
        assert_eq!(
            refused,
            [(VideoEncoder::Nvenc, false), (VideoEncoder::Amf, false)]
        );
        let decode_names: Vec<(&str, bool)> = (devices.decode_gpus.iter())
            .map(|gpu| (gpu.name.as_str(), gpu.decodes_by_default))
            .collect();
        assert_eq!(
            decode_names,
            [
                ("AMD Radeon(TM) Graphics", false),
                ("NVIDIA GeForce RTX 3090", true)
            ]
        );
    }

    #[test]
    fn an_encoder_fits_its_vendors_gpus_and_a_common_api_every_gpu() {
        assert!(encoder_fits_vendor(
            VideoEncoder::Nvenc,
            Some(NVIDIA_VENDOR_ID)
        ));
        assert!(!encoder_fits_vendor(
            VideoEncoder::Nvenc,
            Some(AMD_VENDOR_ID)
        ));
        assert!(encoder_fits_vendor(
            VideoEncoder::Vaapi,
            Some(INTEL_VENDOR_ID)
        ));
        assert!(encoder_fits_vendor(VideoEncoder::Vulkan, None));
        assert!(!encoder_fits_vendor(VideoEncoder::Amf, None));
    }

    /// Runs on a GPU. `REMUXKIT_GPU_ENCODERS` names the encoders this
    /// machine has, such as `nvenc,vulkan,amf`. The survey lists each
    #[test]
    #[ignore = "needs a GPU"]
    fn gpu_the_survey_lists_the_encoders_this_machine_has() {
        let expected = crate::testing::gpu_encoders();
        let _gpu = crate::testing::gpu_lock();
        let ffmpeg = crate::testing::dev_tool("ffmpeg").expect("ffmpeg in tools/");
        let devices = survey_devices(&ffmpeg, &AtomicBool::new(false));

        for encoder in expected {
            let listed = devices
                .encode
                .iter()
                .any(|device| device.encoder == encoder);
            assert!(listed, "{encoder:?} is not listed: {devices:#?}");
        }
    }
}
