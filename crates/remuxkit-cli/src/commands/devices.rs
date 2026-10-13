use remuxkit_core::spec::{VideoCodec, VideoEncoder};
use remuxkit_core::tools::{
    DecodeGpu, Devices, EncodeDevice, RefusedEncode, Tools, platform_decoder_name,
};

use crate::progress;
use crate::theme::{DIM, Theme};

/// Print what this machine decodes and encodes on, one entry per line
pub(crate) async fn run(tools: &Tools) {
    let surveying = progress::spinner("Trying the encoders on each GPU…");
    let devices = tools.devices().await;
    surveying.finish_and_clear();

    anstream::print!("{}", render(&devices, &Theme::detect()));
}

/// The `Decode on` entries, then the `Encode on` entries
fn render(devices: &Devices, th: &Theme) -> String {
    let mut out = render_decode(&devices.decode_gpus, th);
    out.push_str(&render_encode(&devices.encode, &devices.refused, th));

    out
}

/// A `Decode on` heading, then a line for the CPU and one for each GPU.
/// The entry that decodes by default ends in `default`. With no GPU that
/// decodes by default, a line for the platform's own decoder carries that
/// mark
fn render_decode(gpus: &[DecodeGpu], th: &Theme) -> String {
    let default = th.paint(DIM, "  default");
    let mut out = format!("{}  CPU\n", super::remux::label(th, "Decode on"));
    if !gpus.iter().any(|gpu| gpu.decodes_by_default) {
        out.push_str(&format!("  {}{default}\n", platform_decoder_name()));
    }

    for gpu in gpus {
        let marked = if gpu.decodes_by_default {
            default.as_str()
        } else {
            ""
        };
        out.push_str(&format!("  {}{marked}\n", gpu.name));
    }

    out
}

/// An `Encode on` heading, then a line for the CPU with its codecs, and one
/// for each GPU and encoder whose trial passed, with its codecs. The line
/// of an encoder's default GPU ends in `default`. Then each refusal an
/// update may lift, dimmed, with its reason. A refusal of another vendor's
/// encoder is left out
fn render_encode(encode: &[EncodeDevice], refused: &[RefusedEncode], th: &Theme) -> String {
    let codec_list = |codecs: &[VideoCodec]| {
        let names: Vec<&str> = codecs.iter().map(|codec| codec.probe_name()).collect();
        names.join(", ")
    };
    let default = th.paint(DIM, "  default");
    let mut out = super::remux::label(th, "Encode on");
    out.push_str(&format!("  CPU  {}\n", codec_list(&VideoCodec::ALL)));
    for device in encode {
        let marked = if device.encodes_by_default {
            default.as_str()
        } else {
            ""
        };
        let entry = encode_entry(device.gpu.as_deref(), device.encoder);
        out.push_str(&format!(
            "  {entry}  {}{marked}\n",
            codec_list(&device.codecs)
        ));
    }

    for refusal in refused.iter().filter(|refusal| refusal.encoder_fits_gpu) {
        let entry = encode_entry(refusal.gpu.as_deref(), refusal.encoder);
        let line = format!("{entry}  {}", refusal.reason);
        out.push_str(&format!("  {}\n", th.paint(DIM, line)));
    }

    out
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
            render_decode(&gpus, &Theme::plain()),
            "Decode on:\n  CPU\n  Discrete GPU  default\n  Integrated GPU\n"
        );

        // the platform's own decoder takes over when no GPU decodes by
        // default
        let platform = platform_decoder_name();
        assert_eq!(
            render_decode(&[], &Theme::plain()),
            format!("Decode on:\n  CPU\n  {platform}  default\n")
        );
        let lone = [decode_gpu("Integrated GPU", false)];
        assert_eq!(
            render_decode(&lone, &Theme::plain()),
            format!("Decode on:\n  CPU\n  {platform}  default\n  Integrated GPU\n")
        );
    }

    #[test]
    fn each_encoder_is_listed_on_its_gpu_and_only_a_refusal_an_update_may_lift_shows() {
        let passed = |gpu: &str, encoder: VideoEncoder, encodes_by_default| EncodeDevice {
            gpu: Some(gpu.to_owned()),
            encoder,
            codecs: vec![VideoCodec::Hevc],
            quality_scale: encoder.quality_scale(VideoCodec::Hevc),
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
        };

        assert_eq!(
            render(&devices, &Theme::plain()),
            "Decode on:\n  CPU\n  GPU X  default\n\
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
            codecs: vec![VideoCodec::Hevc],
            quality_scale: VideoEncoder::VideoToolbox.quality_scale(VideoCodec::Hevc),
            encodes_by_default: true,
        };
        assert_eq!(
            render_encode(&[videotoolbox], &[], &Theme::plain()),
            "Encode on:\n  CPU  hevc, av1\n  videotoolbox  hevc  default\n"
        );
    }
}
