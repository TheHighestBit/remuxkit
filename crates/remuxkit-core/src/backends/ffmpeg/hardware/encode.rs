use std::ffi::OsString;
use std::sync::atomic::AtomicBool;
use std::thread;

use super::decode::{decode_gpus, tried_platform_decoder, vulkan_decodes};
use super::platform_devices::{
    AMD_VENDOR_ID, INTEL_VENDOR_ID, NVIDIA_VENDOR_ID, PlatformDevice, gpu_vendor_id,
    missing_libva_reason, render_node_paths,
};
use super::{
    ListedGpu, Platform, ProbeRun, VulkanProbe, default_gpu, list_gpus, read_gpu_probe,
    run_at_once, run_probe,
};
use crate::backends::ffmpeg::log::LogLine;
use crate::backends::ffmpeg::video_encoder_args::{
    ENCODE_DEVICE, device_args, encoder_args, gpu_frame_filters,
};
use crate::spec::{EncoderSettings, QualityScale, VideoCodec, VideoEncode, VideoEncoder};
use crate::tools::{
    DeviceCodec, Devices, EncodeDevice, RefusedCodec, RefusedDecodeGpu, RefusedEncode, ToolProgram,
};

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

/// The first VPL runtime whose Quick Sync writes HDR10's static values
/// into AV1. Before it, ffmpeg's `av1_qsv` leaves them out, and logs
/// nothing
const FIRST_VPL_WRITING_AV1_HDR10: (u16, u16) = (2, 11);

/// How Quick Sync's verbose log names its VPL runtime's version:
/// `Initialize MFX session: implementation version is 2.16`. The line
/// ahead of it, `the required implementation version is 1.3`, names the
/// least version ffmpeg asks for, not the runtime's
const VPL_RUNTIME_LINE: &str = "Initialize MFX session: implementation version is ";

/// The reason of Quick Sync's AV1 when its trial's log names no VPL
/// runtime. Whether the runtime writes HDR10's static values into AV1 is
/// then unknown
const NO_VPL_RUNTIME: &str = "unknown VPL runtime, may not write HDR10 values into AV1";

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
    /// The codecs the GPU's Vulkan decodes here
    decoded_codecs: Vec<VideoCodec>,
    /// The codecs refused on the GPU's Vulkan, each with the reason. Empty
    /// when that Vulkan has no decode extension
    refused_decode_codecs: Vec<RefusedCodec>,
    /// The PCI vendor id, from the GPU's device, else from its name
    vendor_id: Option<u16>,
    /// The encoders whose trial of HEVC passed
    passed: Vec<PassedEncoder>,
    /// The encoders that cannot encode on it, each with the reason
    refused: Vec<(VideoEncoder, String)>,
}

/// An encoder whose trial of HEVC passed on a GPU
#[derive(Debug, Clone, PartialEq, Eq)]
struct PassedEncoder {
    encoder: VideoEncoder,
    /// HEVC, then AV1 where its trial passed
    codecs: Vec<VideoCodec>,
    /// The codecs refused after HEVC's trial passed, each with the reason
    refused_codecs: Vec<RefusedCodec>,
}

