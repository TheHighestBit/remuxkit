use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use remuxkit_ffmpeg::decode;

use super::decode_trial::trial_refusal;
use super::platform_devices::{missing_libva_reason, render_node_paths};
use super::{
    ListedGpu, VulkanProbe, chosen_gpu, probe_log, read_gpu_probe, run_at_once, run_vulkan_probe,
};
use crate::backends::ffmpeg::DecoderFallback;
use crate::job::JobError;
use crate::probe::VideoTrack;
use crate::spec::VideoCodec;
use crate::tools::{DecodeGpu, DecodeOn, PlatformDecoder, RefusedCodec, ToolProgram};

/// How a job names ffmpeg's own decoder
pub(crate) const SOFTWARE_DECODER: &str = "CPU";

/// ffmpeg's own AV1 decoder. It decodes only through a hardware API. Its
/// name is also the context of its log lines
pub(crate) const HARDWARE_AV1_DECODER: &str = "av1";

/// dav1d, which decodes AV1 on the CPU
const SOFTWARE_AV1_DECODER: &str = "libdav1d";

/// Why VA-API does not decode on a Linux machine without a render node
const NO_RENDER_NODE: &str = "/dev/dri has no render node";

/// Why a GPU's Vulkan does not decode a codec whose decode extension it
/// lacks. It follows the codec's name
const NO_VULKAN_DECODE: &str = "no Vulkan decode in this driver";

/// How the error line starts that ffmpeg prints when the decode's own
/// device fails to open. ffmpeg then stops
const DEVICE_SETUP_FAILED: &str = "Hardware device setup failed";

/// A video stream of an input that a run decodes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedStream {
    /// ffmpeg's index of the stream in the input
    pub(crate) index: u64,
    /// The codec its decoder is picked for, as `decoder_pick_codec` gives
    /// it. It is HEVC for a stream of H.264 too
    pub(crate) codec: VideoCodec,
}

/// Whether ffmpeg goes on in software when the hardware decoder of a
/// stream of `codec` fails to set up. ffmpeg's own AV1 decoder decodes
/// only through a hardware API
pub(crate) fn falls_back_to_software(codec: VideoCodec) -> bool {
    codec != VideoCodec::Av1
}

/// The codec the decoder of `video` is picked for. It is AV1 for an AV1
/// track. It is HEVC for any other track. ffmpeg's decoders of the other
/// codecs go on in software when the hardware cannot decode the stream, as
/// its HEVC decoder does
pub(crate) fn decoder_pick_codec(video: &VideoTrack) -> VideoCodec {
    match VideoCodec::of(video) {
        Some(VideoCodec::Av1) => VideoCodec::Av1,
        _ => VideoCodec::Hevc,
    }
}

/// A hardware API that ffmpeg decodes through
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum HardwareApi {
    Vulkan,
    D3d11va,
    Vaapi,
    VideoToolbox,
}

impl HardwareApi {
    /// Each API, for the GPU tests that name them
    #[cfg(test)]
    pub(crate) const ALL: [HardwareApi; 4] = [
        HardwareApi::Vulkan,
        HardwareApi::D3d11va,
        HardwareApi::Vaapi,
        HardwareApi::VideoToolbox,
    ];

    /// ffmpeg's name of the API, for `-hwaccel` and `-init_hw_device`
    pub(crate) fn ffmpeg_name(self) -> &'static str {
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
    /// A decode through Vulkan on `gpu` of the Vulkan listing `gpus`
    pub(super) fn vulkan(gpu: &ListedGpu, gpus: &[ListedGpu]) -> HardwareDecoder {
        HardwareDecoder {
            api: HardwareApi::Vulkan,
            gpu: Some(DecodingGpu::of(gpu, gpus)),
            name: vulkan_decoder_name(&gpu.name),
        }
    }

    /// A decode through `api`, which picks the GPU itself
    pub(super) fn platform(api: HardwareApi) -> HardwareDecoder {
        HardwareDecoder {
            api,
            gpu: None,
            name: api.label().to_owned(),
        }
    }

