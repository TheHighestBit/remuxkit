use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::encode::{
    Candidate, PassedTrial, VulkanEncode, av1_trial_allowed, candidate, encoder_fits_vendor,
    libva_refusal, trial,
};
use super::platform_devices::{gpu_vendor_id, missing_device, missing_libva_reason};
use super::{ListedGpu, NO_GPU_LISTED, Platform, chosen_gpu, list_gpus, read_gpu_probe};
use crate::backends::ffmpeg::video_encoder_args::device_args;
use crate::job::JobError;
use crate::spec::{CodecEncoder, VideoCodec, VideoEncoder};
use crate::tools::ToolProgram;

/// What encodes a step's picture, once the step has started
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepEncoder {
    /// The arguments ahead of the run's input that open the GPU. Empty for
    /// the CPU
    pub(crate) device_args: Vec<OsString>,
    /// How a job names the encoder: `NVIDIA GeForce RTX 3090 (NVENC)`,
    /// `CPU (x265)`, `VideoToolbox`. A step with two encoders goes by
    /// both: `VideoToolbox, CPU (x265)`
    pub(crate) name: String,
    /// The quality level a Vulkan encode on the GPU runs at when its
    /// arguments give none. `None` leaves such an encode at ffmpeg's
    /// default, level 0
    pub(crate) vulkan_quality_level: Option<u8>,
}

impl StepEncoder {
    /// `args`, a run's arguments, with `-quality` at `vulkan_quality_level`
    /// given to each Vulkan encode that has no `-quality` of its own. A
    /// `-quality` among an encode's arguments is one its parameters gave,
    /// and it stands. An encode's options follow its `-c:v:N` and each
    /// names the same stream
    pub(crate) fn with_vulkan_quality_level(&self, args: &[OsString]) -> Vec<OsString> {
        let mut args = args.to_vec();
        let Some(level) = self.vulkan_quality_level else {
            return args;
        };

        let vulkan_encoders: Vec<&str> = (VideoCodec::ALL.into_iter())
            .filter_map(|codec| VideoEncoder::Vulkan.ffmpeg_encoder(codec))
            .collect();
        let encodes: Vec<(usize, String)> = (args.windows(2).enumerate())
            .filter_map(|(at, pair)| {
                let stream = pair[0].to_str()?.strip_prefix("-c:v:")?;
                let on_vulkan = vulkan_encoders.contains(&pair[1].to_str()?);

                on_vulkan.then(|| (at, stream.to_owned()))
            })
            .collect();
        // the last encode first, so an insertion moves no encode still to
        // come
        for (at, stream) in encodes.into_iter().rev() {
            let of_stream = format!(":v:{stream}");
            let quality = format!("-quality{of_stream}");
            let mut own_options = (args[at + 2..].chunks(2))
                .map(|option| option[0].to_string_lossy().into_owned())
                .take_while(|name| name.ends_with(&of_stream));
            if own_options.any(|name| name == quality) {
                continue;
            }

            args.splice(at + 2..at + 2, [quality.into(), level.to_string().into()]);
        }

        args
    }
}

/// The device arguments, the job's name and the Vulkan quality level of
/// `encoder`, for a step that starts now. A CPU encoder opens no device. A
/// GPU encoder runs on the GPU `encode_gpus` names for it, else on the
/// first GPU, in `passing_gpu`'s order, whose trial of its codec passes.
/// Fails with `JobError::EncodeGpu` when no GPU tried can encode the
/// codec. A resolve that fails once `cancel` is set fails with
/// `JobError::Cancelled`
pub(crate) fn step_encoder(
    ffmpeg: &ToolProgram,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
    encoder: CodecEncoder,
    cancel: &AtomicBool,
) -> Result<StepEncoder, JobError> {
    if !encoder.on_gpu() {
        return Ok(StepEncoder {
            device_args: Vec::new(),
            name: library_name(encoder),
            vulkan_quality_level: None,
        });
    }

    let wanted = encode_gpus.get(&encoder.encoder).map(String::as_str);
    match hardware_encoder(ffmpeg, encoder, wanted, cancel) {
        Ok(found) => Ok(found),
        Err(_) if cancel.load(Relaxed) => Err(JobError::Cancelled),
        Err(reason) => Err(JobError::EncodeGpu { reason }),
    }
}

