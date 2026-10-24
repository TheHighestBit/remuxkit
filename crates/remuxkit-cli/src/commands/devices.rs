use remuxkit_core::spec::{VideoCodec, VideoEncoder};
use remuxkit_core::tools::{
    DecodeGpu, Devices, EncodeDevice, RefusedDecodeGpu, RefusedEncode, Tools, platform_decoder_name,
};

use crate::progress;
use crate::theme::{DIM, Theme};

/// Print what this machine decodes and encodes on, one entry per line
pub(crate) async fn run(tools: &Tools) {
    let surveying = progress::spinner("Trying each GPU's decode and encoders…");
    let devices = tools.devices().await;
    surveying.finish_and_clear();

    anstream::print!("{}", render(&devices, &Theme::detect()));
}

/// The `Decode on` entries, then the `Encode on` entries
fn render(devices: &Devices, th: &Theme) -> String {
    let refusal = devices.platform_decoder_refusal.as_deref();
    let mut out = render_decode(
        &devices.decode_gpus,
        &devices.refused_decode_gpus,
        refusal,
        th,
    );
    out.push_str(&render_encode(&devices.encode, &devices.refused, th));

    out
}

/// A `Decode on` heading, then a line for the CPU and one for each GPU.
/// Each GPU of `refused` follows the GPUs, dimmed, with its reason. The
/// entry that decodes by default ends in `default`. With no GPU that
/// decodes by default, a line for the platform's own decoder carries that
/// mark. With `platform_refusal`, the CPU carries the mark in that
/// decoder's place. The decoder's line then comes last, dimmed, with the
/// reason
fn render_decode(
    gpus: &[DecodeGpu],
    refused: &[RefusedDecodeGpu],
    platform_refusal: Option<&str>,
    th: &Theme,
) -> String {
    let default = th.paint(DIM, "  default");
    let no_default_gpu = !gpus.iter().any(|gpu| gpu.decodes_by_default);
    let cpu_by_default = no_default_gpu && platform_refusal.is_some();
    let cpu_mark = if cpu_by_default { default.as_str() } else { "" };
    let mut out = format!("{}  CPU{cpu_mark}\n", super::remux::label(th, "Decode on"));
    if no_default_gpu && platform_refusal.is_none() {
        out.push_str(&format!("  {}{default}\n", platform_decoder_name()));
    }

    for gpu in gpus {
        let marked = if gpu.decodes_by_default {
            default.as_str()
        } else {
            ""
        };
        out.push_str(&format!("  {}{marked}\n", gpu.label()));
    }

    for refusal in refused {
        let line = format!("{}  {}", refusal.label(), refusal.reason);
        out.push_str(&format!("  {}\n", th.paint(DIM, line)));
    }

    if cpu_by_default && let Some(reason) = platform_refusal {
        let line = format!("{}  {reason}", platform_decoder_name());
        out.push_str(&format!("  {}\n", th.paint(DIM, line)));
    }

    out
}

/// An `Encode on` heading, then a line for the CPU with its codecs, and one
/// for each GPU and encoder whose trial passed, with its codecs. The line
/// of an encoder's default GPU ends in `default`. Each codec refused on
/// the GPU follows its line, indented and dimmed, with its reason. Then
/// each encoder refused on a GPU, where an update may lift the refusal,
/// dimmed, with its reason. A refusal of another vendor's encoder is left
/// out
fn render_encode(encode: &[EncodeDevice], refused: &[RefusedEncode], th: &Theme) -> String {
    let default = th.paint(DIM, "  default");
    let mut out = super::remux::label(th, "Encode on");
    out.push_str(&format!("  CPU  {}\n", codec_list(VideoCodec::ALL)));
    for device in encode {
        let marked = if device.encodes_by_default {
            default.as_str()
        } else {
            ""
        };
        let entry = encode_entry(device.gpu.as_deref(), device.encoder);
        let codecs = codec_list(device.codecs.iter().map(|encoded| encoded.codec));
        out.push_str(&format!("  {entry}  {codecs}{marked}\n"));

        for refusal in &device.refused_codecs {
            let line = format!("{}  {}", refusal.codec.probe_name(), refusal.reason);
            out.push_str(&format!("    {}\n", th.paint(DIM, line)));
        }
    }

    for refusal in refused.iter().filter(|refusal| refusal.encoder_fits_gpu) {
        let entry = encode_entry(refusal.gpu.as_deref(), refusal.encoder);
        let line = format!("{entry}  {}", refusal.reason);
        out.push_str(&format!("  {}\n", th.paint(DIM, line)));
    }

    out
}

