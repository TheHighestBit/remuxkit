use iced::widget::{Id, column};
use remuxkit_core::spec::VideoCodec;
use remuxkit_core::tools::{
    DecodeOn, DefaultDecoder, Devices, RefusedCodec, platform_decoder_name,
};

use crate::focus::{Area, Focus};
use crate::theme::Element;
use crate::widgets;
use crate::workbench::Message;

const DECODE_ON: Id = Id::new("processing.decode_on");

/// What a video track can decode on, and what is picked
#[derive(Debug, Clone, Copy)]
pub struct DecodeOnFacts<'a> {
    /// What this machine decodes on. `None` while the survey runs. Its
    /// GPUs are empty on macOS, and when no GPU decodes through Vulkan
    pub devices: Option<&'a Devices>,
    pub picked: &'a DecodeOn,
}

/// One entry of the `Decode on` picker
#[derive(Debug, Clone, PartialEq, Eq)]
struct DecodeOnChoice {
    /// How the picker names the entry
    label: String,
    /// What a pick of the entry decodes on. The platform's own decoder
    /// has no pick of its own. Its entry is never picked, and holds
    /// `DecodeOn::Default`
    decode_on: DecodeOn,
    /// Why the entry cannot be picked. `None` for an entry that decodes
    refused: Option<String>,
}

impl std::fmt::Display for DecodeOnChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

/// The picker of what decodes measured, encoded and baked tracks, and of
/// what measures HDR10+. Each codec that the picked entry does not decode
/// shows in a warning strip below the picker, with the reason in its
/// tooltip. A GPU whose decode is refused is in the list, greyed out, with
/// the reason beside it. So is the platform's own decoder where the CPU
/// decodes a codec in its place. The keys reach it in `area`
pub(super) fn decode_on_picker<'a>(
    focus: &Focus,
    area: Area,
    facts: DecodeOnFacts<'_>,
) -> Element<'a, Message> {
    let choices = decode_on_choices(facts.devices);
    let shown = shown_choice(&choices, facts.picked);
    let list = widgets::picker(focus, (area, DECODE_ON), choices, shown, |choice| {
        Message::PickDecodeOn(choice.decode_on)
    })
    .refused(|choice| choice.refused.clone());

    let elsewhere = (facts.devices.iter())
        .flat_map(|devices| codecs_decoded_elsewhere(devices, facts.picked))
        .map(|(label, reason)| super::refusal_line(label, reason));

    let control = column![list].extend(super::refusals(elsewhere)).spacing(6);

    super::labelled_above(
        "Decode on",
        "Used when encoding, baking or measuring HDR10+",
        control,
    )
}

/// What the default entry decodes on: the GPU that decodes by default.
/// Without one, it is the platform's own decoder where that decodes a
/// codec, else the CPU
fn default_entry(devices: &Devices) -> DefaultDecoder<'_> {
    let gpu = (devices.decode_gpus.iter()).find(|gpu| gpu.decodes_by_default);

    match gpu {
        Some(gpu) => DefaultDecoder::Gpu(gpu),
        None if !devices.platform_decoder.codecs.is_empty() => DefaultDecoder::Platform,
        None => DefaultDecoder::Cpu,
    }
}

/// How the picker names `decoder`
fn decoder_label(decoder: DefaultDecoder<'_>) -> String {
    match decoder {
        DefaultDecoder::Gpu(gpu) => gpu.label(),
        DefaultDecoder::Platform => platform_decoder_name().to_owned(),
        DefaultDecoder::Cpu => "CPU".to_owned(),
    }
}

