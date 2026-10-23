use iced::widget::{Id, column};
use remuxkit_core::tools::{DecodeGpu, DecodeOn, Devices, platform_decoder_name};

use crate::focus::Focus;
use crate::theme::Element;
use crate::widgets;
use crate::workbench::Message;

const DECODE_ON: Id = Id::new("processing.decode_on");

/// What a video track can decode on, and what is picked
#[derive(Debug, Clone, Copy)]
pub struct DecodeOnFacts<'a> {
    /// What this machine decodes on. `None` while the survey runs. Its
    /// GPUs are empty on macOS, and when no GPU decodes HEVC through Vulkan
    pub devices: Option<&'a Devices>,
    pub picked: &'a DecodeOn,
}

/// One entry of the `Decode on` picker
#[derive(Debug, Clone, PartialEq, Eq)]
struct DecodeOnChoice {
    /// How the picker names the entry
    label: String,
    decode_on: DecodeOn,
}

impl std::fmt::Display for DecodeOnChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

/// The picker of what decodes measured, encoded and baked tracks, and of
/// what measures HDR10+. Each GPU whose decode is refused shows dimmed
/// below the picker. So does the platform's own decoder when the CPU
/// decodes in its place. The tooltip of each gives the reason
pub(super) fn decode_on_picker<'a>(
    focus: &Focus,
    facts: DecodeOnFacts<'_>,
) -> Element<'a, Message> {
    let gpus = (facts.devices).map(|devices| devices.decode_gpus.as_slice());
    let refusal = (facts.devices).and_then(|devices| devices.platform_decoder_refusal.as_deref());
    let choices = decode_on_choices(gpus, refusal);
    let shown = shown_choice(&choices, facts.picked);
    let list = super::picker(focus, DECODE_ON, choices, shown, |choice| {
        Message::PickDecodeOn(choice.decode_on)
    });
    let list = widgets::hinted(
        list,
        "decodes measured, encoded and baked tracks · picks what measures HDR10+ · CPU is slower",
    );

    let refused_gpus = (facts.devices.iter())
        .flat_map(|devices| &devices.refused_decode_gpus)
        .map(|refused| super::refusal_line(refused.label(), refused.reason.clone()));
    let refused_platform = (refusal.filter(|_| cpu_by_default(gpus, refusal)))
        .map(|reason| super::refusal_line(platform_decoder_name().to_owned(), reason.to_owned()));
    let refused = refused_gpus.chain(refused_platform);

    super::labelled_above("Decode on", column![list].extend(refused).spacing(6))
}

/// Whether the CPU decodes by default because the platform's own decoder
/// does not decode here. `platform_refusal` is why it does not
fn cpu_by_default(gpus: Option<&[DecodeGpu]>, platform_refusal: Option<&str>) -> bool {
    let no_default_gpu = gpus.is_some_and(|gpus| !gpus.iter().any(|gpu| gpu.decodes_by_default));

    no_default_gpu && platform_refusal.is_some()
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
/// Its label names the GPU it decodes on through Vulkan, or the API that
/// picks the GPU. It reads `automatic` while the survey runs. `CPU` comes
/// second, then the GPUs that do not
/// decode by default. `platform_refusal` is why the platform's own decoder
/// does not decode here. Where that decoder would decode by default, the
/// CPU is the default entry. The CPU then has no entry of its own
fn decode_on_choices(
    gpus: Option<&[DecodeGpu]>,
    platform_refusal: Option<&str>,
) -> Vec<DecodeOnChoice> {
    let listed = gpus.unwrap_or_default();
    let default_gpu = listed.iter().find(|gpu| gpu.decodes_by_default);
    let cpu_by_default = cpu_by_default(gpus, platform_refusal);
    let default_label = match (gpus, default_gpu) {
        (None, _) => "automatic".to_owned(),
        (Some(_), Some(gpu)) => gpu.label(),
        (Some(_), None) if cpu_by_default => "CPU".to_owned(),
        (Some(_), None) => platform_decoder_name().to_owned(),
    };
    let choice = |label, decode_on| DecodeOnChoice { label, decode_on };
    let mut choices = vec![choice(default_label, DecodeOn::Default)];
    if !cpu_by_default {
        choices.push(choice("CPU".to_owned(), DecodeOn::Cpu));
    }

    let others = listed.iter().filter(|gpu| !gpu.decodes_by_default);
    choices.extend(others.map(|gpu| choice(gpu.label(), DecodeOn::Gpu(gpu.name.clone()))));

    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_entry_comes_first_and_the_cpu_second() {
        let labels = |gpus: Option<&[DecodeGpu]>| -> Vec<String> {
            decode_on_choices(gpus, None)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let gpu = |name: &str, decodes_by_default| DecodeGpu {
            name: name.to_owned(),
            decodes_by_default,
        };

        assert_eq!(labels(None), ["automatic", "CPU"]);
        let gpus = [gpu("Integrated GPU", false), gpu("Discrete GPU", true)];
        assert_eq!(
            labels(Some(&gpus)),
            ["Discrete GPU (Vulkan)", "CPU", "Integrated GPU (Vulkan)"]
        );
        assert_eq!(labels(Some(&[])), [platform_decoder_name(), "CPU"]);

        // the default entry decodes by default, whatever it is named
        let picks: Vec<DecodeOn> = (decode_on_choices(Some(&gpus), None).into_iter())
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
        let missing = Some("libva-drm.so.2 is not installed");
        let choices = decode_on_choices(Some(&[]), missing);
        let entries: Vec<(&str, &DecodeOn)> = (choices.iter())
            .map(|choice| (choice.label.as_str(), &choice.decode_on))
            .collect();
        assert_eq!(entries, [("CPU", &DecodeOn::Default)]);

        let integrated = [DecodeGpu {
            name: "Integrated GPU".to_owned(),
            decodes_by_default: false,
        }];
        let labels = |gpus: &[DecodeGpu]| -> Vec<String> {
            (decode_on_choices(Some(gpus), missing).iter())
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(labels(&integrated), ["CPU", "Integrated GPU (Vulkan)"]);

        // a GPU that decodes by default keeps its entry. The CPU keeps its
        // own entry
        let discrete = [DecodeGpu {
            name: "Discrete GPU".to_owned(),
            decodes_by_default: true,
        }];
        assert_eq!(labels(&discrete), ["Discrete GPU (Vulkan)", "CPU"]);
    }

    #[test]
    fn a_pick_of_the_cpu_shows_as_the_default_entry_where_the_cpu_has_none() {
        let integrated = [DecodeGpu {
            name: "Integrated GPU".to_owned(),
            decodes_by_default: false,
        }];
        let shown = |refusal, picked: &DecodeOn| -> String {
            let choices = decode_on_choices(Some(&integrated), refusal);
            let choice = shown_choice(&choices, picked).expect("an entry shows the pick");
            format!("{choice} = {:?}", choice.decode_on)
        };

        let missing = Some("libva-drm.so.2 is not installed");
        assert_eq!(shown(missing, &DecodeOn::Cpu), "CPU = Default");
        assert_eq!(shown(None, &DecodeOn::Cpu), "CPU = Cpu");
        let gpu = DecodeOn::Gpu("Integrated GPU".to_owned());
        assert_eq!(
            shown(missing, &gpu),
            "Integrated GPU (Vulkan) = Gpu(\"Integrated GPU\")"
        );
    }
}