/// What this machine decodes and encodes on. The survey lists the GPUs as
/// `list_gpus` does, each with its device in the platform's own device
/// space. It then runs a one-frame trial of each encoder on each GPU, of
/// HEVC, then of AV1 where `av1_trial_allowed` allows it. A GPU whose
/// Vulkan has a decode extension also decodes a short 10-bit trial clip of
/// each codec, each on its own. The GPUs are tried at the same time, and
/// so are the encoders and the codecs of one GPU. The platform's own
/// decoder then decodes the trial clip of each codec that the GPU that
/// decodes by default does not decode. On macOS the survey lists no GPU.
/// It runs VideoToolbox's trials alone. Once `cancel` is set, a running
/// probe stops and counts as failed
pub(crate) fn survey_devices(ffmpeg: &ToolProgram, cancel: &AtomicBool) -> Devices {
    let platform = Platform::current();
    if platform == Platform::MacOs {
        let encoder = VideoEncoder::VideoToolbox;
        let outcome = trial(ffmpeg, encoder, VideoCodec::Hevc, &[], cancel).map(|_| ());
        let mut devices = videotoolbox_devices(outcome);
        devices.platform_decoder = tried_platform_decoder(ffmpeg, &VideoCodec::ALL, cancel);
        return devices;
    }

    let listing = list_gpus(platform, ffmpeg, cancel);
    let to_try = listing.gpus.iter().zip(&listing.devices);
    let tried_gpus = run_at_once(to_try, |(gpu, device)| {
        let vulkan = listing.vulkan_probe_of(gpu);
        tried_gpu(platform, ffmpeg, vulkan, gpu, device.as_ref(), cancel)
    });

    let mut devices = devices_of(&listing.gpus, tried_gpus);
    // with no GPU listed, no GPU can carry the refusal. A render node shows
    // that the machine has one
    if listing.gpus.is_empty() && !render_node_paths().is_empty() {
        let refused = libva_refusals_without_gpu(platform, missing_libva_reason());
        devices.refused.extend(refused);
    }

    let by_default = (devices.decode_gpus.iter()).find(|gpu| gpu.decodes_by_default);
    let left_to_platform: Vec<VideoCodec> = (VideoCodec::ALL.into_iter())
        .filter(|codec| !by_default.is_some_and(|gpu| gpu.codecs.contains(codec)))
        .collect();
    devices.platform_decoder = tried_platform_decoder(ffmpeg, &left_to_platform, cancel);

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
    let (decode_codecs, vulkan_encode) = match vulkan {
        Some(vulkan) => {
            let read = |probe: &VulkanProbe| (probe.decode_codecs.clone(), probe.encodes_hevc);
            let read = read_gpu_probe(ffmpeg, vulkan, gpu, cancel, read);
            let (decode_codecs, encodes_hevc) = read.unwrap_or_default();
            (decode_codecs, VulkanEncode::Listed { encodes_hevc })
        }
        None => (Vec::new(), VulkanEncode::Unlisted),
    };
    let vendor_id = gpu_vendor_id(gpu, device);
    let to_try = candidates(platform, gpu, vulkan_encode, device, missing_libva_reason());
    let run_trial = |encoder, codec, init: &[String]| trial(ffmpeg, encoder, codec, init, cancel);
    let (decodes, (passed, refused)) = thread::scope(|scope| {
        let decodes = scope.spawn(|| match vulkan {
            Some(vulkan) => vulkan_decodes(ffmpeg, vulkan, gpu, &decode_codecs, cancel),
            None => (Vec::new(), Vec::new()),
        });
        let encodes = tried_encoders(platform, vendor_id, to_try, run_trial);

        (decodes.join().expect("a probe does not panic"), encodes)
    });
    let (decoded_codecs, refused_decode_codecs) = decodes;

    TriedGpu {
        index: gpu.index,
        decoded_codecs,
        refused_decode_codecs,
        vendor_id,
        passed,
        refused,
    }
}

/// The encoders of `to_try`, the candidates of one GPU of `vendor_id` on
/// `platform`, that passed, then those refused, each with the reason.
/// `run_trial` runs each trial. The encoders are tried at the same time.
/// An encoder whose trial of HEVC passes is then tried with AV1, where
/// `av1_trial_allowed` allows it. One whose device does not open, or whose
/// HEVC fails, is refused whole, with no other trial
fn tried_encoders(
    platform: Platform,
    vendor_id: Option<u16>,
    to_try: Vec<Candidate>,
    run_trial: impl Fn(VideoEncoder, VideoCodec, &[String]) -> Result<PassedTrial, String> + Sync,
) -> (Vec<PassedEncoder>, Vec<(VideoEncoder, String)>) {
    let tried = run_at_once(to_try, |Candidate { encoder, init }| {
        let hevc = init.and_then(|init| run_trial(encoder, VideoCodec::Hevc, &init).map(|_| init));
        let init = hevc.map_err(|reason| (encoder, reason))?;

        let mut entry = PassedEncoder {
            encoder,
            codecs: vec![VideoCodec::Hevc],
            refused_codecs: Vec::new(),
        };
        if av1_trial_allowed(encoder, platform, vendor_id) {
            match run_trial(encoder, VideoCodec::Av1, &init) {
                Ok(_) => entry.codecs.push(VideoCodec::Av1),
                Err(reason) => entry.refused_codecs.push(RefusedCodec {
                    codec: VideoCodec::Av1,
                    reason,
                }),
            }
        }

        Ok(entry)
    });

    let (mut passed, mut refused) = (Vec::new(), Vec::new());
    for outcome in tried {
        match outcome {
            Ok(entry) => passed.push(entry),
            Err(refusal) => refused.push(refusal),
        }
    }

    (passed, refused)
}

/// Whether the survey tries the AV1 of `encoder` on a GPU of `vendor_id`
/// on `platform`. Only AV1 that remuxkit offers on the platform is tried,
/// on a GPU `av1_fits_vendor` allows
pub(super) fn av1_trial_allowed(
    encoder: VideoEncoder,
    platform: Platform,
    vendor_id: Option<u16>,
) -> bool {
    av1_fits_vendor(encoder, vendor_id) && encoder.offered_on(VideoCodec::Av1, platform)
}

/// Whether the AV1 of `encoder` is tried on a GPU of `vendor_id`, the GPU's
/// PCI vendor id. It is tried on a GPU the encoder fits. VA-API's is tried
/// on an Intel GPU alone, whose driver has AV1's ICQ. No AV1 is tried on a
/// GPU whose vendor is unknown
fn av1_fits_vendor(encoder: VideoEncoder, vendor_id: Option<u16>) -> bool {
    match encoder {
        VideoEncoder::Vaapi => vendor_id == Some(INTEL_VENDOR_ID),
        _ => vendor_id.is_some() && encoder_fits_vendor(encoder, vendor_id),
    }
}