    /// ffmpeg's arguments for the API and the device. They go before `-i`
    pub(crate) fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["-hwaccel".into(), self.api.ffmpeg_name().into()];
        if let Some(gpu) = &self.gpu {
            args.extend(["-hwaccel_device".into(), gpu.index.to_string().into()]);
        }

        args
    }

    /// The hardware API the decode runs through
    pub(super) fn api(&self) -> HardwareApi {
        self.api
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
    /// over from this one: `video #0: decoded on the CPU, NVIDIA GeForce
    /// RTX 3090 (Vulkan) failed`
    pub(crate) fn fallback_warning(&self, name: &str) -> String {
        format!("{name}: decoded on the CPU, {} failed", self.name)
    }

    /// What a run says once ffmpeg's software decoder took over from this
    /// one. `videos` are the run's decoded streams, each with the name a
    /// warning gives its track. A warning names each stream whose decoder
    /// goes on in software. `None` when no stream's decoder does
    pub(crate) fn fallback(
        &self,
        videos: impl IntoIterator<Item = (String, DecodedStream)>,
    ) -> Option<DecoderFallback> {
        let warnings: Vec<String> = (videos.into_iter())
            .filter(|(_, stream)| falls_back_to_software(stream.codec))
            .map(|(name, _)| self.fallback_warning(&name))
            .collect();

        (!warnings.is_empty()).then(|| DecoderFallback {
            name: self.fallback_name(),
            warnings,
        })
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

/// ffmpeg's arguments ahead of an input that pick the decoder of each of
/// `streams`. `streams` are the input's video streams that a run decodes.
/// `hardware` decodes them, or the CPU without it. An AV1 stream's decoder
/// is named. Through a hardware API it is ffmpeg's own AV1 decoder. On the
/// CPU it is dav1d. ffmpeg picks the decoder of any other stream
pub(crate) fn stream_decoder_args(
    hardware: Option<&HardwareDecoder>,
    streams: &[DecodedStream],
) -> Vec<OsString> {
    let mut args = hardware.map(HardwareDecoder::args).unwrap_or_default();
    let av1_decoder = match hardware {
        Some(_) => HARDWARE_AV1_DECODER,
        None => SOFTWARE_AV1_DECODER,
    };
    // the stream's index keeps the name off the input's other streams
    let av1_streams = (streams.iter()).filter(|stream| stream.codec == VideoCodec::Av1);
    for stream in av1_streams {
        args.extend([format!("-c:{}", stream.index).into(), av1_decoder.into()]);
    }

    args
}

/// What decodes an encode step's picture, once the step has started
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepDecoder {
    /// How a job names the decoder: `NVIDIA GeForce RTX 3090 (Vulkan)`,
    /// `CPU`
    pub(crate) name: String,
    /// The hardware decoder. `None` for the CPU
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

/// The decoder that `hardware_decoder` picks by `decode_on` for sources of
/// `codecs`, for a step that starts now. The CPU decodes when it picks
/// none. Fails with `JobError::DecodeGpu` when `decode_on` names a GPU that
/// cannot decode them. A resolve that fails once `cancel` is set fails
/// with `JobError::Cancelled`
pub(crate) fn step_decoder(
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    codecs: &[VideoCodec],
    cancel: &AtomicBool,
) -> Result<StepDecoder, JobError> {
    match hardware_decoder(ffmpeg, decode_on, codecs, cancel) {
        Ok(Some(hardware)) => Ok(StepDecoder {
            name: hardware.name.clone(),
            hardware: Some(hardware),
        }),
        Ok(None) => Ok(StepDecoder {
            name: SOFTWARE_DECODER.to_owned(),
            hardware: None,
        }),
        Err(_) if cancel.load(Relaxed) => Err(JobError::Cancelled),
        Err(reason) => Err(JobError::DecodeGpu { reason }),
    }
}

/// The hardware decoder of this platform for sources of `codecs`, or
/// `None` for the CPU. `decoder_pick_codec` gives a source's codec. One
/// decoder decodes every codec of `codecs`.
///
/// `DecodeOn::Cpu` gives `None` without a probe. On Windows and Linux the
/// hardware decoder is Vulkan. With `DecodeOn::Gpu(name)` it runs on the
/// GPU called `name`. Else it runs on the GPU whose name holds `name`.
/// When several names hold it, they must be twins, and the first is
/// picked. With `DecodeOn::Default` it runs on the first discrete GPU,
/// else on the first GPU. Without a Vulkan GPU that decodes each of
/// `codecs`, it is Direct3D 11 on Windows and VA-API on Linux. The API
/// then picks the GPU. On macOS it is VideoToolbox, which ignores `name`.
///
/// A decoder is tried on a clip of each codec. One whose trial gives wrong
/// frames is passed over, as a GPU whose Vulkan lacks the codec's decode
/// extension is. So is one whose trial of AV1 decodes nothing, since
/// ffmpeg's own AV1 decoder has no software to go on in. Fails when `name`
/// matches no GPU Vulkan lists, or a GPU passed over, or the names of GPUs
/// that are not twins. Once `cancel` is set, a running probe stops and
/// counts as failed
pub(crate) fn hardware_decoder(
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    codecs: &[VideoCodec],
    cancel: &AtomicBool,
) -> Result<Option<HardwareDecoder>, String> {
    debug_assert!(!codecs.is_empty(), "a decoder is picked for no codec");
    let gpu = match decode_on {
        DecodeOn::Cpu => return Ok(None),
        DecodeOn::Default => None,
        DecodeOn::Gpu(name) => Some(name.as_str()),
    };
    if cfg!(target_os = "macos") {
        return Ok(platform_decoder(ffmpeg, codecs, cancel));
    }

    if let Some((listed, chosen)) = listed_vulkan_gpu(ffmpeg, gpu, cancel)? {
        let read = |probe: &VulkanProbe| probe.decode_codecs.clone();
        let decode_codecs = read_gpu_probe(ffmpeg, &listed, &chosen, cancel, read);
        let decode_codecs = decode_codecs.unwrap_or_default();
        let refusal = (codecs.iter()).find_map(|&codec| {
            let refusal =
                vulkan_decode_refusal(ffmpeg, &listed, &chosen, &decode_codecs, codec, cancel);
            refusal.map(|reason| (codec, reason))
        });
        match (refusal, gpu) {
            (None, _) => return Ok(Some(HardwareDecoder::vulkan(&chosen, &listed.gpus))),
            (Some((codec, reason)), Some(gpu)) => {
                return Err(format!("{gpu:?} cannot decode {codec} ({reason})"));
            }
            // the platform's own decoder takes over
            (Some(_), None) => {}
        }
    }

    Ok(platform_decoder(ffmpeg, codecs, cancel))
}

/// The Vulkan probe of this machine's GPUs, and the GPU of it that `gpu`
/// names. Without `gpu` it is the default GPU. `None` when Vulkan lists no
/// GPU and `gpu` names none. A listing of software devices alone counts as
/// no listing. Fails when `gpu` matches no listed GPU, or the names of GPUs
/// that are not twins
fn listed_vulkan_gpu(
    ffmpeg: &ToolProgram,
    gpu: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Option<(VulkanProbe, ListedGpu)>, String> {
    let listed = run_vulkan_probe(ffmpeg, None, cancel).filter(|listed| !listed.gpus.is_empty());
    match (listed, gpu) {
        (Some(listed), gpu) => {
            let chosen = chosen_gpu(&listed.gpus, gpu)?.clone();
            Ok(Some((listed, chosen)))
        }
        (None, Some(gpu)) => Err(format!("no GPU is named {gpu:?} (no Vulkan GPU found)")),
        (None, None) => Ok(None),
    }
}

/// Why `gpu` names no GPU that ffmpeg's Vulkan lists. `None` when it names
/// one, and on macOS, where VideoToolbox ignores the name. Whether the GPU
/// decodes a job's sources shows before the job's first step
pub(crate) fn unlisted_decode_gpu(
    ffmpeg: &ToolProgram,
    gpu: &str,
    cancel: &AtomicBool,
) -> Option<String> {
    if cfg!(target_os = "macos") {
        return None;
    }

    listed_vulkan_gpu(ffmpeg, Some(gpu), cancel).err()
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
fn platform_decoder_refusal() -> Option<&'static str> {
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

/// The GPUs of `gpus` that decode a codec. `decodes` gives the codecs a
/// GPU decodes, and those refused on it, each with the reason. It gives
/// `None` for a GPU the survey did not try. The default GPU of the listing
/// decodes by default
pub(super) fn decode_gpus(
    gpus: &[ListedGpu],
    decodes: impl Fn(&ListedGpu) -> Option<(Vec<VideoCodec>, Vec<RefusedCodec>)>,
) -> Vec<DecodeGpu> {
    let default_index = chosen_gpu(gpus, None).ok().map(|gpu| gpu.index);

    (gpus.iter())
        .filter_map(|gpu| {
            let (codecs, refused_codecs) = decodes(gpu)?;
            (!codecs.is_empty()).then(|| DecodeGpu {
                name: gpu.name.clone(),
                decodes_by_default: Some(gpu.index) == default_index,
                codecs,
                refused_codecs,
            })
        })
        .collect()
}

/// Whether ffmpeg's `errors` say that the decode's own device failed to
/// open, though its probe opened
pub(crate) fn device_setup_failed(errors: &[String]) -> bool {
    errors
        .iter()
        .any(|error| error.contains(DEVICE_SETUP_FAILED))
}

/// The decoder of this platform's own hardware API. The API picks the
/// GPU. `None` on a platform without such an API, when ffmpeg opens no
/// device of it, or when its trial of one of `codecs` refuses it. It is
/// `None` without a probe when `platform_decoder_refusal` gives a reason
fn platform_decoder(
    ffmpeg: &ToolProgram,
    codecs: &[VideoCodec],
    cancel: &AtomicBool,
) -> Option<HardwareDecoder> {
    let api = platform_api()?;
    if platform_decoder_refusal().is_some() {
        return None;
    }

    let opens = probe_log(ffmpeg, api.ffmpeg_name(), "error", cancel).is_some();
    let decoder = HardwareDecoder::platform(api);
    let refuses = |&codec: &VideoCodec| trial_refusal(ffmpeg, &decoder, codec, cancel).is_some();

    (opens && !codecs.iter().any(refuses)).then_some(decoder)
}

/// The decoder of AV1 through `api` that the pick gives: the GPU it picks
/// by default for Vulkan, else this platform's own API. The GPU tests call
/// it with an API that their machine names. Panics when the pick gives no
/// such decoder
#[cfg(test)]
pub(crate) fn av1_decoder_through(ffmpeg: &ToolProgram, api: HardwareApi) -> HardwareDecoder {
    let not_cancelled = AtomicBool::new(false);
    let av1 = [VideoCodec::Av1];
    let decoder = match api {
        HardwareApi::Vulkan => hardware_decoder(ffmpeg, &DecodeOn::Default, &av1, &not_cancelled)
            .unwrap_or_else(|reason| panic!("{api:?}: {reason}")),
        _ => {
            assert_eq!(platform_api(), Some(api), "not this platform's own API");
            platform_decoder(ffmpeg, &av1, &not_cancelled)
        }
    };
    let decoder = decoder.unwrap_or_else(|| panic!("{api:?} is not picked for AV1"));
    assert_eq!(decoder.api, api, "{decoder:?}");

    decoder
}

/// What the survey finds of this platform's own hardware decoder. Each of
/// `codecs` is tried on its own, as a pick of one codec tries it. No trial
/// runs where `platform_decoder_refusal` gives a reason, nor on a platform
/// without such a decoder
pub(super) fn tried_platform_decoder(
    ffmpeg: &ToolProgram,
    codecs: &[VideoCodec],
    cancel: &AtomicBool,
) -> PlatformDecoder {
    let refusal = platform_decoder_refusal();
    let mut tried = PlatformDecoder {
        refusal: refusal.map(str::to_owned),
        ..PlatformDecoder::default()
    };
    let Some(api) = platform_api().filter(|_| refusal.is_none()) else {
        return tried;
    };

    let decoder = HardwareDecoder::platform(api);
    let refusals = run_at_once(codecs, |&codec| {
        trial_refusal(ffmpeg, &decoder, codec, cancel)
    });
    for (&codec, refusal) in codecs.iter().zip(refusals) {
        match refusal {
            None => tried.codecs.push(codec),
            Some(reason) => tried.refused_codecs.push(RefusedCodec { codec, reason }),
        }
    }

    tried
}

/// The codecs the Vulkan of `gpu` decodes here, and those refused on it,
/// each with the reason. `listed` is the probe whose list holds `gpu`.
/// `decode_codecs` are the codecs whose decode extension the GPU's Vulkan
/// has. Each codec is tried on its own, as a pick of one codec tries it.
/// Both lists are empty for a GPU whose Vulkan has no decode extension
pub(super) fn vulkan_decodes(
    ffmpeg: &ToolProgram,
    listed: &VulkanProbe,
    gpu: &ListedGpu,
    decode_codecs: &[VideoCodec],
    cancel: &AtomicBool,
) -> (Vec<VideoCodec>, Vec<RefusedCodec>) {
    let mut decodes = (Vec::new(), Vec::new());
    if decode_codecs.is_empty() {
        return decodes;
    }

    let refusals = run_at_once(VideoCodec::ALL, |codec| {
        vulkan_decode_refusal(ffmpeg, listed, gpu, decode_codecs, codec, cancel)
    });
    for (codec, refusal) in VideoCodec::ALL.into_iter().zip(refusals) {
        match refusal {
            None => decodes.0.push(codec),
            Some(reason) => decodes.1.push(RefusedCodec { codec, reason }),
        }
    }

    decodes
}

/// Why the Vulkan of `gpu` does not decode `codec` here. `listed` is the
/// probe whose list holds `gpu`. `decode_codecs` are the codecs whose
/// decode extension the GPU's Vulkan has. A GPU without the codec's
/// extension is refused without a trial. One whose trial refuses it is
/// refused too. `None` when its trial gives the CPU's frames, or cannot
/// tell
fn vulkan_decode_refusal(
    ffmpeg: &ToolProgram,
    listed: &VulkanProbe,
    gpu: &ListedGpu,
    decode_codecs: &[VideoCodec],
    codec: VideoCodec,
    cancel: &AtomicBool,
) -> Option<String> {
    if !decode_codecs.contains(&codec) {
        return Some(NO_VULKAN_DECODE.to_owned());
    }

    let decoder = HardwareDecoder::vulkan(gpu, &listed.gpus);

    trial_refusal(ffmpeg, &decoder, codec, cancel)
}

/// Why a decoder of `api` does not decode a codec here, as its trial
/// decoded nothing: `no decode through Vulkan`. It follows the codec's
/// name
pub(super) fn no_decode_reason(api: HardwareApi) -> String {
    format!("no decode through {}", api.label())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::decode_trial::{frames_md5_args, frames_md5_in_log};
    use super::super::run_fed_probe;
    use super::super::tests::gpu;
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::strs;
    use crate::probe::Track;
    use crate::testing::av1::DynamicHdrAv1Source;

    /// The stream at `index` of an input, of `codec`
    fn stream(index: u64, codec: VideoCodec) -> DecodedStream {
        DecodedStream { index, codec }
    }

    #[test]
    fn a_decode_on_the_cpu_needs_no_ffmpeg() {
        let missing = &ToolProgram::External("no-such-ffmpeg".into());
        let not_cancelled = AtomicBool::new(false);
        for codec in VideoCodec::ALL {
            let picked = hardware_decoder(missing, &DecodeOn::Cpu, &[codec], &not_cancelled);
            assert_eq!(picked, Ok(None), "{codec}");
        }

        // a GPU by name needs ffmpeg's Vulkan to list it. VideoToolbox
        // takes no name
        if !cfg!(target_os = "macos") {
            let named = DecodeOn::Gpu("RTX".to_owned());
            let av1 = [VideoCodec::Av1];
            assert!(hardware_decoder(missing, &named, &av1, &not_cancelled).is_err());
            assert!(unlisted_decode_gpu(missing, "RTX", &not_cancelled).is_some());
        }
    }

    #[test]
    fn a_step_decodes_on_the_cpu_with_no_ffmpeg_run() {
        let missing = &ToolProgram::External("no-such-ffmpeg".into());
        let not_cancelled = AtomicBool::new(false);
        let av1 = [VideoCodec::Av1];
        let cpu = step_decoder(missing, &DecodeOn::Cpu, &av1, &not_cancelled).unwrap();
        let expected = StepDecoder {
            name: SOFTWARE_DECODER.to_owned(),
            hardware: None,
        };
        assert_eq!(cpu, expected);
        assert_eq!(
            stream_decoder_args(cpu.hardware.as_ref(), &[stream(0, VideoCodec::Av1)]),
            ["-c:0", "libdav1d"]
        );
    }

    #[test]
    fn a_step_refuses_a_gpu_no_listing_names_unless_it_was_cancelled() {
        // VideoToolbox takes no GPU's name
        if cfg!(target_os = "macos") {
            return;
        }

        let missing = &ToolProgram::External("no-such-ffmpeg".into());
        let named = DecodeOn::Gpu("RTX".to_owned());
        let hevc = [VideoCodec::Hevc];
        let resolved = |cancel| step_decoder(missing, &named, &hevc, &AtomicBool::new(cancel));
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

    #[test]
    fn an_av1_streams_decoder_is_named_for_each_api_and_the_cpu() {
        let gpus = [gpu(1, "NVIDIA GeForce RTX 3090", true, 0x2204)];
        let streams = [stream(0, VideoCodec::Hevc), stream(2, VideoCodec::Av1)];
        let args = |hardware: Option<&HardwareDecoder>, streams: &[DecodedStream]| {
            strs(&stream_decoder_args(hardware, streams)).join(" ")
        };

        // ffmpeg picks the HEVC stream's decoder
        assert_eq!(args(None, &streams), "-c:2 libdav1d");
        let vulkan = HardwareDecoder::vulkan(&gpus[0], &gpus);
        assert_eq!(
            args(Some(&vulkan), &streams),
            "-hwaccel vulkan -hwaccel_device 1 -c:2 av1"
        );
        for api in [
            HardwareApi::D3d11va,
            HardwareApi::Vaapi,
            HardwareApi::VideoToolbox,
        ] {
            let decoder = HardwareDecoder::platform(api);
            assert_eq!(
                args(Some(&decoder), &streams),
                format!("-hwaccel {} -c:2 av1", api.ffmpeg_name())
            );
        }

        // an HEVC stream alone takes the arguments it took before AV1
        let hevc = &streams[..1];
        assert_eq!(args(None, hevc), "");
        assert_eq!(
            args(Some(&vulkan), hevc),
            "-hwaccel vulkan -hwaccel_device 1"
        );
    }

    #[test]
    fn an_av1_track_is_decoded_as_av1_and_every_other_as_hevc() {
        let video = |codec: &str| {
            let Track::Video(mut video) = crate::testing::video(0) else {
                unreachable!("a video track");
            };
            video.common.codec = codec.to_owned();
            video
        };
        assert_eq!(decoder_pick_codec(&video("av1")), VideoCodec::Av1);
        assert_eq!(decoder_pick_codec(&video("hevc")), VideoCodec::Hevc);
        assert_eq!(decoder_pick_codec(&video("h264")), VideoCodec::Hevc);

        // ffmpeg's own AV1 decoder has no software to go on in
        assert!(!falls_back_to_software(VideoCodec::Av1));
        assert!(falls_back_to_software(VideoCodec::Hevc));
    }

    #[test]
    fn a_fallback_warns_of_each_stream_whose_decoder_goes_on_in_software() {
        let decoder = HardwareDecoder::unopened_vulkan();
        let video = |at: u64, codec| (format!("video #{at}"), stream(at, codec));

        assert_eq!(decoder.fallback([video(0, VideoCodec::Av1)]), None);
        let fallback = decoder.fallback([video(0, VideoCodec::Hevc), video(1, VideoCodec::Av1)]);
        let fallback = fallback.expect("the HEVC stream falls back");
        assert_eq!(fallback.name, decoder.fallback_name());
        assert_eq!(fallback.warnings, [decoder.fallback_warning("video #0")]);
    }

    #[test]
    fn a_vulkan_gpu_without_a_codecs_extension_is_refused_it_without_a_trial() {
        let missing = ToolProgram::External("no-such-ffmpeg".into());
        let gpus = vec![gpu(0, "AMD Radeon(TM) Graphics", false, 0x164e)];
        let listed = VulkanProbe {
            gpus: gpus.clone(),
            opened: 0,
            decode_codecs: vec![VideoCodec::Hevc],
            encodes_hevc: false,
        };
        let not_cancelled = AtomicBool::new(false);
        let decodes = |decode_codecs: &[VideoCodec]| {
            vulkan_decodes(&missing, &listed, &gpus[0], decode_codecs, &not_cancelled)
        };

        // HEVC's trial cannot start, so it cannot tell
        let (codecs, refused) = decodes(&listed.decode_codecs);
        assert_eq!(codecs, [VideoCodec::Hevc]);
        let refused: Vec<VideoCodec> = refused.iter().map(|refusal| refusal.codec).collect();
        assert_eq!(refused, [VideoCodec::Av1]);

        // each codec is tried on its own
        let (codecs, refused) = decodes(&[VideoCodec::Av1]);
        assert_eq!(codecs, [VideoCodec::Av1]);
        let refused: Vec<VideoCodec> = refused.iter().map(|refusal| refusal.codec).collect();
        assert_eq!(refused, [VideoCodec::Hevc]);

        // a GPU without a decode extension is no decoder
        assert_eq!(decodes(&[]), (Vec::new(), Vec::new()));
    }

    /// The MD5 of the frames of the AV1 track of the Matroska file
    /// `source`, decoded on `hardware`, or on the CPU without it. `None`
    /// when the decode fails
    fn av1_frames_md5(source: &Path, hardware: Option<&HardwareDecoder>) -> Option<String> {
        let input = ["-i".into(), source.as_os_str().to_owned()];
        let args = frames_md5_args(hardware, VideoCodec::Av1, &input);
        let ffmpeg = crate::testing::ffmpeg();
        let run = run_fed_probe(&ffmpeg, &args, None, &AtomicBool::new(false))?;

        let md5 = frames_md5_in_log(&run.log).filter(|_| run.succeeded);
        md5.map(str::to_owned)
    }

    /// Runs on a GPU. `REMUXKIT_GPU_AV1_DECODERS` names the hardware APIs
    /// that decode AV1 on this machine, by ffmpeg's names, such as
    /// `vulkan,d3d11va`. The pick of each for an AV1 source passes its
    /// trial. Each decodes the synthetic AV1 source into dav1d's frames
    #[test]
    #[ignore = "needs a GPU"]
    fn gpu_each_api_that_decodes_av1_here_is_picked_and_decodes_it_as_the_cpu() {
        let apis = crate::testing::gpu_av1_decoders();
        if apis.is_empty() {
            eprintln!("REMUXKIT_GPU_AV1_DECODERS names no API, so nothing is decoded");
            return;
        }
        let _gpu = crate::testing::gpu_lock();
        let ffmpeg = crate::testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let source = DynamicHdrAv1Source::write(&ffmpeg, dir.path());
        let cpu_frames = av1_frames_md5(&source.matroska, None).expect("dav1d decodes the source");

        for api in apis {
            let decoder = av1_decoder_through(&ffmpeg, api);
            let frames = av1_frames_md5(&source.matroska, Some(&decoder));
            assert_eq!(frames.as_ref(), Some(&cpu_frames), "{}", decoder.name);
        }
    }
}