/// The resolved encoder of a step whose video tracks `encoders` encode.
/// It is `step_encoder` of `opened`, the encoder `CodecEncoder::of_step`
/// picks. Its name lists each of `encoders` once. Validate allows one GPU
/// encoder in a file. Each other encoder is then the CPU's
pub(crate) fn step_encoders(
    ffmpeg: &ToolProgram,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
    opened: CodecEncoder,
    encoders: &[CodecEncoder],
    cancel: &AtomicBool,
) -> Result<StepEncoder, JobError> {
    let mut resolved = step_encoder(ffmpeg, encode_gpus, opened, cancel)?;
    let mut names = vec![resolved.name.clone()];
    for &encoder in encoders.iter().filter(|&&encoder| encoder != opened) {
        let name = library_name(encoder);
        if !names.contains(&name) {
            names.push(name);
        }
    }

    resolved.name = names.join(", ");

    Ok(resolved)
}

/// How a job names `encoder` by its library: `CPU (x265)`
fn library_name(encoder: CodecEncoder) -> String {
    let CodecEncoder { encoder, codec } = encoder;

    format!(
        "{} ({})",
        encoder.label(),
        encoder.codec_encoder_name(codec)
    )
}

/// The GPU that `codec_encoder` encodes on, with the arguments that open
/// it and the Vulkan quality level. `wanted` names the GPU, as
/// `Tools::encode_gpus` holds it. It lists the GPUs as `list_gpus` does.
/// Vulkan also reads the encode probe of each GPU it tries. The trials run
/// on the GPUs `passing_gpu` picks. Fails with the reason of each GPU
/// tried.
///
/// VideoToolbox runs one trial with no GPU, since it picks its own GPU.
/// `wanted` goes unread for VideoToolbox. VA-API and Quick Sync without
/// libva fail before any listing. Once `cancel` is set, a running probe
/// stops and counts as failed
fn hardware_encoder(
    ffmpeg: &ToolProgram,
    codec_encoder: CodecEncoder,
    wanted: Option<&str>,
    cancel: &AtomicBool,
) -> Result<StepEncoder, String> {
    let platform = Platform::current();
    let CodecEncoder { encoder, codec } = codec_encoder;
    let label = encoder.label();
    if !platform.gpu_encoders().contains(&encoder) {
        return Err(format!(
            "remuxkit does not encode through {label} on this platform"
        ));
    }

    if let Some(reason) = libva_refusal(platform, encoder, missing_libva_reason()) {
        return Err(format!("{label} does not encode {codec} here ({reason})"));
    }

    if encoder == VideoEncoder::VideoToolbox {
        // VideoToolbox's GPU is Apple's own, of no vendor the gate knows
        if let Some(reason) = codec_refusal(codec_encoder, platform, None) {
            return Err(format!("{label} does not encode {codec} here ({reason})"));
        }
        trial(ffmpeg, encoder, codec, &[], cancel)
            .map_err(|reason| format!("{label} does not encode {codec} here ({reason})"))?;
        return Ok(StepEncoder {
            device_args: Vec::new(),
            name: label.to_owned(),
            vulkan_quality_level: None,
        });
    }

    let listing = list_gpus(platform, ffmpeg, cancel);
    if listing.gpus.is_empty() {
        return Err(format!(
            "no GPU encodes {codec} through {label} here. {NO_GPU_LISTED}"
        ));
    }

    let vendor_ids: Vec<Option<u16>> = (listing.gpus.iter().zip(&listing.devices))
        .map(|(gpu, device)| gpu_vendor_id(gpu, device.as_ref()))
        .collect();
    let run_trial = |at: usize| {
        let gpu = &listing.gpus[at];
        let vulkan = listing.vulkan_probe_of(gpu);
        let vulkan_encode = match vulkan {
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
            return Err(match vulkan {
                Some(_) => missing_device(platform).to_owned(),
                None => format!("{label} does not run on it"),
            });
        };

        let init = init?;
        let passed = trial(ffmpeg, encoder, codec, &init, cancel)?;
        Ok((init, passed))
    };
    let (gpu, (init, passed)) = passing_gpu(
        &listing.gpus,
        &vendor_ids,
        platform,
        codec_encoder,
        wanted,
        run_trial,
    )?;

    Ok(StepEncoder {
        device_args: device_args(encoder, &init),
        name: format!("{} ({label})", gpu.name),
        vulkan_quality_level: vulkan_quality_level(gpu, passed),
    })
}