/// The devices of `gpus`, a listing of `list_gpus`, from what the survey
/// found on each. A GPU decodes each codec that its decode checks did not
/// refuse. A GPU with a decode extension that decodes no codec is refused,
/// with each codec's reason. An encoder's default GPU is the first
/// discrete GPU whose trial of HEVC passed, else the first GPU whose trial
/// of HEVC passed
fn devices_of(gpus: &[ListedGpu], tried_gpus: Vec<TriedGpu>) -> Devices {
    let found = |gpu: &ListedGpu| tried_gpus.iter().find(|entry| entry.index == gpu.index);
    let decode_gpus = decode_gpus(gpus, |gpu| {
        let tried = found(gpu)?;
        Some((
            tried.decoded_codecs.clone(),
            tried.refused_decode_codecs.clone(),
        ))
    });
    let refused_decode_gpus = (gpus.iter())
        .filter_map(|gpu| {
            let tried = found(gpu).filter(|tried| tried.decoded_codecs.is_empty())?;
            (!tried.refused_decode_codecs.is_empty()).then(|| RefusedDecodeGpu {
                name: gpu.name.clone(),
                refused_codecs: tried.refused_decode_codecs.clone(),
            })
        })
        .collect();
    let default_index = |encoder| {
        let passed = move |gpu: &&ListedGpu| {
            let passed_on =
                |tried: &TriedGpu| (tried.passed.iter()).any(|passed| passed.encoder == encoder);
            found(gpu).is_some_and(passed_on)
        };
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

        devices.encode.extend(tried.passed.iter().map(|passed| {
            let encoder = passed.encoder;
            let codecs = (passed.codecs.iter()).map(|&codec| DeviceCodec {
                codec,
                quality_scale: device_quality_scale(encoder, codec, tried.vendor_id),
            });
            EncodeDevice {
                gpu: Some(gpu.name.clone()),
                encoder,
                codecs: codecs.collect(),
                refused_codecs: passed.refused_codecs.clone(),
                encodes_by_default: default_index(encoder) == Some(gpu.index),
            }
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
            codecs: vec![DeviceCodec::own(encoder, VideoCodec::Hevc)],
            refused_codecs: Vec::new(),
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

/// The scale of `encoder`'s quality for `codec` on a GPU of `vendor_id`.
/// VA-API's HEVC on an Intel GPU encodes at ICQ, on Quick Sync's scale.
/// Elsewhere it is the encoder's own
fn device_quality_scale(
    encoder: VideoEncoder,
    codec: VideoCodec,
    vendor_id: Option<u16>,
) -> QualityScale {
    match (encoder, codec, vendor_id) {
        (VideoEncoder::Vaapi, VideoCodec::Hevc, Some(INTEL_VENDOR_ID)) => {
            VideoEncoder::Qsv.quality_scale(VideoCodec::Hevc)
        }
        _ => encoder.quality_scale(codec),
    }
}

/// `-init_hw_device` before each of `devices`
fn init_args(devices: &[String]) -> Vec<String> {
    (devices.iter())
        .flat_map(|device| ["-init_hw_device".to_owned(), device.clone()])
        .collect()
}

/// Runs the one-frame trial of `encoder` encoding `codec` on the device
/// `init` opens. `Err` holds why it failed. A failed trial that had a
/// `-profile`, and whose log names no reason, runs once more without it.
/// Given the profile, AMD's Vulkan driver logs no line that says why.
/// Quick Sync's AV1 is refused on a VPL runtime that writes no static
/// HDR10 values into AV1
pub(super) fn trial(
    ffmpeg: &ToolProgram,
    encoder: VideoEncoder,
    codec: VideoCodec,
    init: &[String],
    cancel: &AtomicBool,
) -> Result<PassedTrial, String> {
    trial_with(encoder, codec, init, |args| run_probe(ffmpeg, args, cancel))
}

/// `trial`, with `run` running each of its ffmpeg runs
fn trial_with(
    encoder: VideoEncoder,
    codec: VideoCodec,
    init: &[String],
    mut run: impl FnMut(&[OsString]) -> Option<ProbeRun>,
) -> Result<PassedTrial, String> {
    let ffmpeg_encoder = (encoder.ffmpeg_encoder(codec)).expect("a tried encode has an encoder");
    let args = trial_args(encoder, codec, init, true);
    let Some(first) = run(&args) else {
        return Err(TRIAL_STOPPED.to_owned());
    };
    if first.succeeded {
        if let Some(reason) = vpl_refusal(encoder, codec, &first.log) {
            return Err(reason);
        }
        return Ok(PassedTrial {
            vulkan_quality_levels: vulkan_quality_levels(&first.log),
        });
    }

    if let Some(reason) = trial_reason(&first.log, ffmpeg_encoder) {
        return Err(reason);
    }

    // an encode that takes no profile, as a GPU's AV1, would only run the
    // same arguments again
    let without_profile = trial_args(encoder, codec, init, false);
    let rerun = (without_profile != args)
        .then(|| run(&without_profile))
        .flatten();
    let reason = rerun.and_then(|rerun| trial_reason(&rerun.log, ffmpeg_encoder));

    Err(reason.unwrap_or_else(|| format!("{ffmpeg_encoder} failed to open")))
}

/// Why Quick Sync's AV1 is refused, from the verbose log of a trial that
/// passed: its VPL runtime writes no static HDR10 values into AV1, or the
/// log names no runtime. `None` for another encoder or codec
fn vpl_refusal(encoder: VideoEncoder, codec: VideoCodec, log: &str) -> Option<String> {
    if (encoder, codec) != (VideoEncoder::Qsv, VideoCodec::Av1) {
        return None;
    }

    let Some((major, minor)) = vpl_runtime_version(log) else {
        return Some(NO_VPL_RUNTIME.to_owned());
    };
    let (first_major, first_minor) = FIRST_VPL_WRITING_AV1_HDR10;

    ((major, minor) < (first_major, first_minor)).then(|| {
        format!(
            "the driver's VPL runtime {major}.{minor} is too old for HDR10 in AV1, needs \
             {first_major}.{first_minor}"
        )
    })
}

/// The version of the VPL runtime that Quick Sync's verbose log names,
/// such as `(2, 16)`. The QSV device names it. `None` when the log names
/// none
fn vpl_runtime_version(log: &str) -> Option<(u16, u16)> {
    let version = (log.lines().filter_map(LogLine::parse))
        .filter(|line| line.contexts == ["QSV"])
        .find_map(|line| line.message.trim().strip_prefix(VPL_RUNTIME_LINE))?;
    let (major, minor) = version.trim().split_once('.')?;

    Some((major.parse().ok()?, minor.parse().ok()?))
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

/// The arguments of the trial of `encoder` encoding `codec` on the device
/// that `init` opens. The trial encodes one 10-bit frame into nothing, at
/// the encoder's start and its default preset. `with_profile` says whether
/// the encoder is given its profile. Vulkan's trial and Quick Sync's AV1
/// trial log at `verbose`. Only that level prints Vulkan's quality levels
/// and Quick Sync's VPL runtime
fn trial_args(
    encoder: VideoEncoder,
    codec: VideoCodec,
    init: &[String],
    with_profile: bool,
) -> Vec<OsString> {
    let ten_bit = true;
    let encode = VideoEncode {
        codec,
        encoder,
        settings: EncoderSettings::Simple {
            quality: encoder.quality_scale(codec).start,
            preset: encoder.default_preset(codec),
            parallelism: None,
        },
        crop: None,
        scale: None,
        fel: None,
    };
    // AMF picks its own level for a frame no player reads
    let mut encoding = encoder_args(&encode, ten_bit, None, 0);
    if !with_profile && let Some(at) = encoding.iter().position(|arg| arg == "-profile:v:0") {
        encoding.drain(at..at + 2);
    }

    let level = match (encoder, codec) {
        (VideoEncoder::Vulkan, _) | (VideoEncoder::Qsv, VideoCodec::Av1) => "level+verbose",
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
    use std::sync::Mutex;
    use std::time::Duration;

    use super::super::HardwareApi;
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
                codecs: vec![DeviceCodec::own(encoder, VideoCodec::Hevc)],
                refused_codecs: Vec::new(),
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
        let args = |with_profile| {
            let args = trial_args(VideoEncoder::Vulkan, VideoCodec::Hevc, &init, with_profile);
            strs(&args).join(" ")
        };
        assert_eq!(
            args(true),
            "-v level+verbose -init_hw_device vulkan=enc:1 -filter_hw_device enc \
             -f lavfi -i color=c=gray:s=640x384:d=0.04 -frames:v 1 \
             -c:v:0 hevc_vulkan -profile:v:0 main10 -rc_mode:v:0 cqp -qp:v:0 16 \
             -tune:v:0 hq -filter:v:0 format=p010le,hwupload -f null -"
        );
        assert!(!args(false).contains("-profile"));

        // NVENC at its start and its default preset
        let nvenc = trial_args(VideoEncoder::Nvenc, VideoCodec::Hevc, &[], true);
        let nvenc = strs(&nvenc);
        assert!(nvenc.windows(2).any(|pair| pair == ["-cq:v:0", "22"]));
        assert!(nvenc.windows(2).any(|pair| pair == ["-preset:v:0", "p7"]));
    }

    #[test]
    fn quick_syncs_av1_trial_logs_its_runtime_and_takes_no_profile() {
        let init = init_args(&["qsv=enc:hw,child_device=0".to_owned()]);
        let args = trial_args(VideoEncoder::Qsv, VideoCodec::Av1, &init, true);
        assert_eq!(
            strs(&args).join(" "),
            "-v level+verbose -init_hw_device qsv=enc:hw,child_device=0 \
             -f lavfi -i color=c=gray:s=640x384:d=0.04 -frames:v 1 \
             -c:v:0 av1_qsv -global_quality:v:0 17 -g:v:0 248 \
             -filter:v:0 format=p010le -f null -"
        );
        // Quick Sync's HEVC keeps the level it had
        let hevc = trial_args(VideoEncoder::Qsv, VideoCodec::Hevc, &init, true);
        assert_eq!(strs(&hevc)[..2], ["-v", "level+warning"]);
    }

    /// The first lines of ffmpeg 8.1's verbose trial of Quick Sync's AV1 on
    /// an Arrow Lake GPU. The QSV device names the version ffmpeg asks for,
    /// then the runtime's
    const QSV_AV1_VERBOSE: &str = "\
[QSV @ 0000021DFAE55FC0] [verbose] Defaulting child_device_type to AV_HWDEVICE_TYPE_D3D11VA for oneVPL.Please explicitly set child device type via \"-init_hw_device\" option if needed.
[QSV @ 0000021DFAE55FC0] [verbose] Use Intel(R) oneVPL to create MFX session, API version is 2.17, the required implementation version is 1.3
[QSV @ 0000021DFAE55FC0] [verbose] Initialize MFX session: implementation version is 2.16
[av1_qsv @ 0000021D85816780] [verbose] Use Intel(R) oneVPL to create MFX session with the specified MFX loader
[av1_qsv @ 0000021D85816780] [verbose] Using the intelligent constant quality (ICQ) ratecontrol method
";

    #[test]
    fn quick_syncs_av1_is_refused_on_a_vpl_runtime_that_writes_no_hdr10_into_it() {
        // the runtime's version, not the one ffmpeg asks for
        assert_eq!(vpl_runtime_version(QSV_AV1_VERBOSE), Some((2, 16)));
        assert_eq!(vpl_runtime_version(NVENC_ON_AMD), None);

        let qsv = VideoEncoder::Qsv;
        assert_eq!(vpl_refusal(qsv, VideoCodec::Av1, QSV_AV1_VERBOSE), None);
        let older = QSV_AV1_VERBOSE.replace("version is 2.16", "version is 2.9");
        assert_eq!(
            vpl_refusal(qsv, VideoCodec::Av1, &older).as_deref(),
            Some("the driver's VPL runtime 2.9 is too old for HDR10 in AV1, needs 2.11")
        );
        let first = QSV_AV1_VERBOSE.replace("version is 2.16", "version is 2.11");
        assert_eq!(vpl_refusal(qsv, VideoCodec::Av1, &first), None);
        // Quick Sync's HEVC takes the static values through the pass
        assert_eq!(vpl_refusal(qsv, VideoCodec::Hevc, &older), None);
        // a log that names no runtime cannot vouch for one
        let unnamed = QSV_AV1_VERBOSE.replace("implementation version is 2.16", "");
        assert_eq!(
            vpl_refusal(qsv, VideoCodec::Av1, &unnamed).as_deref(),
            Some(NO_VPL_RUNTIME)
        );

        // a trial that passed on such a runtime is refused
        let passed_on = |log: &str| {
            let passed = ProbeRun {
                succeeded: true,
                crashed: false,
                log: log.to_owned(),
            };
            trial_with(qsv, VideoCodec::Av1, &[], |_| Some(passed.clone()))
        };
        assert!(passed_on(QSV_AV1_VERBOSE).is_ok());
        let refused = passed_on(&older).unwrap_err();
        assert!(refused.contains("VPL runtime 2.9"), "{refused}");
    }

    #[test]
    fn a_failed_trial_runs_again_without_a_profile_only_when_it_had_one() {
        // a log that names no reason
        let failed = ProbeRun {
            succeeded: false,
            crashed: false,
            log: String::new(),
        };
        let runs_of = |encoder, codec| {
            let mut runs = Vec::new();
            let outcome = trial_with(encoder, codec, &[], |args| {
                runs.push(strs(args).contains(&"-profile:v:0"));
                Some(failed.clone())
            });
            (outcome, runs)
        };

        // AMD's Vulkan says why only when it is not given the profile
        let (outcome, runs) = runs_of(VideoEncoder::Vulkan, VideoCodec::Hevc);
        assert_eq!(runs, [true, false]);
        assert_eq!(outcome, Err("hevc_vulkan failed to open".to_owned()));
        // an AV1 trial has no profile to leave out
        let (outcome, runs) = runs_of(VideoEncoder::Qsv, VideoCodec::Av1);
        assert_eq!(runs, [false]);
        assert_eq!(outcome, Err("av1_qsv failed to open".to_owned()));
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
    fn va_apis_hevc_on_an_intel_gpu_takes_quick_syncs_icq_and_each_av1_its_own_scale() {
        let hevc = |encoder: VideoEncoder| encoder.quality_scale(VideoCodec::Hevc);
        let vaapi_hevc =
            |vendor| device_quality_scale(VideoEncoder::Vaapi, VideoCodec::Hevc, vendor);
        assert_eq!(vaapi_hevc(Some(INTEL_VENDOR_ID)), hevc(VideoEncoder::Qsv));
        assert_eq!(vaapi_hevc(Some(AMD_VENDOR_ID)), hevc(VideoEncoder::Vaapi));
        assert_eq!(
            device_quality_scale(
                VideoEncoder::Nvenc,
                VideoCodec::Hevc,
                Some(NVIDIA_VENDOR_ID)
            ),
            hevc(VideoEncoder::Nvenc)
        );

        // each encoder's AV1 is on its own scale
        let av1 = |encoder: VideoEncoder| encoder.quality_scale(VideoCodec::Av1);
        let vaapi_av1 =
            device_quality_scale(VideoEncoder::Vaapi, VideoCodec::Av1, Some(INTEL_VENDOR_ID));
        assert_eq!(vaapi_av1, av1(VideoEncoder::Vaapi));
        assert_eq!(
            device_quality_scale(VideoEncoder::Nvenc, VideoCodec::Av1, Some(NVIDIA_VENDOR_ID)),
            av1(VideoEncoder::Nvenc)
        );
    }

    /// This machine's listing: an integrated AMD GPU, then an RTX 3090
    pub(crate) fn amd_and_nvidia() -> [ListedGpu; 2] {
        [
            gpu(0, "AMD Radeon(TM) Graphics", false, 0x164e),
            gpu(1, "NVIDIA GeForce RTX 3090", true, 0x2204),
        ]
    }

    /// `encoder`, whose trial of HEVC alone passed
    fn passed_hevc(encoder: VideoEncoder) -> PassedEncoder {
        PassedEncoder {
            encoder,
            codecs: vec![VideoCodec::Hevc],
            refused_codecs: Vec::new(),
        }
    }

    /// A candidate of `encoder` whose device opens
    fn opening(encoder: VideoEncoder) -> Candidate {
        Candidate {
            encoder,
            init: Ok(Vec::new()),
        }
    }

    /// What `tried_encoders` gave for one candidate, and the trials it ran
    struct Tried {
        passed: Vec<PassedEncoder>,
        refused: Vec<(VideoEncoder, String)>,
        ran: Vec<(VideoEncoder, VideoCodec)>,
    }

    /// The trials of `candidate` on a GPU of `vendor_id` on `platform`.
    /// Each trial passes, but those of `refusing`
    fn tried_one(
        platform: Platform,
        vendor_id: Option<u16>,
        candidate: Candidate,
        refusing: &[(VideoEncoder, VideoCodec)],
    ) -> Tried {
        let ran = Mutex::new(Vec::new());
        let (passed, refused) =
            tried_encoders(platform, vendor_id, vec![candidate], |encoder, codec, _| {
                ran.lock().unwrap().push((encoder, codec));
                match refusing.contains(&(encoder, codec)) {
                    true => Err(format!("no {codec} here")),
                    false => Ok(PassedTrial::default()),
                }
            });

        Tried {
            passed,
            refused,
            ran: ran.into_inner().unwrap(),
        }
    }

    #[test]
    fn an_encoder_whose_hevc_passes_is_tried_with_av1_where_it_is_offered() {
        let (intel, qsv) = (Some(INTEL_VENDOR_ID), VideoEncoder::Qsv);
        let tried = tried_one(Platform::Windows, intel, opening(qsv), &[]);
        assert_eq!(tried.ran, [(qsv, VideoCodec::Hevc), (qsv, VideoCodec::Av1)]);
        let both = PassedEncoder {
            codecs: vec![VideoCodec::Hevc, VideoCodec::Av1],
            ..passed_hevc(qsv)
        };
        assert_eq!(tried.passed, [both]);
        assert!(tried.refused.is_empty());

        // a GPU without AV1 keeps HEVC, and says why
        let refusing = [(qsv, VideoCodec::Av1)];
        let tried = tried_one(Platform::Windows, intel, opening(qsv), &refusing);
        let hevc_alone = PassedEncoder {
            refused_codecs: vec![RefusedCodec {
                codec: VideoCodec::Av1,
                reason: "no AV1 here".to_owned(),
            }],
            ..passed_hevc(qsv)
        };
        assert_eq!(tried.passed, [hevc_alone]);

        // an encoder refused at HEVC is tried no further
        let refusing = [(qsv, VideoCodec::Hevc)];
        let tried = tried_one(Platform::Windows, intel, opening(qsv), &refusing);
        assert_eq!(tried.ran, [(qsv, VideoCodec::Hevc)]);
        assert!(tried.passed.is_empty());
        assert_eq!(tried.refused, [(qsv, "no HEVC here".to_owned())]);
        // and so is one whose device does not open
        let unopened = Candidate {
            encoder: qsv,
            init: Err("no adapter".to_owned()),
        };
        let tried = tried_one(Platform::Windows, intel, unopened, &[]);
        assert!(tried.ran.is_empty());
        assert_eq!(tried.refused, [(qsv, "no adapter".to_owned())]);
    }

    #[test]
    fn encoders_tried_at_once_are_listed_in_the_order_given() {
        let nvidia = Some(NVIDIA_VENDOR_ID);
        let to_try = [
            VideoEncoder::Nvenc,
            VideoEncoder::Qsv,
            VideoEncoder::Amf,
            VideoEncoder::Vulkan,
        ];
        // the first of the encoders that pass, and of those refused, ends
        // last
        let run_trial = |encoder, codec, _: &[String]| {
            if [VideoEncoder::Nvenc, VideoEncoder::Qsv].contains(&encoder) {
                thread::sleep(Duration::from_millis(50));
            }
            match (encoder, codec) {
                (VideoEncoder::Nvenc | VideoEncoder::Vulkan, VideoCodec::Hevc) => {
                    Ok(PassedTrial::default())
                }
                _ => Err(format!("no {codec} here")),
            }
        };
        let candidates = to_try.map(opening).to_vec();
        let (passed, refused) = tried_encoders(Platform::Windows, nvidia, candidates, run_trial);

        let passed: Vec<VideoEncoder> = passed.iter().map(|entry| entry.encoder).collect();
        assert_eq!(passed, [VideoEncoder::Nvenc, VideoEncoder::Vulkan]);
        let refused: Vec<VideoEncoder> = refused.iter().map(|(encoder, _)| *encoder).collect();
        assert_eq!(refused, [VideoEncoder::Qsv, VideoEncoder::Amf]);
    }

    #[test]
    fn no_av1_is_tried_where_it_is_not_offered_or_on_another_vendors_gpu() {
        let (intel, nvidia, amd) = (
            Some(INTEL_VENDOR_ID),
            Some(NVIDIA_VENDOR_ID),
            Some(AMD_VENDOR_ID),
        );
        // Quick Sync's AV1 is offered on Windows alone. AMF and Vulkan have
        // no AV1 encoder
        let hevc_alone = [
            (Platform::Linux, intel, VideoEncoder::Qsv),
            (Platform::Windows, amd, VideoEncoder::Amf),
            (Platform::Windows, amd, VideoEncoder::Vulkan),
            // a GPU of an unknown vendor
            (Platform::Windows, None, VideoEncoder::Qsv),
        ];
        for (platform, vendor_id, encoder) in hevc_alone {
            let tried = tried_one(platform, vendor_id, opening(encoder), &[]);
            let codecs: Vec<VideoCodec> = tried.ran.into_iter().map(|(_, codec)| codec).collect();
            let context = format!("{encoder:?} of {vendor_id:?} on {platform:?}");
            assert_eq!(codecs, [VideoCodec::Hevc], "{context}");
        }

        // VA-API's AV1 is tried on an Intel GPU alone. An encoder of one
        // vendor tries no AV1 on another's GPU
        assert!(av1_fits_vendor(VideoEncoder::Vaapi, intel));
        assert!(!av1_fits_vendor(VideoEncoder::Vaapi, amd));
        assert!(av1_fits_vendor(VideoEncoder::Qsv, intel));
        assert!(!av1_fits_vendor(VideoEncoder::Qsv, amd));
        assert!(av1_fits_vendor(VideoEncoder::Nvenc, nvidia));
        // a common API too needs the GPU's vendor known
        assert!(av1_fits_vendor(VideoEncoder::Vulkan, amd));
        assert!(!av1_fits_vendor(VideoEncoder::Vulkan, None));
    }

    #[test]
    fn a_device_lists_each_codec_that_passed_on_its_scale_and_each_refused_one() {
        let gpus = [gpu(0, "Intel(R) Graphics", false, 0x7d41)];
        let qsv = PassedEncoder {
            codecs: vec![VideoCodec::Hevc, VideoCodec::Av1],
            ..passed_hevc(VideoEncoder::Qsv)
        };
        let no_icq = RefusedCodec {
            codec: VideoCodec::Av1,
            reason: "no AV1 ICQ".to_owned(),
        };
        let vaapi = PassedEncoder {
            refused_codecs: vec![no_icq.clone()],
            ..passed_hevc(VideoEncoder::Vaapi)
        };
        let tried = TriedGpu {
            index: 0,
            decoded_codecs: VideoCodec::ALL.to_vec(),
            refused_decode_codecs: Vec::new(),
            vendor_id: Some(INTEL_VENDOR_ID),
            passed: vec![qsv, vaapi],
            refused: Vec::new(),
        };
        let devices = devices_of(&gpus, vec![tried]);

        let [qsv, vaapi] = &devices.encode[..] else {
            panic!("two devices: {devices:#?}");
        };
        let quick_sync = |codec| DeviceCodec::own(VideoEncoder::Qsv, codec);
        assert_eq!(
            qsv.codecs,
            [quick_sync(VideoCodec::Hevc), quick_sync(VideoCodec::Av1)]
        );
        assert!(qsv.encodes(VideoCodec::Av1) && qsv.refused_codecs.is_empty());
        // VA-API's HEVC on an Intel GPU is on Quick Sync's scale
        assert_eq!(vaapi.codecs, [quick_sync(VideoCodec::Hevc)]);
        assert_eq!(vaapi.quality_scale(VideoCodec::Av1), None);
        assert_eq!(vaapi.refused_codecs, [no_icq]);
    }

    #[test]
    fn an_encoder_encodes_by_default_on_the_first_discrete_gpu_it_passed_on() {
        let gpus = amd_and_nvidia();
        let tried_gpus = vec![
            TriedGpu {
                index: 0,
                decoded_codecs: VideoCodec::ALL.to_vec(),
                refused_decode_codecs: Vec::new(),
                vendor_id: Some(AMD_VENDOR_ID),
                passed: [VideoEncoder::Amf, VideoEncoder::Vulkan]
                    .map(passed_hevc)
                    .into(),
                refused: vec![(
                    VideoEncoder::Nvenc,
                    "Could not derive CUDA device".to_owned(),
                )],
            },
            TriedGpu {
                index: 1,
                decoded_codecs: VideoCodec::ALL.to_vec(),
                refused_decode_codecs: Vec::new(),
                vendor_id: Some(NVIDIA_VENDOR_ID),
                passed: [VideoEncoder::Nvenc, VideoEncoder::Vulkan]
                    .map(passed_hevc)
                    .into(),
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

    /// What the survey found on the GPU at `index`, which decodes the
    /// codecs `refused` leaves
    fn tried_decoding(index: usize, refused: &[RefusedCodec]) -> TriedGpu {
        let refused_codec =
            |codec: &VideoCodec| refused.iter().any(|refusal| refusal.codec == *codec);
        TriedGpu {
            index,
            decoded_codecs: (VideoCodec::ALL.into_iter())
                .filter(|codec| !refused_codec(codec))
                .collect(),
            refused_decode_codecs: refused.to_vec(),
            vendor_id: None,
            passed: Vec::new(),
            refused: Vec::new(),
        }
    }

    /// `codec`, refused with a made-up reason
    fn refused_codec(codec: VideoCodec) -> RefusedCodec {
        RefusedCodec {
            codec,
            reason: format!("no {codec} here"),
        }
    }

    #[test]
    fn a_gpu_whose_decode_trials_refuse_each_codec_decodes_nothing_and_says_why() {
        let gpus = amd_and_nvidia();
        let refused = VideoCodec::ALL.map(refused_codec);
        let devices = devices_of(
            &gpus,
            vec![tried_decoding(0, &[]), tried_decoding(1, &refused)],
        );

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
                refused_codecs: refused.to_vec(),
            }]
        );
    }

    #[test]
    fn a_gpu_lists_each_codec_it_decodes_and_why_it_decodes_no_other() {
        let gpus = amd_and_nvidia();
        let no_av1 = refused_codec(VideoCodec::Av1);
        let no_hevc = refused_codec(VideoCodec::Hevc);
        let tried_gpus = vec![
            tried_decoding(0, std::slice::from_ref(&no_av1)),
            tried_decoding(1, std::slice::from_ref(&no_hevc)),
        ];
        let devices = devices_of(&gpus, tried_gpus);

        let [amd, nvidia] = &devices.decode_gpus[..] else {
            panic!("two GPUs decode: {devices:#?}");
        };
        assert_eq!(amd.codecs, [VideoCodec::Hevc]);
        assert_eq!(amd.refused_codecs, [no_av1]);
        // a GPU refused for HEVC still decodes AV1, by default
        assert_eq!(nvidia.codecs, [VideoCodec::Av1]);
        assert_eq!(nvidia.refused_codecs, [no_hevc]);
        assert!(nvidia.decodes_by_default);
        assert!(devices.refused_decode_gpus.is_empty());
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
    /// machine has, such as `nvenc,vulkan,amf`. `REMUXKIT_GPU_AV1_ENCODERS`
    /// names those whose AV1 it has, such as `qsv`. The survey lists each
    /// with its codecs. Where `REMUXKIT_GPU_AV1_DECODERS` names Vulkan, a
    /// GPU lists AV1 among the codecs it decodes
    #[test]
    #[ignore = "needs a GPU"]
    fn gpu_the_survey_lists_the_encoders_this_machine_has() {
        let expected = crate::testing::gpu_encoders();
        let expected_av1 = crate::testing::gpu_av1_encoders();
        let vulkan_decodes_av1 = crate::testing::gpu_av1_decoders().contains(&HardwareApi::Vulkan);
        let _gpu = crate::testing::gpu_lock();
        let ffmpeg = crate::testing::ffmpeg();
        let devices = survey_devices(&ffmpeg, &AtomicBool::new(false));

        let encodes = |encoder, codec| {
            (devices.encode.iter()).any(|device| device.encoder == encoder && device.encodes(codec))
        };
        for encoder in expected {
            let listed = encodes(encoder, VideoCodec::Hevc);
            assert!(listed, "{encoder:?} is not listed: {devices:#?}");
        }
        for encoder in expected_av1 {
            let listed = encodes(encoder, VideoCodec::Av1);
            assert!(listed, "{encoder:?}'s AV1 is not listed: {devices:#?}");
        }

        let decodes_av1 =
            (devices.decode_gpus.iter()).any(|gpu| gpu.codecs.contains(&VideoCodec::Av1));
        assert!(
            !vulkan_decodes_av1 || decodes_av1,
            "no GPU decodes AV1: {devices:#?}"
        );
    }
}
