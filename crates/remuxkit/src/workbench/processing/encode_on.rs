use std::collections::BTreeMap;

use iced::widget::{Id, column};
use remuxkit_core::spec::{TrackRef, VideoCodec, VideoEncode, VideoEncoder};
use remuxkit_core::tools::{Devices, EncodeDevice};

use crate::focus::Focus;
use crate::theme::Element;
use crate::widgets;
use crate::workbench::Message;

const ENCODE_ON: Id = Id::new("processing.encode_on");

/// What a video track can encode on, and what is picked
#[derive(Debug, Clone, Copy)]
pub struct EncodeOnFacts<'a> {
    /// What this machine encodes on. `None` while the survey runs
    pub devices: Option<&'a Devices>,
    /// The GPU each GPU encoder runs on, by its full name. An encoder left
    /// out runs on its default GPU
    pub encode_gpus: &'a BTreeMap<VideoEncoder, String>,
    /// The encoder a track's encode starts on when it is switched on
    pub starts_on: VideoEncoder,
}

/// An encoder, and the GPU it runs on. It is one entry of the `Encode on`
/// picker
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeOnPick {
    pub encoder: VideoEncoder,
    /// `None` for the CPU, and for VideoToolbox, which picks its own GPU
    pub gpu: Option<String>,
    /// The codecs the entry encodes, HEVC first, each with the quality an
    /// encode of it starts at on the GPU's scale. VA-API on an Intel GPU
    /// starts HEVC at Quick Sync's ICQ. Empty for the CPU, which encodes
    /// every codec at the encoder's own start
    pub codecs: Vec<(VideoCodec, u8)>,
}

impl EncodeOnPick {
    pub const CPU: EncodeOnPick = EncodeOnPick {
        encoder: VideoEncoder::Cpu,
        gpu: None,
        codecs: Vec::new(),
    };

    /// The entry of `device`, with each codec it encodes at its start on
    /// the GPU's scale
    pub(super) fn of(device: &EncodeDevice) -> EncodeOnPick {
        let codecs = (device.codecs.iter())
            .map(|encoded| (encoded.codec, encoded.quality_scale.start))
            .collect();

        EncodeOnPick {
            encoder: device.encoder,
            gpu: device.gpu.clone(),
            codecs,
        }
    }

    /// Whether the entry encodes `codec`. The CPU encodes every codec
    pub(super) fn encodes(&self, codec: VideoCodec) -> bool {
        self.encoder == VideoEncoder::Cpu || self.quality_start(codec).is_some()
    }

    /// The quality an encode of `codec` starts at on the entry, on the
    /// GPU's scale. `None` for the CPU, and for a codec the entry does not
    /// encode
    pub(super) fn quality_start(&self, codec: VideoCodec) -> Option<u8> {
        (self.codecs.iter()).find_map(|&(encoded, start)| (encoded == codec).then_some(start))
    }
}

impl std::fmt::Display for EncodeOnPick {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&encode_on_label(self.gpu.as_deref(), self.encoder))
    }
}

/// The picker of what `track` encodes on. It shows the encoder of `encode`
/// on its GPU. With the encode off, it shows the encoder an encode starts
/// on. Each refusal that a driver or a runtime may lift shows in a warning
/// strip below the picker, with the reason in its tooltip
pub(super) fn encode_on_picker<'a>(
    focus: &Focus,
    track: TrackRef,
    encode: Option<VideoEncode>,
    facts: EncodeOnFacts<'_>,
) -> Element<'a, Message> {
    let encoder = encode.map_or(facts.starts_on, |encode| encode.encoder);
    let choices = encode_on_choices(facts.devices);
    let shown = shown_pick(facts, encoder);
    let shown_start = encode.and_then(|encode| shown.as_ref()?.quality_start(encode.codec));
    // a pick sets the encoder's GPU for every file. Stepping with ←/→ would
    // set it for each entry passed
    let list = super::picker(focus, ENCODE_ON, choices, shown, move |pick| {
        Message::PickEncodeOn(track, pick, shown_start)
    })
    .placeholder(encoder.label())
    .without_steps();
    let list = widgets::hinted(
        list,
        "a GPU encodes many times faster · it needs more bytes for the same picture",
    );

    let refused = (facts.devices.iter())
        .flat_map(|devices| &devices.refused)
        .filter(|refusal| refusal.encoder_fits_gpu)
        .map(|refusal| {
            let label = encode_on_label(refusal.gpu.as_deref(), refusal.encoder);
            super::refusal_line(label, refusal.reason.clone())
        });

    let control = column![list].extend(super::refusals(refused)).spacing(6);

    super::labelled_above("Encode on", control)
}

/// The entries of the `Encode on` picker. `CPU` comes first, then each GPU
/// and encoder whose trial passed, in the survey's order. Only `CPU` shows
/// while the survey runs
fn encode_on_choices(devices: Option<&Devices>) -> Vec<EncodeOnPick> {
    let passed = (devices.iter())
        .flat_map(|devices| &devices.encode)
        .map(EncodeOnPick::of);

    std::iter::once(EncodeOnPick::CPU).chain(passed).collect()
}

/// How the picker names a GPU and an encoder: `NVIDIA GeForce RTX 3090 ·
/// NVENC`. Without a GPU, the encoder goes by its name alone
pub(crate) fn encode_on_label(gpu: Option<&str>, encoder: VideoEncoder) -> String {
    match gpu {
        Some(gpu) => format!("{gpu} · {}", encoder.label()),
        None => encoder.label().to_owned(),
    }
}

