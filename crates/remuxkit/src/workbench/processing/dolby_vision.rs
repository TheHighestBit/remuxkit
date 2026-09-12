use iced::widget::{container, row, space, text, toggler};
use iced::{Center, Fill};
use remuxkit_core::changes::profile;
use remuxkit_core::probe::DvProfile;
use remuxkit_core::spec::{DolbyVision, Intents, TrackRef, VideoIntents};

use crate::theme::{self, Element, Theme};
use crate::widgets::mono;
use crate::workbench::Message;

/// The Dolby Vision box: a switch, the name, and the profile the track
/// has or becomes
// TODO: the target picker, once an offer has more than one target
pub(super) fn view<'a>(
    track: TrackRef,
    from: DvProfile,
    targets: Vec<DolbyVision>,
    intents: Option<&Intents>,
) -> Element<'a, Message> {
    let video = match intents {
        Some(Intents::Video(v)) => v.clone(),
        None => VideoIntents::default(),
    };
    let on = video.dolby_vision.is_some();
    let summary = match video.dolby_vision {
        Some(to) => format!("{} → {}", profile(from), profile(to.profile())),
        None => profile(from),
    };
    let ink: fn(&Theme) -> text::Style = if on {
        theme::text::soft
    } else {
        theme::text::dim
    };

    let switch = toggler(on)
        .on_toggle(move |on| Message::Intents(track, switched(&video, &targets, on)))
        .size(16)
        .style(theme::toggler::switch);
    let line = row![
        switch,
        text("Dolby Vision").font(theme::font::UI_MEDIUM),
        space().width(Fill),
        mono(summary).size(theme::text::SMALL).style(ink),
    ]
    .spacing(8)
    .align_y(Center);

    container(line)
        .width(Fill)
        .padding([10, 12])
        .style(theme::container::panel)
        .into()
}

/// The intents with the conversion on at the first target, or off. An
/// offer has at least one target
fn switched(video: &VideoIntents, targets: &[DolbyVision], on: bool) -> Intents {
    let mut next = video.clone();
    next.dolby_vision = on.then(|| targets[0]);
    Intents::Video(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_sets_the_first_target_and_clears_it() {
        let targets = [DolbyVision::Profile81];
        let on = switched(&VideoIntents::default(), &targets, true);
        assert_eq!(
            on,
            Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision::Profile81),
            })
        );

        let Intents::Video(video) = &on;
        let off = switched(video, &targets, false);
        assert!(off.is_empty(), "the handler takes an empty set out");
    }
}