/// Why a step runs no trial of `encoder` on a GPU of `vendor_id` on
/// `platform`. HEVC is tried on every GPU. AV1 is tried where
/// `av1_trial_allowed` allows it. Unlike the survey, a step tries AV1
/// without HEVC first. `None` when the trial runs
fn codec_refusal(
    encoder: CodecEncoder,
    platform: Platform,
    vendor_id: Option<u16>,
) -> Option<&'static str> {
    let CodecEncoder { encoder, codec } = encoder;
    let tried = match codec {
        VideoCodec::Hevc => true,
        VideoCodec::Av1 => av1_trial_allowed(encoder, platform, vendor_id),
    };

    (!tried).then_some("remuxkit does not offer it on this GPU")
}

/// The Vulkan quality level of an encode on `gpu`. `passed` is what the
/// GPU's trial read. RADV, from Mesa 26.1, takes level 0 as its fastest. A
/// RADV GPU runs at its highest level, one less than its number of levels.
/// Every other driver keeps ffmpeg's default of level 0, as calibrated on
/// NVIDIA's driver. `None` for such a driver
fn vulkan_quality_level(gpu: &ListedGpu, passed: PassedTrial) -> Option<u8> {
    let levels = passed.vulkan_quality_levels?;

    gpu.name.contains("RADV").then(|| levels.saturating_sub(1))
}

/// The GPU of `gpus` whose trial of `codec_encoder` passes on `platform`,
/// with what its trial gave. `run_trial` runs the trial on the GPU at a
/// place of `gpus`. `vendor_ids` holds each GPU's PCI vendor id, where it
/// is known. A GPU `codec_refusal` refuses runs no trial, and counts as
/// refused.
///
/// The GPU named `wanted` is tried alone. When it fails, the other GPUs
/// are tried. The error then names the first of them that passes. Without
/// `wanted`, the GPUs are tried in turn until one passes. The GPUs of the
/// encoder's own vendor go first. Discrete GPUs go ahead of integrated
/// ones within each group. Fails with the reason of each GPU tried
fn passing_gpu<'a, T>(
    gpus: &'a [ListedGpu],
    vendor_ids: &[Option<u16>],
    platform: Platform,
    codec_encoder: CodecEncoder,
    wanted: Option<&str>,
    mut run_trial: impl FnMut(usize) -> Result<T, String>,
) -> Result<(&'a ListedGpu, T), String> {
    let CodecEncoder { encoder, codec } = codec_encoder;
    let label = encoder.label();
    let vendor_id = |at: usize| vendor_ids.get(at).copied().flatten();
    let mut run_trial = |at: usize| match codec_refusal(codec_encoder, platform, vendor_id(at)) {
        Some(reason) => Err(reason.to_owned()),
        None => run_trial(at),
    };
    let mut order: Vec<usize> = (0..gpus.len()).collect();
    order.sort_by_key(|&at| {
        let fits = encoder_fits_vendor(encoder, vendor_id(at));
        (!fits, !gpus[at].discrete)
    });

    if let Some(wanted) = wanted {
        let gpu = chosen_gpu(gpus, Some(wanted))?;
        let place = (gpus.iter())
            .position(|listed| listed.index == gpu.index)
            .expect("the chosen GPU is one of the GPUs");
        let reason = match run_trial(place) {
            Ok(passed) => return Ok((gpu, passed)),
            Err(reason) => reason,
        };
        let passing_other = (order.into_iter())
            .filter(|&other| other != place)
            .find(|&other| run_trial(other).is_ok());
        let does =
            passing_other.map_or_else(String::new, |other| format!(". {} does", gpus[other].name));

        return Err(format!(
            "{} does not encode {codec} through {label} ({reason}){does}",
            gpu.name
        ));
    }

    let mut refused = Vec::new();
    for at in order {
        match run_trial(at) {
            Ok(passed) => return Ok((&gpus[at], passed)),
            Err(reason) => refused.push(format!("{}: {reason}", gpus[at].name)),
        }
    }

    Err(format!(
        "no GPU encodes {codec} through {label} here. {}",
        refused.join(". ")
    ))
}