/// `encoder` on the GPU it runs on. `None` when the survey has not found
/// the encoder
fn shown_pick(facts: EncodeOnFacts<'_>, encoder: VideoEncoder) -> Option<EncodeOnPick> {
    match encoder {
        VideoEncoder::Cpu => Some(EncodeOnPick::CPU),
        _ => picked_device(facts, encoder).map(EncodeOnPick::of),
    }
}

/// The survey's entry of `encoder` on the GPU a job encodes on. That GPU
/// is the one `encode_gpus` names for the encoder, else the encoder's
/// default GPU. `None` for the CPU, and when the survey has not found the
/// encoder
pub(super) fn picked_device<'f>(
    facts: EncodeOnFacts<'f>,
    encoder: VideoEncoder,
) -> Option<&'f EncodeDevice> {
    let of_encoder = || {
        (facts.devices.iter())
            .flat_map(|devices| &devices.encode)
            .filter(move |device| device.encoder == encoder)
    };
    let named = (facts.encode_gpus.get(&encoder))
        .and_then(|named| of_encoder().find(|device| device.gpu.as_ref() == Some(named)));

    named.or_else(|| of_encoder().find(|device| device.encodes_by_default))
}

#[cfg(test)]
mod tests {
    use remuxkit_core::tools::DeviceCodec;

    use super::*;

    fn device(gpu: &str, encoder: VideoEncoder, encodes_by_default: bool) -> EncodeDevice {
        EncodeDevice {
            gpu: Some(gpu.to_owned()),
            encoder,
            codecs: vec![DeviceCodec::own(encoder, VideoCodec::Hevc)],
            refused_codecs: Vec::new(),
            encodes_by_default,
        }
    }

    /// Two GPUs that both encode through Vulkan, the first by default, and
    /// NVENC on the second
    fn two_gpus() -> Devices {
        Devices {
            encode: vec![
                device("GPU A", VideoEncoder::Vulkan, true),
                device("GPU B", VideoEncoder::Nvenc, true),
                device("GPU B", VideoEncoder::Vulkan, false),
            ],
            ..Devices::default()
        }
    }

    fn facts<'a>(
        devices: Option<&'a Devices>,
        encode_gpus: &'a BTreeMap<VideoEncoder, String>,
    ) -> EncodeOnFacts<'a> {
        EncodeOnFacts {
            devices,
            encode_gpus,
            starts_on: VideoEncoder::Cpu,
        }
    }

    #[test]
    fn the_cpu_comes_first_then_each_gpu_and_encoder_that_passed() {
        let labels = |devices: Option<&Devices>| -> Vec<String> {
            (encode_on_choices(devices).iter())
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(labels(None), ["CPU"]);
        assert_eq!(
            labels(Some(&two_gpus())),
            ["CPU", "GPU A · Vulkan", "GPU B · NVENC", "GPU B · Vulkan"]
        );

        // VideoToolbox picks its own GPU
        let mac = Devices {
            encode: vec![EncodeDevice {
                gpu: None,
                ..device("", VideoEncoder::VideoToolbox, true)
            }],
            ..Devices::default()
        };
        assert_eq!(labels(Some(&mac)), ["CPU", "VideoToolbox"]);
    }

    #[test]
    fn an_entry_starts_each_codec_at_its_gpu_s_quality() {
        let intel = Devices {
            encode: vec![EncodeDevice {
                codecs: vec![DeviceCodec::own(VideoEncoder::Qsv, VideoCodec::Hevc)],
                ..device("GPU", VideoEncoder::Vaapi, true)
            }],
            ..Devices::default()
        };
        let pick = shown_pick(facts(Some(&intel), &BTreeMap::new()), VideoEncoder::Vaapi);
        let pick = pick.expect("the survey found VA-API");
        assert_eq!(pick.quality_start(VideoCodec::Hevc), Some(14));
        assert!(!pick.encodes(VideoCodec::Av1));

        // the CPU encodes every codec, at the encoder's own start
        assert!(EncodeOnPick::CPU.encodes(VideoCodec::Av1));
        assert_eq!(EncodeOnPick::CPU.quality_start(VideoCodec::Hevc), None);

        // Quick Sync starts AV1 on a scale of its own
        let on_qsv = |codec| DeviceCodec::own(VideoEncoder::Qsv, codec);
        let arc = EncodeDevice {
            codecs: vec![on_qsv(VideoCodec::Hevc), on_qsv(VideoCodec::Av1)],
            ..device("GPU", VideoEncoder::Qsv, true)
        };
        let pick = EncodeOnPick::of(&arc);
        assert_eq!(pick.codecs, [(VideoCodec::Hevc, 14), (VideoCodec::Av1, 17)]);
    }

    #[test]
    fn an_encoder_shows_on_its_picked_gpu_else_on_its_default() {
        let devices = two_gpus();
        let gpu_of = |encode_gpus: &BTreeMap<VideoEncoder, String>, encoder| {
            shown_pick(facts(Some(&devices), encode_gpus), encoder).map(|pick| pick.gpu)
        };
        let none = BTreeMap::new();
        assert_eq!(
            gpu_of(&none, VideoEncoder::Vulkan),
            Some(Some("GPU A".to_owned()))
        );
        let picked = BTreeMap::from([(VideoEncoder::Vulkan, "GPU B".to_owned())]);
        assert_eq!(
            gpu_of(&picked, VideoEncoder::Vulkan),
            Some(Some("GPU B".to_owned()))
        );
        assert_eq!(gpu_of(&none, VideoEncoder::Cpu), Some(None));
        // an encoder the survey did not find shows no entry
        assert_eq!(gpu_of(&none, VideoEncoder::Amf), None);
        assert_eq!(
            shown_pick(facts(None, &none), VideoEncoder::Nvenc),
            None,
            "nothing is found while the survey runs"
        );
    }
}
