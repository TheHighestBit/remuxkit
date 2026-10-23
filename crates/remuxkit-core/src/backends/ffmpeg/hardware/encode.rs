use std::ffi::OsString;
use std::sync::atomic::AtomicBool;
use std::thread;

use super::decode::{
    decode_gpus, platform_decoder_refusal, tried_platform_decoder_refusal, vulkan_decode_refusal,
};
use super::platform_devices::{
    AMD_VENDOR_ID, INTEL_VENDOR_ID, NVIDIA_VENDOR_ID, PlatformDevice, gpu_vendor_id,
    missing_libva_reason, render_node_paths,
};
use super::{ListedGpu, Platform, VulkanProbe, default_gpu, list_gpus, read_gpu_probe, run_probe};
use crate::backends::ffmpeg::log::LogLine;
use crate::backends::ffmpeg::video_encoder_args::{
    ENCODE_DEVICE, device_args, encoder_args, gpu_frame_filters,
};
use crate::spec::{QualityScale, VideoCodec, VideoEncode, VideoEncoder};
use crate::tools::{Devices, EncodeDevice, RefusedDecodeGpu, RefusedEncode, ToolProgram};

/// One gray frame of 640 by 384 pixels, the trial's picture. 640 is a
/// multiple of 64, RADV's HEVC width alignment. RADV's largest minimum
/// size is 384 by 128 pixels
const TRIAL_PICTURE: &str = "color=c=gray:s=640x384:d=0.04";

/// The contexts of ffmpeg's hardware devices. Their error lines say why a
/// trial failed
const DEVICE_CONTEXTS: [&str; 6] = [
    "CUDA",
    "D3D11VA",
    "QSV",
    "VAAPI",
    "AVHWDeviceContext",
    "Vulkan",
];

/// The reason of a GPU whose Vulkan lacks what ffmpeg encodes HEVC with.
/// No trial runs on it
const NO_VULKAN_ENCODE: &str = "no Vulkan HEVC encode in this driver";

/// The reason of a trial whose ffmpeg did not start, outlasted
/// `PROBE_TIMEOUT` or was cancelled
const TRIAL_STOPPED: &str = "the trial did not finish";

/// What a trial that passed read from its log
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PassedTrial {
    /// How many quality levels the GPU's Vulkan encode has. `None` for
    /// another encoder
    pub(super) vulkan_quality_levels: Option<u8>,
}

/// One encoder on one GPU, as a trial runs it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    encoder: VideoEncoder,
    /// The `-init_hw_device` arguments that open the device. `Err` holds
    /// why no trial runs
    pub(super) init: Result<Vec<String>, String>,
}

/// What ffmpeg's Vulkan listing says of a GPU's HEVC encode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VulkanEncode {
    /// ffmpeg's Vulkan does not list the GPU
    Unlisted,
    /// The GPU is in ffmpeg's Vulkan listing
    Listed {
        /// Whether the GPU's Vulkan has what ffmpeg encodes HEVC with
        encodes_hevc: bool,
    },
}

/// What the survey found on one GPU
#[derive(Debug, Clone, PartialEq, Eq)]
struct TriedGpu {
    /// The GPU's number, as `ListedGpu::index` gives it
    index: usize,
    /// Whether the GPU's Vulkan has what HEVC is decoded with
    decodes_hevc: bool,
    /// Why that Vulkan does not decode HEVC here, as its decode trial gave
    /// wrong frames
    decode_refusal: Option<&'static str>,
    /// The PCI vendor id, from the GPU's device, else from its name
    vendor_id: Option<u16>,
    /// The encoders whose trial passed
    passed: Vec<VideoEncoder>,
    /// The encoders that cannot encode on it, each with the reason
    refused: Vec<(VideoEncoder, String)>,
}