#[cfg(test)]
mod tests {
    use super::super::encode::tests::amd_and_nvidia;
    use super::super::platform_devices::{AMD_VENDOR_ID, INTEL_VENDOR_ID, NVIDIA_VENDOR_ID};
    use super::super::tests::gpu;
    use super::*;
    use crate::testing::x265_encode;

    /// The `-init_hw_device` arguments a passing trial gives the GPU at
    /// `at`, in these tests
    fn init_of(at: usize) -> Vec<String> {
        vec![format!("gpu {at}")]
    }

    /// The place of the GPU `passing_gpu` picks, with its arguments, or its
    /// error
    type Found = Result<(usize, Vec<String>), String>;

    /// `encoder`, encoding HEVC
    fn hevc_on(encoder: VideoEncoder) -> CodecEncoder {
        CodecEncoder {
            encoder,
            codec: VideoCodec::Hevc,
        }
    }

    /// The GPU `passing_gpu` picks for `encoder` on Windows among `gpus`,
    /// then the places of the GPUs whose trial it ran, in turn. The trial
    /// passes on the GPU at `passing` alone
    fn tried_on(
        gpus: &[ListedGpu],
        encoder: CodecEncoder,
        vendor_ids: &[Option<u16>],
        wanted: Option<&str>,
        passing: Option<usize>,
    ) -> (Found, Vec<usize>) {
        let mut tried = Vec::new();
        let found = passing_gpu(gpus, vendor_ids, Platform::Windows, encoder, wanted, |at| {
            tried.push(at);
            match Some(at) == passing {
                true => Ok(init_of(at)),
                false => Err(format!("refused on {at}")),
            }
        });

        (found.map(|(gpu, init)| (gpu.index, init)), tried)
    }

    /// `tried_on` this machine's listing, of an AMD and an NVIDIA GPU
    fn tried_in_turn(
        encoder: CodecEncoder,
        vendor_ids: &[Option<u16>],
        wanted: Option<&str>,
        passing: Option<usize>,
    ) -> (Found, Vec<usize>) {
        tried_on(&amd_and_nvidia(), encoder, vendor_ids, wanted, passing)
    }

    #[test]
    fn a_named_gpu_is_tried_at_its_place_in_the_listing() {
        // the platform's own GPU takes a place past the Vulkan listing's
        let gpus = [
            gpu(0, "AMD Radeon(TM) Graphics", false, 0x164e),
            gpu(5, "NVIDIA GeForce RTX 3090", false, 0x2204),
        ];
        let mut tried = Vec::new();
        let found = passing_gpu(
            &gpus,
            &[None, None],
            Platform::Windows,
            hevc_on(VideoEncoder::Nvenc),
            Some("3090"),
            |at| {
                tried.push(at);
                Ok::<_, String>(at)
            },
        );
        assert_eq!(found.map(|(gpu, at)| (gpu.index, at)), Ok((5, 1)));
        assert_eq!(tried, [1]);
    }