/// Each codec that what `picked` decodes on does not decode, as a label
/// and the reason. With `DecodeOn::Default` the label also names what
/// decodes the codec in its place: `AV1 on Direct3D 11`. A GPU named alone
/// fails a job for such a codec, so its label names the codec alone. The
/// CPU decodes every codec
fn codecs_decoded_elsewhere(devices: &Devices, picked: &DecodeOn) -> Vec<(String, String)> {
    let refused: &[RefusedCodec] = match picked {
        DecodeOn::Cpu => &[],
        DecodeOn::Gpu(name) => (devices.decode_gpus.iter())
            .find(|gpu| gpu.name == *name)
            .map_or(&[], |gpu| &gpu.refused_codecs),
        DecodeOn::Default => match default_entry(devices) {
            DefaultDecoder::Gpu(gpu) => &gpu.refused_codecs,
            DefaultDecoder::Platform => &devices.platform_decoder.refused_codecs,
            DefaultDecoder::Cpu => &[],
        },
    };
    let label = |codec| match picked {
        DecodeOn::Default => {
            let decoder = decoder_label(devices.default_decoder(codec));
            format!("{codec} on {decoder}")
        }
        _ => codec.to_string(),
    };

    (refused.iter())
        .map(|refusal| (label(refusal.codec), refusal.reason.clone()))
        .collect()
}

/// Why the platform's own decoder does not decode the codecs the CPU
/// decodes in its place. `None` where it decodes a codec, or the CPU
/// decodes none by default
fn platform_refusal(devices: &Devices) -> Option<String> {
    let platform = &devices.platform_decoder;
    let cpu_decodes_one = (VideoCodec::ALL.into_iter())
        .any(|codec| matches!(devices.default_decoder(codec), DefaultDecoder::Cpu));
    if !cpu_decodes_one || !platform.codecs.is_empty() {
        return None;
    }

    match &platform.refusal {
        Some(reason) => Some(reason.clone()),
        None => (!platform.refused_codecs.is_empty()).then(|| reasons(&platform.refused_codecs)),
    }
}

/// The reasons of `refused`, each after its codec: `HEVC: decodes 10-bit
/// frames wrong`
fn reasons(refused: &[RefusedCodec]) -> String {
    let reasons: Vec<String> = (refused.iter())
        .map(|refusal| format!("{}: {}", refusal.codec, refusal.reason))
        .collect();

    reasons.join("; ")
}

/// The entry of `choices` that shows `picked`. A pick of the CPU shows as
/// the default entry when the CPU has no entry of its own
fn shown_choice(choices: &[DecodeOnChoice], picked: &DecodeOn) -> Option<DecodeOnChoice> {
    let cpu_without_entry = *picked == DecodeOn::Cpu;

    (choices.iter())
        .find(|choice| choice.decode_on == *picked)
        // the default entry comes first
        .or_else(|| cpu_without_entry.then(|| &choices[0]))
        .cloned()
}

/// The entries of the `Decode on` picker. The default entry comes first.
/// Its label names what `default_entry` decodes on. It reads `automatic`
/// while the survey runs. `CPU` comes second, then the GPUs that do not
/// decode by default. Where the CPU is the default entry, it has no entry
/// of its own. The entries that cannot be picked come last: each GPU whose
/// decode is refused, then the platform's own decoder where
/// `platform_refusal` gives a reason
fn decode_on_choices(devices: Option<&Devices>) -> Vec<DecodeOnChoice> {
    let default = devices.map(default_entry);
    let default_label = default.map_or_else(|| "automatic".to_owned(), decoder_label);
    let choice = |label, decode_on| DecodeOnChoice {
        label,
        decode_on,
        refused: None,
    };
    let mut choices = vec![choice(default_label, DecodeOn::Default)];
    if default != Some(DefaultDecoder::Cpu) {
        choices.push(choice("CPU".to_owned(), DecodeOn::Cpu));
    }

    let listed = devices.map_or(&[][..], |devices| &devices.decode_gpus);
    let others = listed.iter().filter(|gpu| !gpu.decodes_by_default);
    choices.extend(others.map(|gpu| choice(gpu.label(), DecodeOn::Gpu(gpu.name.clone()))));

    let refused_gpus = devices.map_or(&[][..], |devices| &devices.refused_decode_gpus);
    choices.extend(refused_gpus.iter().map(|gpu| DecodeOnChoice {
        label: gpu.label(),
        decode_on: DecodeOn::Gpu(gpu.name.clone()),
        refused: Some(reasons(&gpu.refused_codecs)),
    }));
    let refused_platform = devices.and_then(platform_refusal);
    choices.extend(refused_platform.map(|reason| DecodeOnChoice {
        label: platform_decoder_name().to_owned(),
        decode_on: DecodeOn::Default,
        refused: Some(reason),
    }));

    choices
}