/// The names of `codecs` as `--encode` takes them, joined by commas:
/// `hevc, av1`
fn codec_list(codecs: impl IntoIterator<Item = VideoCodec>) -> String {
    let names: Vec<&str> = codecs.into_iter().map(VideoCodec::probe_name).collect();

    names.join(", ")
}

/// How an `Encode on` line names a GPU and an encoder: `NVIDIA GeForce
/// RTX 3090 · nvenc`. The encoder goes by the name `--encoder` takes. An
/// encoder that picks its own GPU goes by its name alone
fn encode_entry(gpu: Option<&str>, encoder: VideoEncoder) -> String {
    match gpu {
        Some(gpu) => format!("{gpu} · {}", encoder.name()),
        None => encoder.name().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::tools::{DeviceCodec, RefusedCodec};

    use super::*;

    fn decode_gpu(name: &str, decodes_by_default: bool) -> DecodeGpu {
        DecodeGpu {
            name: name.to_owned(),
            decodes_by_default,
        }
    }

    #[test]
    fn the_cpu_comes_first_and_the_default_is_marked() {
        let gpus = [
            decode_gpu("Discrete GPU", true),
            decode_gpu("Integrated GPU", false),
        ];
        assert_eq!(
            render_decode(&gpus, &[], None, &Theme::plain()),
            "Decode on:\n  CPU\n  Discrete GPU (Vulkan)  default\n  Integrated GPU (Vulkan)\n"
        );

        // the platform's own decoder takes over when no GPU decodes by
        // default
        let platform = platform_decoder_name();
        assert_eq!(
            render_decode(&[], &[], None, &Theme::plain()),
            format!("Decode on:\n  CPU\n  {platform}  default\n")
        );
        let lone = [decode_gpu("Integrated GPU", false)];
        assert_eq!(
            render_decode(&lone, &[], None, &Theme::plain()),
            format!("Decode on:\n  CPU\n  {platform}  default\n  Integrated GPU (Vulkan)\n")
        );

        // the CPU decodes by default where the platform's own decoder
        // cannot decode. That decoder's line comes last with the reason
        let missing = Some("libva-drm.so.2 is not installed");
        assert_eq!(
            render_decode(&[], &[], missing, &Theme::plain()),
            format!("Decode on:\n  CPU  default\n  {platform}  libva-drm.so.2 is not installed\n")
        );
        assert_eq!(
            render_decode(&lone, &[], missing, &Theme::plain()),
            format!(
                "Decode on:\n  CPU  default\n  Integrated GPU (Vulkan)\n  \
                 {platform}  libva-drm.so.2 is not installed\n"
            )
        );
        assert_eq!(
            render_decode(&gpus, &[], missing, &Theme::plain()),
            "Decode on:\n  CPU\n  Discrete GPU (Vulkan)  default\n  Integrated GPU (Vulkan)\n",
            "a GPU that decodes by default leaves the platform's decoder out"
        );
    }

    #[test]
    fn a_gpu_that_decodes_wrong_frames_follows_the_gpus_with_the_reason() {
        // its decode is refused, so the platform's own decoder decodes by
        // default
        let wrong = [RefusedDecodeGpu {
            name: "Intel(R) Graphics".to_owned(),
            reason: "decodes 10-bit HEVC into frames other than the CPU's".to_owned(),
        }];
        let platform = platform_decoder_name();
        assert_eq!(
            render_decode(&[], &wrong, None, &Theme::plain()),
            format!(
                "Decode on:\n  CPU\n  {platform}  default\n  \
                 Intel(R) Graphics (Vulkan)  decodes 10-bit HEVC into frames other than the CPU's\n"
            )
        );

        // without libva, the CPU decodes by default. The refused GPU comes
        // ahead of the platform's decoder
        let missing = Some("libva-drm.so.2 is not installed");
        assert_eq!(
            render_decode(&[], &wrong, missing, &Theme::plain()),
            format!(
                "Decode on:\n  CPU  default\n  \
                 Intel(R) Graphics (Vulkan)  decodes 10-bit HEVC into frames other than the CPU's\n  \
                 {platform}  libva-drm.so.2 is not installed\n"
            )
        );
    }

    #[test]
    fn each_encoder_is_listed_on_its_gpu_and_only_a_refusal_an_update_may_lift_shows() {
        let passed = |gpu: &str, encoder: VideoEncoder, encodes_by_default| EncodeDevice {
            gpu: Some(gpu.to_owned()),
            encoder,
            codecs: vec![DeviceCodec::own(encoder, VideoCodec::Hevc)],
            refused_codecs: Vec::new(),
            encodes_by_default,
        };
        let refusal = |gpu: &str, encoder, reason: &str, encoder_fits_gpu| RefusedEncode {
            gpu: Some(gpu.to_owned()),
            encoder,
            reason: reason.to_owned(),
            encoder_fits_gpu,
        };
        let devices = Devices {
            decode_gpus: vec![decode_gpu("GPU X", true)],
            encode: vec![
                passed("GPU X", VideoEncoder::Nvenc, true),
                passed("GPU X", VideoEncoder::Vulkan, true),
                passed("iGPU", VideoEncoder::Amf, true),
            ],
            refused: vec![
                refusal("GPU X", VideoEncoder::Amf, "no AMF on it", false),
                refusal("iGPU", VideoEncoder::Vulkan, "no Main 10", true),
            ],
            refused_decode_gpus: Vec::new(),
            platform_decoder_refusal: None,
        };

        assert_eq!(
            render(&devices, &Theme::plain()),
            "Decode on:\n  CPU\n  GPU X (Vulkan)  default\n\
             Encode on:\n  CPU  hevc, av1\n\
             \x20 GPU X · nvenc  hevc  default\n\
             \x20 GPU X · vulkan  hevc  default\n\
             \x20 iGPU · amf  hevc  default\n\
             \x20 iGPU · vulkan  no Main 10\n"
        );

        // VideoToolbox picks its own GPU
        let videotoolbox = EncodeDevice {
            gpu: None,
            encoder: VideoEncoder::VideoToolbox,
            codecs: vec![DeviceCodec::own(
                VideoEncoder::VideoToolbox,
                VideoCodec::Hevc,
            )],
            refused_codecs: Vec::new(),
            encodes_by_default: true,
        };
        assert_eq!(
            render_encode(&[videotoolbox], &[], &Theme::plain()),
            "Encode on:\n  CPU  hevc, av1\n  videotoolbox  hevc  default\n"
        );
    }

    #[test]
    fn a_gpus_codecs_are_listed_and_a_refused_one_follows_its_line_with_the_reason() {
        let quick_sync = |codec| DeviceCodec::own(VideoEncoder::Qsv, codec);
        let arc = EncodeDevice {
            gpu: Some("Intel(R) Arc(TM) A770 Graphics".to_owned()),
            encoder: VideoEncoder::Qsv,
            codecs: vec![quick_sync(VideoCodec::Hevc), quick_sync(VideoCodec::Av1)],
            refused_codecs: Vec::new(),
            encodes_by_default: true,
        };
        let old_runtime =
            "this driver's VPL runtime 2.9 writes no HDR10 values into AV1. 2.11 and later do";
        let iris = EncodeDevice {
            gpu: Some("Intel(R) Iris(R) Xe Graphics".to_owned()),
            codecs: vec![quick_sync(VideoCodec::Hevc)],
            refused_codecs: vec![RefusedCodec {
                codec: VideoCodec::Av1,
                reason: old_runtime.to_owned(),
            }],
            encodes_by_default: false,
            ..arc.clone()
        };
        assert_eq!(
            render_encode(&[arc, iris], &[], &Theme::plain()),
            format!(
                "Encode on:\n  CPU  hevc, av1\n\
                 \x20 Intel(R) Arc(TM) A770 Graphics · qsv  hevc, av1  default\n\
                 \x20 Intel(R) Iris(R) Xe Graphics · qsv  hevc\n\
                 \x20   av1  {old_runtime}\n"
            )
        );
    }
}
