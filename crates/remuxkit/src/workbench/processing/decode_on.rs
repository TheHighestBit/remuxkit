use iced::widget::Id;
use remuxkit_core::tools::{DecodeGpu, DecodeOn, platform_decoder_name};

use crate::focus::Focus;
use crate::theme::Element;
use crate::widgets;
use crate::workbench::Message;

const DECODE_ON: Id = Id::new("processing.decode_on");

/// What a video track can decode on, and what is picked
#[derive(Debug, Clone, Copy)]
pub struct DecodeOnFacts<'a> {
    /// The GPUs a track can decode on. `None` while they are being
    /// listed. Empty on macOS, and when no GPU decodes HEVC through Vulkan
    pub gpus: Option<&'a [DecodeGpu]>,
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

/// The picker of what decodes measured, encoded and baked tracks
pub(super) fn decode_on_picker<'a>(
    focus: &Focus,
    facts: DecodeOnFacts<'_>,
) -> Element<'a, Message> {
    let choices = decode_on_choices(facts.gpus);
    let shown = (choices.iter())
        .find(|choice| choice.decode_on == *facts.picked)
        .cloned();
    let list = super::picker(focus, DECODE_ON, choices, shown, |choice| {
        Message::PickDecodeOn(choice.decode_on)
    });
    let line = widgets::hinted(
        super::labelled("Decode on", list),
        "decodes measured, encoded and baked tracks · CPU is slower",
    );

    super::section(line, true)
}

/// The entries of the `Decode on` picker. The default entry comes first.
/// Its label names the GPU or the API it decodes on. It reads `automatic`
/// while the GPUs are being listed. `CPU` comes second, then the GPUs that
/// do not decode by default
fn decode_on_choices(gpus: Option<&[DecodeGpu]>) -> Vec<DecodeOnChoice> {
    let listed = gpus.unwrap_or_default();
    let default_gpu = listed.iter().find(|gpu| gpu.decodes_by_default);
    let default_label = match (gpus, default_gpu) {
        (None, _) => "automatic",
        (Some(_), Some(gpu)) => gpu.name.as_str(),
        (Some(_), None) => platform_decoder_name(),
    };
    let choice = |label: &str, decode_on| DecodeOnChoice {
        label: label.to_owned(),
        decode_on,
    };
    let mut choices = vec![
        choice(default_label, DecodeOn::Default),
        choice("CPU", DecodeOn::Cpu),
    ];
    let others = listed.iter().filter(|gpu| !gpu.decodes_by_default);
    choices.extend(others.map(|gpu| choice(&gpu.name, DecodeOn::Gpu(gpu.name.clone()))));

    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_entry_comes_first_and_the_cpu_second() {
        let labels = |gpus: Option<&[DecodeGpu]>| -> Vec<String> {
            decode_on_choices(gpus)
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
            ["Discrete GPU", "CPU", "Integrated GPU"]
        );
        assert_eq!(labels(Some(&[])), [platform_decoder_name(), "CPU"]);

        // the default entry decodes by default, whatever it is named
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
}