#[cfg(test)]
mod tests {
    use remuxkit_core::tools::{DecodeGpu, PlatformDecoder, RefusedDecodeGpu};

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

    /// The devices of `gpus`, where the platform's own decoder decodes
    /// every codec
    fn devices(gpus: &[DecodeGpu]) -> Devices {
        Devices {
            decode_gpus: gpus.to_vec(),
            platform_decoder: PlatformDecoder {
                codecs: VideoCodec::ALL.to_vec(),
                ..PlatformDecoder::default()
            },
            ..Devices::default()
        }
    }

    /// The devices of `gpus`, where the platform's own decoder does not
    /// decode, for want of libva
    fn devices_without_libva(gpus: &[DecodeGpu]) -> Devices {
        Devices {
            decode_gpus: gpus.to_vec(),
            platform_decoder: PlatformDecoder {
                refusal: Some("libva-drm.so.2 is not installed".to_owned()),
                ..PlatformDecoder::default()
            },
            ..Devices::default()
        }
    }

    /// The labels of the entries of the picker of `devices` that can be
    /// picked
    fn labels(devices: Option<&Devices>) -> Vec<String> {
        (decode_on_choices(devices).iter())
            .filter(|choice| choice.refused.is_none())
            .map(ToString::to_string)
            .collect()
    }

    /// The entries of the picker of `devices` that cannot be picked, each
    /// with its reason
    fn refused_entries(devices: &Devices) -> Vec<(String, String)> {
        (decode_on_choices(Some(devices)).into_iter())
            .filter_map(|choice| Some((choice.label, choice.refused?)))
            .collect()
    }

    #[test]
    fn the_default_entry_comes_first_and_the_cpu_second() {
        assert_eq!(labels(None), ["automatic", "CPU"]);
        let gpus = devices(&[
            decode_gpu("Integrated GPU", false),
            decode_gpu("Discrete GPU", true),
        ]);
        assert_eq!(
            labels(Some(&gpus)),
            ["Discrete GPU (Vulkan)", "CPU", "Integrated GPU (Vulkan)"]
        );
        assert_eq!(
            labels(Some(&devices(&[]))),
            [platform_decoder_name(), "CPU"]
        );

        // the default entry decodes by default, whatever it is named
        assert_eq!(refused_entries(&gpus), []);
        let picks: Vec<DecodeOn> = (decode_on_choices(Some(&gpus)).into_iter())
            .map(|choice| choice.decode_on)
            .collect();
        assert_eq!(
            picks,
            [
                DecodeOn::Default,
                DecodeOn::Cpu,
                DecodeOn::Gpu("Integrated GPU".to_owned())
            ]
        );
    }

    #[test]
    fn the_cpu_is_the_default_entry_where_the_platforms_decoder_cannot_decode() {
        let without_libva = devices_without_libva(&[]);
        let choices = decode_on_choices(Some(&without_libva));
        let entries: Vec<(&str, &DecodeOn)> = (choices.iter())
            .filter(|choice| choice.refused.is_none())
            .map(|choice| (choice.label.as_str(), &choice.decode_on))
            .collect();
        assert_eq!(entries, [("CPU", &DecodeOn::Default)]);
        // the platform's own decoder is listed with why it is passed over
        let platform = platform_decoder_name().to_owned();
        let no_libva = "libva-drm.so.2 is not installed".to_owned();
        assert_eq!(refused_entries(&without_libva), [(platform, no_libva)]);

        let integrated = devices_without_libva(&[decode_gpu("Integrated GPU", false)]);
        assert_eq!(
            labels(Some(&integrated)),
            ["CPU", "Integrated GPU (Vulkan)"]
        );

        // a GPU that decodes by default keeps its entry. The CPU keeps its
        // own entry
        let discrete = devices_without_libva(&[decode_gpu("Discrete GPU", true)]);
        assert_eq!(labels(Some(&discrete)), ["Discrete GPU (Vulkan)", "CPU"]);
        assert_eq!(refused_entries(&discrete), []);
    }

