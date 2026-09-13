use iced::widget::{container, row, space, text, toggler};
use iced::{Center, Fill};
use remuxkit_core::spec::{Hdr10Plus, Intents, TrackRef, VideoIntents};

use crate::theme::{self, Element};
use crate::widgets::mono;
use crate::workbench::Message;

/// The HDR10+ box: a switch that drops the metadata
pub(super) fn view<'a>(track: TrackRef, intents: Option<&Intents>) -> Element<'a, Message> {
    let video = match intents {
        Some(Intents::Video(v)) => *v,
        None => VideoIntents::default(),
    };
    let on = video.hdr10plus.is_some();
    let switch = toggler(on)
        .on_toggle(move |on| Message::Intents(track, toggled(video, on)))
        .size(16)
        .style(theme::toggler::switch);
    let line = row![
        switch,
        text("HDR10+").font(theme::font::UI_MEDIUM),
        space().width(Fill),
        mono(if on { "dropped" } else { "kept" }.to_owned())
            .size(theme::text::SMALL)
            .style(theme::text::lit(on)),
    ]
    .spacing(8)
    .align_y(Center);

    container(line)
        .width(Fill)
        .padding([10, 12])
        .style(theme::container::panel)
        .into()
}

/// The set with the drop on or off, the Dolby Vision field as it was
fn toggled(video: VideoIntents, on: bool) -> Intents {
    Intents::Video(VideoIntents {
        hdr10plus: on.then_some(Hdr10Plus::Drop),
        ..video
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use remuxkit_core::spec::{DolbyVision, DvTarget};

    #[test]
    fn the_switch_leaves_the_dolby_vision_field_alone() {
        let dv = DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        };
        let video = VideoIntents {
            dolby_vision: Some(dv),
            hdr10plus: None,
        };
        assert_eq!(
            toggled(video, true),
            Intents::Video(VideoIntents {
                dolby_vision: Some(dv),
                hdr10plus: Some(Hdr10Plus::Drop),
            })
        );
        assert!(toggled(VideoIntents::default(), false).is_empty());
    }
}
