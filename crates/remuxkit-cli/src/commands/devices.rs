use remuxkit_core::spec::{VideoCodec, VideoEncoder};
use remuxkit_core::tools::{
    DefaultDecoder, Devices, EncodeDevice, RefusedCodec, RefusedEncode, Tools,
    platform_decoder_name,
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
    let mut out = render_decode(devices, th);
    out.push_str(&render_encode(&devices.encode, &devices.refused, th));

    out
}

/// A `Decode on` heading, then a line for the CPU with its codecs. A line
/// for the platform's own decoder follows where it decodes a codec by
/// default. Then comes a line for each GPU. Each of these lines lists the
/// codecs its decoder decodes. A line ends in `default` where each of its
/// codecs decodes there by default. The CPU's line names its codecs after
/// `default` where it decodes only some by default. Each codec refused on
/// a decoder follows the decoder's line, indented and dimmed, with the
/// reason. Each GPU that decodes no codec follows the GPUs, dimmed, with
/// its refused codecs. Where the CPU decodes a codec in place of the
/// platform's own decoder, that decoder's line comes last, dimmed. Its
/// reason follows on the line, or its refused codecs under it
fn render_decode(devices: &Devices, th: &Theme) -> String {
    let default = th.paint(DIM, "  default");
    let on_cpu: Vec<VideoCodec> = (VideoCodec::ALL.into_iter())
        .filter(|&codec| matches!(devices.default_decoder(codec), DefaultDecoder::Cpu))
        .collect();
    let cpu_mark = match on_cpu.len() {
        0 => String::new(),
        all if all == VideoCodec::ALL.len() => default.clone(),
        _ => th.paint(DIM, format!("  default for {}", codec_list(on_cpu.clone()))),
    };
    let cpu = decode_entry("CPU", &VideoCodec::ALL);
    let label = super::remux::label(th, "Decode on");
    let mut out = format!("{label}  {cpu}{cpu_mark}\n");
    let platform = &devices.platform_decoder;
    if !platform.codecs.is_empty() {
        let entry = decode_entry(platform_decoder_name(), &platform.codecs);
        out.push_str(&format!("  {entry}{default}\n"));
        out.push_str(&refused_codec_lines(&platform.refused_codecs, th));
    }

    for gpu in &devices.decode_gpus {
        let marked = if gpu.decodes_by_default {
            default.as_str()
        } else {
            ""
        };
        let entry = decode_entry(&gpu.label(), &gpu.codecs);
        out.push_str(&format!("  {entry}{marked}\n"));
        out.push_str(&refused_codec_lines(&gpu.refused_codecs, th));
    }

    for refused in &devices.refused_decode_gpus {
        out.push_str(&format!("  {}\n", th.paint(DIM, refused.label())));
        out.push_str(&refused_codec_lines(&refused.refused_codecs, th));
    }

    // the platform's own decoder decodes none of the codecs left to it
    if !on_cpu.is_empty() && platform.codecs.is_empty() {
        let name = platform_decoder_name();
        if let Some(reason) = &platform.refusal {
            out.push_str(&format!(
                "  {}\n",
                th.paint(DIM, format!("{name}  {reason}"))
            ));
        } else if !platform.refused_codecs.is_empty() {
            out.push_str(&format!("  {}\n", th.paint(DIM, name)));
            out.push_str(&refused_codec_lines(&platform.refused_codecs, th));
        }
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
        out.push_str(&refused_codec_lines(&device.refused_codecs, th));
    }

    for refusal in refused.iter().filter(|refusal| refusal.encoder_fits_gpu) {
        let entry = encode_entry(refusal.gpu.as_deref(), refusal.encoder);
        let line = format!("{entry}  {}", refusal.reason);
        out.push_str(&format!("  {}\n", th.paint(DIM, line)));
    }

    out
}

/// How a `Decode on` line names a decoder and its codecs: `NVIDIA GeForce
/// RTX 3090 (Vulkan)  hevc, av1`
fn decode_entry(name: &str, codecs: &[VideoCodec]) -> String {
    format!("{name}  {}", codec_list(codecs.iter().copied()))
}