    #[test]
    fn a_gpu_whose_decode_is_refused_is_listed_with_the_reason_of_each_codec() {
        let refused = |codec, reason: &str| RefusedCodec {
            codec,
            reason: reason.to_owned(),
        };
        let with_old_gpu = Devices {
            refused_decode_gpus: vec![RefusedDecodeGpu {
                name: "Old GPU".to_owned(),
                refused_codecs: vec![
                    refused(VideoCodec::Hevc, "gave wrong frames"),
                    refused(VideoCodec::Av1, "has no decoder"),
                ],
            }],
            ..devices(&[decode_gpu("Discrete GPU", true)])
        };

        assert_eq!(
            labels(Some(&with_old_gpu)),
            ["Discrete GPU (Vulkan)", "CPU"]
        );
        let reasons = "HEVC: gave wrong frames; AV1: has no decoder".to_owned();
        assert_eq!(
            refused_entries(&with_old_gpu),
            [("Old GPU (Vulkan)".to_owned(), reasons)]
        );
    }

    #[test]
    fn a_pick_of_the_cpu_shows_as_the_default_entry_where_the_cpu_has_none() {
        let integrated = [decode_gpu("Integrated GPU", false)];
        let shown = |devices: &Devices, picked: &DecodeOn| -> String {
            let choices = decode_on_choices(Some(devices));
            let choice = shown_choice(&choices, picked).expect("an entry shows the pick");
            format!("{choice} = {:?}", choice.decode_on)
        };

        let missing = devices_without_libva(&integrated);
        assert_eq!(shown(&missing, &DecodeOn::Cpu), "CPU = Default");
        assert_eq!(shown(&devices(&integrated), &DecodeOn::Cpu), "CPU = Cpu");
        let gpu = DecodeOn::Gpu("Integrated GPU".to_owned());
        assert_eq!(
            shown(&missing, &gpu),
            "Integrated GPU (Vulkan) = Gpu(\"Integrated GPU\")"
        );
    }

    #[test]
    fn each_codec_the_pick_does_not_decode_is_listed_with_what_decodes_it() {
        let no_av1 = |reason: &str| RefusedCodec {
            codec: VideoCodec::Av1,
            reason: reason.to_owned(),
        };
        let older = |decodes_by_default| DecodeGpu {
            codecs: vec![VideoCodec::Hevc],
            refused_codecs: vec![no_av1("no Vulkan decode here")],
            ..decode_gpu("Older GPU", decodes_by_default)
        };
        let elsewhere = |devices: &Devices, picked: &DecodeOn| -> Vec<String> {
            (codecs_decoded_elsewhere(devices, picked).into_iter())
                .map(|(label, reason)| format!("{label}: {reason}"))
                .collect()
        };

        let newer_first = devices(&[decode_gpu("Newer GPU", true), older(false)]);
        assert!(elsewhere(&newer_first, &DecodeOn::Default).is_empty());
        assert!(elsewhere(&newer_first, &DecodeOn::Cpu).is_empty());
        // a GPU named alone fails a job for AV1
        let named = DecodeOn::Gpu("Older GPU".to_owned());
        assert_eq!(
            elsewhere(&newer_first, &named),
            ["AV1: no Vulkan decode here"]
        );

        // by default, the platform's own decoder decodes AV1 in the GPU's
        // place, else the CPU does
        let older_first = devices(&[older(true)]);
        let platform = platform_decoder_name();
        assert_eq!(
            elsewhere(&older_first, &DecodeOn::Default),
            [format!("AV1 on {platform}: no Vulkan decode here")]
        );
        let without_libva = devices_without_libva(&[older(true)]);
        assert_eq!(
            elsewhere(&without_libva, &DecodeOn::Default),
            ["AV1 on CPU: no Vulkan decode here"]
        );
        assert!(platform_refusal(&without_libva).is_some());

        // without a GPU that decodes by default, the platform's own decoder
        // is the default entry
        let hevc_only = Devices {
            platform_decoder: PlatformDecoder {
                codecs: vec![VideoCodec::Hevc],
                refused_codecs: vec![no_av1("no decode there")],
                ..PlatformDecoder::default()
            },
            ..Devices::default()
        };
        assert_eq!(
            elsewhere(&hevc_only, &DecodeOn::Default),
            ["AV1 on CPU: no decode there"]
        );
        assert_eq!(platform_refusal(&hevc_only), None);
    }
}