/// What this machine decodes and encodes on. The survey lists the GPUs as
/// `list_gpus` does, each with its device in the platform's own device
/// space. It then runs a one-frame trial of each encoder on each GPU. A GPU
/// whose Vulkan has what HEVC is decoded with also decodes a two-frame
/// 10-bit trial clip. Each GPU is tried on a thread of its own. The
/// encoders of one GPU are tried in turn. Where no GPU decodes by default,
/// the platform's own decoder decodes the trial clip too. On macOS the
/// survey lists no GPU. It runs VideoToolbox's trials alone. Once `cancel`
/// is set, a running probe stops and counts as failed
pub(crate) fn survey_devices(ffmpeg: &ToolProgram, cancel: &AtomicBool) -> Devices {
    let platform = Platform::current();
    if platform == Platform::MacOs {
        let encoder = VideoEncoder::VideoToolbox;
        let outcome = trial(ffmpeg, encoder, &[], cancel).map(|_| ());
        let mut devices = videotoolbox_devices(outcome);
        devices.platform_decoder_refusal =
            tried_platform_decoder_refusal(ffmpeg, cancel).map(str::to_owned);
        return devices;
    }

    let listing = list_gpus(platform, ffmpeg, cancel);
    let tried_gpus = thread::scope(|scope| {
        let listing = &listing;
        let running: Vec<_> = (listing.gpus.iter().zip(&listing.devices))
            .map(|(gpu, device)| {
                let (vulkan, device) = (listing.vulkan_probe_of(gpu), device.as_ref());
                scope.spawn(move || tried_gpu(platform, ffmpeg, vulkan, gpu, device, cancel))
            })
            .collect();

        (running.into_iter())
            .map(|thread| thread.join().expect("a GPU's trials do not panic"))
            .collect()
    });

    let mut devices = devices_of(&listing.gpus, tried_gpus);
    // with no GPU listed, no GPU can carry the refusal. A render node shows
    // that the machine has one
    if listing.gpus.is_empty() && !render_node_paths().is_empty() {
        let refused = libva_refusals_without_gpu(platform, missing_libva_reason());
        devices.refused.extend(refused);
    }

    let decodes_by_default = (devices.decode_gpus.iter()).any(|gpu| gpu.decodes_by_default);
    let platform_refusal = match decodes_by_default {
        true => platform_decoder_refusal(),
        false => tried_platform_decoder_refusal(ffmpeg, cancel),
    };
    devices.platform_decoder_refusal = platform_refusal.map(str::to_owned);
    devices
}

/// What the survey finds on `gpu` on `platform`. `vulkan` is the Vulkan
/// probe whose list holds `gpu`. It is `None` for a GPU of the platform's
/// own device space. `device` is the GPU's device in the platform's own
/// device space. The GPU's vendor is the device's, else the vendor in the
/// GPU's name
fn tried_gpu(
    platform: Platform,
    ffmpeg: &ToolProgram,
    vulkan: Option<&VulkanProbe>,
    gpu: &ListedGpu,
    device: Option<&PlatformDevice>,
    cancel: &AtomicBool,
) -> TriedGpu {
    let (decodes_hevc, vulkan_encode) = match vulkan {
        Some(vulkan) => {
            let read = |probe: &VulkanProbe| (probe.decodes_hevc, probe.encodes_hevc);
            let read = read_gpu_probe(ffmpeg, vulkan, gpu, cancel, read);
            let (decodes_hevc, encodes_hevc) = read.unwrap_or_default();
            (decodes_hevc, VulkanEncode::Listed { encodes_hevc })
        }
        None => (false, VulkanEncode::Unlisted),
    };
    let decode_refusal = (vulkan.filter(|_| decodes_hevc))
        .and_then(|vulkan| vulkan_decode_refusal(ffmpeg, vulkan, gpu, cancel));
    let mut tried = TriedGpu {
        index: gpu.index,
        decodes_hevc,
        decode_refusal,
        vendor_id: gpu_vendor_id(gpu, device),
        passed: Vec::new(),
        refused: Vec::new(),
    };
    let to_try = candidates(platform, gpu, vulkan_encode, device, missing_libva_reason());
    for Candidate { encoder, init } in to_try {
        match init.and_then(|init| trial(ffmpeg, encoder, &init, cancel)) {
            Ok(_) => tried.passed.push(encoder),
            Err(reason) => tried.refused.push((encoder, reason)),
        }
    }

    tried
}