/// A line for each codec of `refused`, indented under its device's line
/// and dimmed, with the reason
fn refused_codec_lines(refused: &[RefusedCodec], th: &Theme) -> String {
    let line = |refusal: &RefusedCodec| {
        let line = format!("{}  {}", refusal.codec.probe_name(), refusal.reason);
        format!("    {}\n", th.paint(DIM, line))
    };

    refused.iter().map(line).collect()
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
    use remuxkit_core::tools::{DecodeGpu, DeviceCodec, PlatformDecoder, RefusedDecodeGpu};

    use super::*;

    /// A GPU that decodes HEVC and AV1
    fn decode_gpu(name: &str, decodes_by_default: bool) -> DecodeGpu {
        DecodeGpu {
            name: name.to_owned(),
            decodes_by_default,
            codecs: VideoCodec::ALL.to_vec(),
            refused_codecs: Vec::new(),
        }
    }

    /// `codec`, refused for `reason`
    fn refused(codec: VideoCodec, reason: &str) -> RefusedCodec {
        RefusedCodec {
            codec,
            reason: reason.to_owned(),
        }
    }

    /// The platform's own decoder, which decodes `codecs`
    fn platform_decoding(codecs: &[VideoCodec]) -> PlatformDecoder {
        PlatformDecoder {
            codecs: codecs.to_vec(),
            ..PlatformDecoder::default()
        }
    }

    /// The platform's own decoder, which does not decode for `refusal`
    fn platform_refused(refusal: &str) -> PlatformDecoder {
        PlatformDecoder {
            refusal: Some(refusal.to_owned()),
            ..PlatformDecoder::default()
        }
    }

    /// The `Decode on` lines of `gpus`, `refused` and `platform_decoder`
    fn decode_lines(
        gpus: &[DecodeGpu],
        refused: &[RefusedDecodeGpu],
        platform_decoder: PlatformDecoder,
    ) -> String {
        let devices = Devices {
            decode_gpus: gpus.to_vec(),
            refused_decode_gpus: refused.to_vec(),
            platform_decoder,
            ..Devices::default()
        };

        render_decode(&devices, &Theme::plain())
    }

    #[test]
    fn the_cpu_comes_first_and_the_default_is_marked() {
        let gpus = [
            decode_gpu("Discrete GPU", true),
            decode_gpu("Integrated GPU", false),
        ];
        assert_eq!(
            decode_lines(&gpus, &[], PlatformDecoder::default()),
            "Decode on:\n  CPU  hevc, av1\n  Discrete GPU (Vulkan)  hevc, av1  default\n  \
             Integrated GPU (Vulkan)  hevc, av1\n"
        );

        // the platform's own decoder takes over when no GPU decodes by
        // default
        let platform = platform_decoder_name();
        let decodes_all = platform_decoding(&VideoCodec::ALL);
        assert_eq!(
            decode_lines(&[], &[], decodes_all.clone()),
            format!("Decode on:\n  CPU  hevc, av1\n  {platform}  hevc, av1  default\n")
        );
        let lone = [decode_gpu("Integrated GPU", false)];
        assert_eq!(
            decode_lines(&lone, &[], decodes_all),
            format!(
                "Decode on:\n  CPU  hevc, av1\n  {platform}  hevc, av1  default\n  \
                 Integrated GPU (Vulkan)  hevc, av1\n"
            )
        );

        // the CPU decodes by default where the platform's own decoder
        // cannot decode. That decoder's line comes last with the reason
        let missing = platform_refused("libva-drm.so.2 is not installed");
        assert_eq!(
            decode_lines(&[], &[], missing.clone()),
            format!(
                "Decode on:\n  CPU  hevc, av1  default\n  \
                 {platform}  libva-drm.so.2 is not installed\n"
            )
        );
        assert_eq!(
            decode_lines(&lone, &[], missing.clone()),
            format!(
                "Decode on:\n  CPU  hevc, av1  default\n  Integrated GPU (Vulkan)  hevc, av1\n  \
                 {platform}  libva-drm.so.2 is not installed\n"
            )
        );
        assert_eq!(
            decode_lines(&gpus, &[], missing),
            "Decode on:\n  CPU  hevc, av1\n  Discrete GPU (Vulkan)  hevc, av1  default\n  \
             Integrated GPU (Vulkan)  hevc, av1\n",
            "a GPU that decodes by default leaves the platform's decoder out"
        );
    }

    #[test]
    fn a_gpu_that_decodes_wrong_frames_follows_the_gpus_with_the_reason() {
        // its decode is refused, so the platform's own decoder decodes by
        // default
        let wrong_frames = "decodes 10-bit frames other than the CPU's";
        let wrong = [RefusedDecodeGpu {
            name: "Intel(R) Graphics".to_owned(),
            refused_codecs: VideoCodec::ALL
                .map(|codec| refused(codec, wrong_frames))
                .into(),
        }];
        let platform = platform_decoder_name();
        assert_eq!(
            decode_lines(&[], &wrong, platform_decoding(&VideoCodec::ALL)),
            format!(
                "Decode on:\n  CPU  hevc, av1\n  {platform}  hevc, av1  default\n  \
                 Intel(R) Graphics (Vulkan)\n    hevc  {wrong_frames}\n    av1  {wrong_frames}\n"
            )
        );

        // without libva, the CPU decodes by default. The refused GPU comes
        // ahead of the platform's decoder
        let missing = platform_refused("libva-drm.so.2 is not installed");
        assert_eq!(
            decode_lines(&[], &wrong, missing),
            format!(
                "Decode on:\n  CPU  hevc, av1  default\n  \
                 Intel(R) Graphics (Vulkan)\n    hevc  {wrong_frames}\n    av1  {wrong_frames}\n  \
                 {platform}  libva-drm.so.2 is not installed\n"
            )
        );
    }

    #[test]
    fn each_codec_shows_what_decodes_it_by_default_and_why_a_decoder_does_not() {
        let older = DecodeGpu {
            codecs: vec![VideoCodec::Hevc],
            refused_codecs: vec![refused(VideoCodec::Av1, "no Vulkan decode here")],
            ..decode_gpu("Older GPU", true)
        };
        let older_lines = "  Older GPU (Vulkan)  hevc  default\n    av1  no Vulkan decode here\n";
        let platform = platform_decoder_name();
        // the platform's own decoder decodes AV1 in the GPU's place
        assert_eq!(
            decode_lines(
                std::slice::from_ref(&older),
                &[],
                platform_decoding(&[VideoCodec::Av1])
            ),
            format!("Decode on:\n  CPU  hevc, av1\n  {platform}  av1  default\n{older_lines}")
        );

        // else the CPU does. The platform's decoder comes last with why
        let no_av1 = PlatformDecoder {
            refused_codecs: vec![refused(VideoCodec::Av1, "no decode there")],
            ..PlatformDecoder::default()
        };
        assert_eq!(
            decode_lines(std::slice::from_ref(&older), &[], no_av1.clone()),
            format!(
                "Decode on:\n  CPU  hevc, av1  default for av1\n{older_lines}  \
                 {platform}\n    av1  no decode there\n"
            )
        );

        // the platform's own decoder, by default, with the codecs its
        // trials passed
        let hevc_only = PlatformDecoder {
            codecs: vec![VideoCodec::Hevc],
            ..no_av1
        };
        assert_eq!(
            decode_lines(&[], &[], hevc_only),
            format!(
                "Decode on:\n  CPU  hevc, av1  default for av1\n  \
                 {platform}  hevc  default\n    av1  no decode there\n"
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
            ..Devices::default()
        };

        assert_eq!(
            render(&devices, &Theme::plain()),
            "Decode on:\n  CPU  hevc, av1\n  GPU X (Vulkan)  hevc, av1  default\n\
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