    #[test]
    fn radv_runs_at_its_highest_quality_level_and_the_rest_keep_theirs() {
        let passed = PassedTrial {
            vulkan_quality_levels: Some(4),
        };
        let radv = gpu(0, "AMD Radeon RX 6800 (RADV NAVI21)", true, 0x73bf);
        assert_eq!(vulkan_quality_level(&radv, passed), Some(3));
        let nvidia = gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204);
        assert_eq!(vulkan_quality_level(&nvidia, passed), None);
        assert_eq!(vulkan_quality_level(&radv, PassedTrial::default()), None);

        let encoder = StepEncoder {
            device_args: Vec::new(),
            name: "RADV (Vulkan)".to_owned(),
            vulkan_quality_level: Some(3),
        };
        let run = |args: &[&str]| -> Vec<OsString> {
            let encoding = args.iter().map(OsString::from);
            let output = ["-f", "matroska", "pipe:1"].map(OsString::from);

            encoding.chain(output).collect()
        };
        // an encode without a level of its own gets the GPU's
        let args = run(&["-c:v:0", "hevc_vulkan", "-tune:v:0", "hq"]);
        #[rustfmt::skip]
        assert_eq!(
            encoder.with_vulkan_quality_level(&args),
            [
                "-c:v:0", "hevc_vulkan", "-quality:v:0", "3", "-tune:v:0", "hq",
                "-f", "matroska", "pipe:1",
            ]
        );
        // a level among the encode's own arguments stands
        let own_level = run(&[
            "-c:v:0",
            "hevc_vulkan",
            "-tune:v:0",
            "hq",
            "-quality:v:0",
            "1",
        ]);
        assert_eq!(encoder.with_vulkan_quality_level(&own_level), own_level);
        // each Vulkan encode of a run is filled by itself, and the CPU's
        // encode beside them is left alone
        #[rustfmt::skip]
        let three = run(&[
            "-c:v:0", "hevc_vulkan", "-quality:v:0", "1",
            "-c:v:1", "libx265", "-preset:v:1", "slow",
            "-c:v:2", "hevc_vulkan", "-tune:v:2", "hq",
        ]);
        #[rustfmt::skip]
        assert_eq!(
            encoder.with_vulkan_quality_level(&three),
            [
                "-c:v:0", "hevc_vulkan", "-quality:v:0", "1",
                "-c:v:1", "libx265", "-preset:v:1", "slow",
                "-c:v:2", "hevc_vulkan", "-quality:v:2", "3", "-tune:v:2", "hq",
                "-f", "matroska", "pipe:1",
            ]
        );
        // a GPU without a level of its own leaves ffmpeg's default
        let kept = StepEncoder {
            vulkan_quality_level: None,
            ..encoder
        };
        assert_eq!(kept.with_vulkan_quality_level(&args), args);
    }

    #[test]
    fn a_step_tries_its_encoders_vendor_first_then_discrete_gpus() {
        let vendor_ids = [Some(AMD_VENDOR_ID), Some(NVIDIA_VENDOR_ID)];

        // AMF tries the AMD GPU first, and its pass ends the search
        assert_eq!(
            tried_in_turn(hevc_on(VideoEncoder::Amf), &vendor_ids, None, Some(0)),
            (Ok((0, init_of(0))), vec![0])
        );
        // Vulkan fits both, and the discrete GPU goes first
        assert_eq!(
            tried_in_turn(hevc_on(VideoEncoder::Vulkan), &vendor_ids, None, Some(0)),
            (Ok((0, init_of(0))), vec![1, 0])
        );
        // with no vendor known, NVENC fits none, and the discrete GPU goes
        // first
        let nvenc = hevc_on(VideoEncoder::Nvenc);
        let (refused, tried) = tried_in_turn(nvenc, &[None, None], None, None);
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
            tried_in_turn(
                hevc_on(VideoEncoder::Vulkan),
                &vendor_ids,
                Some(wanted),
                passing,
            )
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
    fn an_av1_step_runs_no_trial_where_its_av1_is_not_offered() {
        let qsv_av1 = CodecEncoder {
            encoder: VideoEncoder::Qsv,
            codec: VideoCodec::Av1,
        };
        let intel = Some(INTEL_VENDOR_ID);
        assert_eq!(codec_refusal(qsv_av1, Platform::Windows, intel), None);
        let nvidia = Some(NVIDIA_VENDOR_ID);
        assert_eq!(
            codec_refusal(qsv_av1, Platform::Windows, nvidia),
            Some("remuxkit does not offer it on this GPU")
        );
        // Quick Sync's AV1 is not offered on Linux
        assert!(codec_refusal(qsv_av1, Platform::Linux, intel).is_some());
        // HEVC is tried on every GPU
        let qsv_hevc = hevc_on(VideoEncoder::Qsv);
        assert_eq!(codec_refusal(qsv_hevc, Platform::Windows, None), None);
    }

    #[test]
    fn an_av1_step_tries_only_the_gpus_whose_av1_is_offered_and_names_its_codec() {
        let gpus = [
            gpu(0, "Intel(R) Graphics", false, 0x7d41),
            gpu(1, "NVIDIA GeForce RTX 3090", true, 0x2204),
        ];
        let vendor_ids = [Some(INTEL_VENDOR_ID), Some(NVIDIA_VENDOR_ID)];
        let qsv_av1 = CodecEncoder {
            encoder: VideoEncoder::Qsv,
            codec: VideoCodec::Av1,
        };

        // the RTX 3090 runs no trial of Quick Sync's AV1
        let (found, tried) = tried_on(&gpus, qsv_av1, &vendor_ids, None, Some(0));
        assert_eq!((found, tried), (Ok((0, init_of(0))), vec![0]));
        let (refused, _) = tried_on(&gpus, qsv_av1, &vendor_ids, None, None);
        assert_eq!(
            refused.unwrap_err(),
            "no GPU encodes AV1 through Quick Sync here. Intel(R) Graphics: refused on 0. \
             NVIDIA GeForce RTX 3090: remuxkit does not offer it on this GPU"
        );

        // named, the RTX 3090 runs none either, and the Intel GPU passes
        let (named, tried) = tried_on(&gpus, qsv_av1, &vendor_ids, Some("3090"), Some(0));
        assert_eq!(tried, [0]);
        assert_eq!(
            named.unwrap_err(),
            "NVIDIA GeForce RTX 3090 does not encode AV1 through Quick Sync \
             (remuxkit does not offer it on this GPU). Intel(R) Graphics does"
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
            let ffmpeg = &ToolProgram::External("no ffmpeg here".into());
            step_encoder(ffmpeg, &BTreeMap::new(), encoder, &AtomicBool::new(false)).unwrap()
        };

        let x265 = StepEncoder {
            device_args: Vec::new(),
            name: "CPU (x265)".to_owned(),
            vulkan_quality_level: None,
        };
        assert_eq!(cpu(VideoCodec::Hevc), x265);
        assert_eq!(cpu(VideoCodec::Av1).name, "CPU (SVT-AV1)");
    }

    #[test]
    fn a_step_is_named_after_each_of_its_encoders_once() {
        let x265 = x265_encode().codec_encoder();
        let svt_av1 = CodecEncoder {
            codec: VideoCodec::Av1,
            ..x265
        };
        // no ffmpeg runs
        let ffmpeg = &ToolProgram::External("no ffmpeg here".into());
        let cancel = AtomicBool::new(false);
        let encoders = [x265, svt_av1, x265];
        let resolved = step_encoders(ffmpeg, &BTreeMap::new(), x265, &encoders, &cancel);
        assert_eq!(resolved.unwrap().name, "CPU (x265), CPU (SVT-AV1)");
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
        let encoder = hevc_on(encoder);
        let ffmpeg = &ToolProgram::External("no ffmpeg here".into());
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