/// The devices of `gpus`, a listing of `list_gpus`, from what the survey
/// found on each. A GPU decodes when its Vulkan has what HEVC is decoded
/// with, and its trial gave no reason to refuse it. An encoder's default
/// GPU is the first discrete GPU whose trial passed, else the first GPU
/// whose trial passed
fn devices_of(gpus: &[ListedGpu], tried_gpus: Vec<TriedGpu>) -> Devices {
    let found = |gpu: &ListedGpu| tried_gpus.iter().find(|entry| entry.index == gpu.index);
    let decodes = |tried: &TriedGpu| tried.decodes_hevc && tried.decode_refusal.is_none();
    let decode_gpus = decode_gpus(gpus, |gpu| found(gpu).is_some_and(decodes));
    let refused_decode_gpus = (gpus.iter())
        .filter_map(|gpu| {
            let reason = found(gpu)?.decode_refusal?;
            Some(RefusedDecodeGpu {
                name: gpu.name.clone(),
                reason: reason.to_owned(),
            })
        })
        .collect();
    let default_index = |encoder| {
        let passed =
            move |gpu: &&ListedGpu| found(gpu).is_some_and(|t| t.passed.contains(&encoder));
        default_gpu(gpus.iter().filter(passed)).map(|gpu| gpu.index)
    };

    let mut devices = Devices {
        decode_gpus,
        refused_decode_gpus,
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
                quality_scale: device_quality_scale(encoder, tried.vendor_id),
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

/// VA-API and Quick Sync refused on `platform`, naming no GPU.
/// `missing_libva` is the reason libva is missing. Empty with libva
fn libva_refusals_without_gpu(
    platform: Platform,
    missing_libva: Option<&str>,
) -> Vec<RefusedEncode> {
    (platform.gpu_encoders().iter())
        .filter_map(|&encoder| {
            let reason = libva_refusal(platform, encoder, missing_libva)?;
            Some(RefusedEncode {
                gpu: None,
                encoder,
                reason: reason.to_owned(),
                encoder_fits_gpu: true,
            })
        })
        .collect()
}

/// What a Mac encodes on. `outcome` is how VideoToolbox's trial ended.
/// The entry names no GPU, since VideoToolbox picks its own GPU. A refusal
/// has `encoder_fits_gpu` set, since VideoToolbox is the Mac's own API
fn videotoolbox_devices(outcome: Result<(), String>) -> Devices {
    let encoder = VideoEncoder::VideoToolbox;
    let mut devices = Devices::default();
    match outcome {
        Ok(()) => devices.encode.push(EncodeDevice {
            gpu: None,
            encoder,
            codecs: vec![VideoCodec::Hevc],
            quality_scale: encoder.quality_scale(VideoCodec::Hevc),
            encodes_by_default: true,
        }),
        Err(reason) => devices.refused.push(RefusedEncode {
            gpu: None,
            encoder,
            reason,
            encoder_fits_gpu: true,
        }),
    }

    devices
}

/// The encoders the survey tries on `gpu` on `platform`. `vulkan_encode`
/// is what ffmpeg's Vulkan listing says of the GPU's HEVC encode. `device`
/// is the GPU's device in the platform's own device space. With
/// `missing_libva`, the reason libva is missing, VA-API and Quick Sync are
/// refused on Linux
fn candidates(
    platform: Platform,
    gpu: &ListedGpu,
    vulkan_encode: VulkanEncode,
    device: Option<&PlatformDevice>,
    missing_libva: Option<&str>,
) -> Vec<Candidate> {
    (platform.gpu_encoders().iter())
        .filter_map(|&encoder| {
            candidate(encoder, gpu, vulkan_encode, device).or_else(|| {
                let reason = libva_refusal(platform, encoder, missing_libva)?;
                Some(Candidate {
                    encoder,
                    init: Err(reason.to_owned()),
                })
            })
        })
        .collect()
}

/// `encoder` on `gpu`, as a trial runs it. `vulkan_encode` is what
/// ffmpeg's Vulkan listing says of the GPU's HEVC encode. `device` is the
/// GPU's device in the platform's own device space. AMF takes a Direct3D
/// 11 adapter. VA-API takes a render node. Quick Sync takes either. For a
/// GPU that ffmpeg's Vulkan does not list, NVENC opens the GPU's Direct3D
/// 11 adapter or its CUDA device. Vulkan is then no candidate. `None` for
/// an encoder without the device it takes, and for the CPU and
/// VideoToolbox
pub(super) fn candidate(
    encoder: VideoEncoder,
    gpu: &ListedGpu,
    vulkan_encode: VulkanEncode,
    device: Option<&PlatformDevice>,
) -> Option<Candidate> {
    let vulkan_listed = vulkan_encode != VulkanEncode::Unlisted;
    let init = match (encoder, device) {
        // CUDA is derived from the GPU's Vulkan device, by its UUID
        (VideoEncoder::Nvenc, _) if vulkan_listed => Ok(init_args(&[
            format!("vulkan=gpu:{}", gpu.index),
            format!("cuda={ENCODE_DEVICE}@gpu"),
        ])),
        (VideoEncoder::Nvenc | VideoEncoder::Amf, Some(PlatformDevice::D3d11(adapter))) => Ok(
            init_args(&[format!("d3d11va={ENCODE_DEVICE}:{}", adapter.index)]),
        ),
        (VideoEncoder::Nvenc, Some(PlatformDevice::Cuda(cuda))) => {
            Ok(init_args(&[format!("cuda={ENCODE_DEVICE}:{}", cuda.index)]))
        }
        (VideoEncoder::Vulkan, _) => match vulkan_encode {
            VulkanEncode::Unlisted => return None,
            VulkanEncode::Listed { encodes_hevc: true } => Ok(init_args(&[format!(
                "vulkan={ENCODE_DEVICE}:{}",
                gpu.index
            )])),
            VulkanEncode::Listed {
                encodes_hevc: false,
            } => Err(NO_VULKAN_ENCODE.to_owned()),
        },
        (VideoEncoder::Qsv, Some(PlatformDevice::D3d11(adapter))) => Ok(init_args(&[format!(
            "qsv={ENCODE_DEVICE}:hw,child_device={}",
            adapter.index
        )])),
        // Quick Sync on Linux runs on a VA-API device
        (VideoEncoder::Qsv, Some(PlatformDevice::RenderNode(node))) => Ok(init_args(&[
            format!("vaapi=va:{}", node.path),
            format!("qsv={ENCODE_DEVICE}@va"),
        ])),
        (VideoEncoder::Vaapi, Some(PlatformDevice::RenderNode(node))) => {
            Ok(init_args(&[format!("vaapi={ENCODE_DEVICE}:{}", node.path)]))
        }
        (VideoEncoder::Cpu | VideoEncoder::VideoToolbox, _)
        | (VideoEncoder::Nvenc | VideoEncoder::Amf | VideoEncoder::Qsv | VideoEncoder::Vaapi, _) => {
            return None;
        }
    };

    Some(Candidate { encoder, init })
}

/// Why `encoder` does not run on `platform` when libva is missing.
/// `missing_libva` is the reason libva is missing. VA-API and Quick Sync
/// need libva on Linux. ffmpeg opens Quick Sync's device through VA-API
/// there. `candidate` gives neither without libva, since no render node
/// opens. `None` with libva, and for an encoder that needs no libva
pub(super) fn libva_refusal(
    platform: Platform,
    encoder: VideoEncoder,
    missing_libva: Option<&str>,
) -> Option<&str> {
    let needs_libva = matches!(encoder, VideoEncoder::Vaapi | VideoEncoder::Qsv);

    missing_libva.filter(|_| platform == Platform::Linux && needs_libva)
}

/// The scale of `encoder`'s quality for HEVC on a GPU of `vendor_id`.
/// VA-API on an Intel GPU encodes at ICQ, on Quick Sync's scale. Elsewhere
/// it is the encoder's own
fn device_quality_scale(encoder: VideoEncoder, vendor_id: Option<u16>) -> QualityScale {
    match (encoder, vendor_id) {
        (VideoEncoder::Vaapi, Some(INTEL_VENDOR_ID)) => {
            VideoEncoder::Qsv.quality_scale(VideoCodec::Hevc)
        }
        _ => encoder.quality_scale(VideoCodec::Hevc),
    }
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
    ffmpeg: &ToolProgram,
    encoder: VideoEncoder,
    init: &[String],
    cancel: &AtomicBool,
) -> Result<PassedTrial, String> {
    let ffmpeg_encoder =
        (encoder.ffmpeg_encoder(VideoCodec::Hevc)).expect("every GPU encoder encodes HEVC");
    let Some(run) = run_probe(ffmpeg, &trial_args(encoder, init, true), cancel) else {
        return Err(TRIAL_STOPPED.to_owned());
    };
    if run.succeeded {
        return Ok(PassedTrial {
            vulkan_quality_levels: vulkan_quality_levels(&run.log),
        });
    }

    if let Some(reason) = trial_reason(&run.log, ffmpeg_encoder) {
        return Err(reason);
    }

    let rerun = run_probe(ffmpeg, &trial_args(encoder, init, false), cancel);
    let reason = rerun.and_then(|run| trial_reason(&run.log, ffmpeg_encoder));

    Err(reason.unwrap_or_else(|| format!("{ffmpeg_encoder} failed to open")))
}

/// How many quality levels the Vulkan encode of a trial's log has, from
/// its verbose line `Encoder max quality: 7`. `None` when the log has no
/// such line
fn vulkan_quality_levels(log: &str) -> Option<u8> {
    (log.lines().filter_map(LogLine::parse))
        .filter(|line| line.contexts == ["hevc_vulkan"])
        .find_map(|line| line.message.trim().strip_prefix("Encoder max quality: "))
        .and_then(|levels| levels.trim().parse().ok())
}

/// The arguments of the trial of `encoder` on the device that `init`
/// opens. The trial encodes one 10-bit frame into nothing, at the
/// encoder's start and its default preset. `with_profile` says whether the
/// encoder is given its profile. Vulkan's trial logs at `verbose`. Only
/// that level prints its quality levels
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
    // AMF picks its own level for a frame no player reads
    let mut encoding = encoder_args(encode, ten_bit, None, 0);
    if !with_profile && let Some(at) = encoding.iter().position(|arg| arg == "-profile:v:0") {
        encoding.drain(at..at + 2);
    }

    let level = match encoder {
        VideoEncoder::Vulkan => "level+verbose",
        _ => "level+warning",
    };
    let mut args: Vec<OsString> = ["-v", level].map(OsString::from).into();
    args.extend(device_args(encoder, init));
    let input = ["-f", "lavfi", "-i", TRIAL_PICTURE, "-frames:v", "1"];
    args.extend(input.map(OsString::from));
    args.extend(encoding.into_iter().map(OsString::from));
    let filters = gpu_frame_filters(encoder, ten_bit).join(",");
    args.extend(["-filter:v:0".into(), filters.into()]);
    args.extend(["-f", "null", "-"].map(OsString::from));

    args
}

/// Why a trial failed, from its log. Each line of the log carries its
/// level. The reason is the first error line of `ffmpeg_encoder` or of a
/// hardware device. It starts with the encoder's last warning before that
/// line, when there is one. A line of an output stream, a filter or an
/// output names more than one context or another one, and says nothing.
/// `None` when the log has no such line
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
    use super::super::platform_devices::tests::{
        adapter, cuda, intel_node, intel_node_without_vulkan,
    };
    use super::super::tests::gpu;
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::strs;

    /// A GPU of ffmpeg's Vulkan listing whose Vulkan encodes HEVC
    const ENCODES_HEVC: VulkanEncode = VulkanEncode::Listed { encodes_hevc: true };

    /// A GPU of ffmpeg's Vulkan listing whose Vulkan does not encode HEVC
    const NO_HEVC_ENCODE: VulkanEncode = VulkanEncode::Listed {
        encodes_hevc: false,
    };

    /// `missing_libva` on a machine with libva
    const WITH_LIBVA: Option<&str> = None;

    /// `missing_libva` on a machine without libva
    const WITHOUT_LIBVA: Option<&str> = Some("libva-drm.so.2 is not installed");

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
    fn a_vulkan_trial_gives_how_many_quality_levels_its_encode_has() {
        let log = "\
[hevc_vulkan @ 0000021f] [verbose]     Codec header version: 1.0.0 (driver), 1.0.0 (compiled)
[hevc_vulkan @ 0000021f] [verbose]     Encoder max quality: 7
[hevc_vulkan @ 0000021f] [verbose]     Encoder image width alignment: 32
";
        assert_eq!(vulkan_quality_levels(log), Some(7));
        assert_eq!(vulkan_quality_levels(NVENC_REFUSED_422), None);
    }

    #[test]
    fn a_mac_encodes_on_videotoolbox_alone_and_names_no_gpu() {
        let encoder = VideoEncoder::VideoToolbox;
        let passed = Devices {
            encode: vec![EncodeDevice {
                gpu: None,
                encoder,
                codecs: vec![VideoCodec::Hevc],
                quality_scale: encoder.quality_scale(VideoCodec::Hevc),
                encodes_by_default: true,
            }],
            ..Devices::default()
        };
        assert_eq!(videotoolbox_devices(Ok(())), passed);

        let refused = Devices {
            refused: vec![RefusedEncode {
                gpu: None,
                encoder,
                reason: TRIAL_STOPPED.to_owned(),
                encoder_fits_gpu: true,
            }],
            ..Devices::default()
        };
        let outcome = Err(TRIAL_STOPPED.to_owned());
        assert_eq!(videotoolbox_devices(outcome), refused);
    }

    #[test]
    fn a_trial_encodes_one_frame_on_its_device_at_the_encoders_start() {
        let init = init_args(&["vulkan=enc:1".to_owned()]);
        let args =
            |with_profile| strs(&trial_args(VideoEncoder::Vulkan, &init, with_profile)).join(" ");
        assert_eq!(
            args(true),
            "-v level+verbose -init_hw_device vulkan=enc:1 -filter_hw_device enc \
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

    /// `-init_hw_device` before each of `devices`, as a candidate holds them
    fn expected_init(devices: &[&str]) -> Result<Vec<String>, String> {
        let devices: Vec<String> = devices.iter().map(|device| device.to_string()).collect();
        Ok(init_args(&devices))
    }

    /// The encoders of `candidates`, then their `-init_hw_device` arguments
    fn encoders_and_inits(
        candidates: Vec<Candidate>,
    ) -> (Vec<VideoEncoder>, Vec<Result<Vec<String>, String>>) {
        (candidates.into_iter())
            .map(|candidate| (candidate.encoder, candidate.init))
            .unzip()
    }

    #[test]
    fn each_platform_tries_its_own_encoders_on_its_own_devices() {
        let rtx = gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204);
        let its_adapter = PlatformDevice::D3d11(adapter(3, NVIDIA_VENDOR_ID, 0x2204));
        let nvenc = expected_init(&["vulkan=gpu:0", "cuda=enc@gpu"]);

        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Windows,
            &rtx,
            ENCODES_HEVC,
            Some(&its_adapter),
            WITH_LIBVA,
        ));
        assert_eq!(
            encoders,
            [
                VideoEncoder::Nvenc,
                VideoEncoder::Qsv,
                VideoEncoder::Amf,
                VideoEncoder::Vulkan
            ]
        );
        assert_eq!(
            inits,
            [
                nvenc.clone(),
                expected_init(&["qsv=enc:hw,child_device=3"]),
                expected_init(&["d3d11va=enc:3"]),
                expected_init(&["vulkan=enc:0"]),
            ]
        );
        // a GPU without an adapter gets no Quick Sync and no AMF. A GPU
        // whose Vulkan has no HEVC encode gets no Vulkan trial
        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Windows,
            &rtx,
            NO_HEVC_ENCODE,
            None,
            WITH_LIBVA,
        ));
        assert_eq!(encoders, [VideoEncoder::Nvenc, VideoEncoder::Vulkan]);
        assert_eq!(inits[1], Err(NO_VULKAN_ENCODE.to_owned()));

        // Quick Sync on Linux runs on the render node's VA-API device.
        // VA-API comes ahead of it, as Intel's default on Linux
        let arc = gpu(0, "Intel(R) Arc(tm) A770 Graphics (DG2)", true, 0x56a0);
        let node = PlatformDevice::RenderNode(intel_node("/dev/dri/renderD128", 0x56a0));
        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Linux,
            &arc,
            ENCODES_HEVC,
            Some(&node),
            WITH_LIBVA,
        ));
        assert_eq!(
            encoders,
            [
                VideoEncoder::Nvenc,
                VideoEncoder::Vulkan,
                VideoEncoder::Vaapi,
                VideoEncoder::Qsv
            ]
        );
        assert_eq!(
            inits,
            [
                nvenc,
                expected_init(&["vulkan=enc:0"]),
                expected_init(&["vaapi=enc:/dev/dri/renderD128"]),
                expected_init(&["vaapi=va:/dev/dri/renderD128", "qsv=enc@va"]),
            ]
        );
        let (encoders, _) = encoders_and_inits(candidates(
            Platform::Linux,
            &arc,
            ENCODES_HEVC,
            None,
            WITH_LIBVA,
        ));
        assert_eq!(encoders, [VideoEncoder::Nvenc, VideoEncoder::Vulkan]);
        assert!(candidates(Platform::MacOs, &rtx, ENCODES_HEVC, None, WITH_LIBVA).is_empty());
    }

    #[test]
    fn without_libva_va_api_and_quick_sync_are_refused_on_linux() {
        let arc = gpu(0, "Intel(R) Arc(tm) A770 Graphics (DG2)", true, 0x56a0);
        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Linux,
            &arc,
            ENCODES_HEVC,
            None,
            WITHOUT_LIBVA,
        ));
        assert_eq!(
            encoders,
            [
                VideoEncoder::Nvenc,
                VideoEncoder::Vulkan,
                VideoEncoder::Vaapi,
                VideoEncoder::Qsv
            ]
        );
        let refused = Err(WITHOUT_LIBVA.unwrap().to_owned());
        assert_eq!(inits[2..], [refused.clone(), refused]);

        // Quick Sync on Windows opens a Direct3D 11 adapter
        let (encoders, _) = encoders_and_inits(candidates(
            Platform::Windows,
            &arc,
            ENCODES_HEVC,
            None,
            WITHOUT_LIBVA,
        ));
        assert_eq!(encoders, [VideoEncoder::Nvenc, VideoEncoder::Vulkan]);
    }

    #[test]
    fn a_linux_machine_that_lists_no_gpu_refuses_va_api_and_quick_sync_without_naming_a_gpu() {
        let refused = libva_refusals_without_gpu(Platform::Linux, WITHOUT_LIBVA);
        let encoders: Vec<(VideoEncoder, bool)> = (refused.iter())
            .map(|refusal| (refusal.encoder, refusal.gpu.is_none()))
            .collect();
        assert_eq!(
            encoders,
            [(VideoEncoder::Vaapi, true), (VideoEncoder::Qsv, true)]
        );
        assert!(libva_refusals_without_gpu(Platform::Linux, WITH_LIBVA).is_empty());
        assert!(libva_refusals_without_gpu(Platform::Windows, WITHOUT_LIBVA).is_empty());
    }

    #[test]
    fn without_a_vulkan_listing_nvenc_opens_the_gpus_own_device_and_vulkan_has_no_trial() {
        let rtx = gpu(0, "NVIDIA GeForce RTX 3090", false, 0x2204);
        let its_adapter = PlatformDevice::D3d11(adapter(3, NVIDIA_VENDOR_ID, 0x2204));
        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Windows,
            &rtx,
            VulkanEncode::Unlisted,
            Some(&its_adapter),
            WITH_LIBVA,
        ));
        assert_eq!(
            encoders,
            [VideoEncoder::Nvenc, VideoEncoder::Qsv, VideoEncoder::Amf]
        );
        assert_eq!(inits[0], expected_init(&["d3d11va=enc:3"]));

        // on Linux NVENC opens the GPU's CUDA device. Quick Sync and VA-API
        // open its render node
        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Linux,
            &rtx,
            VulkanEncode::Unlisted,
            Some(&PlatformDevice::Cuda(cuda(1, "NVIDIA GeForce RTX 3090"))),
            WITH_LIBVA,
        ));
        assert_eq!(encoders, [VideoEncoder::Nvenc]);
        assert_eq!(inits, [expected_init(&["cuda=enc:1"])]);
        let intel = gpu(0, "Intel(R) Gen Graphics (renderD128)", false, 0x56a0);
        let node = PlatformDevice::RenderNode(intel_node_without_vulkan("/dev/dri/renderD128"));
        let (encoders, inits) = encoders_and_inits(candidates(
            Platform::Linux,
            &intel,
            VulkanEncode::Unlisted,
            Some(&node),
            WITH_LIBVA,
        ));
        assert_eq!(encoders, [VideoEncoder::Vaapi, VideoEncoder::Qsv]);
        assert_eq!(
            inits,
            [
                expected_init(&["vaapi=enc:/dev/dri/renderD128"]),
                expected_init(&["vaapi=va:/dev/dri/renderD128", "qsv=enc@va"]),
            ]
        );
    }

    #[test]
    fn va_api_on_an_intel_gpu_takes_quick_syncs_icq() {
        let hevc = |encoder: VideoEncoder| encoder.quality_scale(VideoCodec::Hevc);
        let on_intel = device_quality_scale(VideoEncoder::Vaapi, Some(INTEL_VENDOR_ID));
        assert_eq!(on_intel, hevc(VideoEncoder::Qsv));
        let on_amd = device_quality_scale(VideoEncoder::Vaapi, Some(AMD_VENDOR_ID));
        assert_eq!(on_amd, hevc(VideoEncoder::Vaapi));
        assert_eq!(
            device_quality_scale(VideoEncoder::Nvenc, Some(NVIDIA_VENDOR_ID)),
            hevc(VideoEncoder::Nvenc)
        );
    }

    /// This machine's listing: an integrated AMD GPU, then an RTX 3090
    pub(crate) fn amd_and_nvidia() -> [ListedGpu; 2] {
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
                decode_refusal: None,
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
                decode_refusal: None,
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
        assert!(devices.refused_decode_gpus.is_empty());
    }

    #[test]
    fn a_gpu_whose_decode_trial_gives_wrong_frames_decodes_nothing_and_says_why() {
        let gpus = amd_and_nvidia();
        let tried = |index, decode_refusal| TriedGpu {
            index,
            decodes_hevc: true,
            decode_refusal,
            vendor_id: None,
            passed: Vec::new(),
            refused: Vec::new(),
        };
        let wrong = "decodes HEVC into wrong frames";
        let devices = devices_of(&gpus, vec![tried(0, None), tried(1, Some(wrong))]);

        // the RTX 3090 would decode by default. The platform's own decoder
        // now does
        let decode_gpus: Vec<(&str, bool)> = (devices.decode_gpus.iter())
            .map(|gpu| (gpu.name.as_str(), gpu.decodes_by_default))
            .collect();
        assert_eq!(decode_gpus, [("AMD Radeon(TM) Graphics", false)]);
        assert_eq!(
            devices.refused_decode_gpus,
            [RefusedDecodeGpu {
                name: "NVIDIA GeForce RTX 3090".to_owned(),
                reason: wrong.to_owned(),
            }]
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
        let ffmpeg = crate::testing::ffmpeg();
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
