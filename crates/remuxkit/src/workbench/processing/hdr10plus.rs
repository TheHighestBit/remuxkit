use remuxkit_core::spec::{Hdr10Plus, Intents, TrackRef};

use super::Video;
use crate::theme::Element;
use crate::workbench::Message;

/// The HDR10+ section: a switch that drops the metadata
pub(super) fn view<'a>(track: TrackRef, intents: Option<&Intents>) -> Element<'a, Message> {
    let video = Video::of(track, intents);
    let on = video.hdr10plus().is_some();
    let header = super::header(
        "HDR10+",
        on,
        move |on| video.set_hdr10plus(on.then_some(Hdr10Plus::Drop)),
        if on { "dropped" } else { "kept" }.to_owned(),
    );

    super::section(header, on)
}

#[cfg(test)]
mod tests {
    use super::*;
    use remuxkit_core::spec::{DolbyVision, DvTarget, VideoIntents};

    #[test]
    fn the_switch_leaves_the_dolby_vision_field_alone() {
        let dv = DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        };
        let track = TrackRef::input(0);
        let set = Intents::Video(VideoIntents {
            dolby_vision: Some(dv.clone()),
            hdr10plus: None,
        });
        let video = Video::of(track, Some(&set));

        let Message::Intents(sent, dropped) = video.set_hdr10plus(Some(Hdr10Plus::Drop)) else {
            panic!("the switch sends the track's intents");
        };
        assert_eq!(sent, track);
        assert_eq!(
            dropped,
            Intents::Video(VideoIntents {
                dolby_vision: Some(dv),
                hdr10plus: Some(Hdr10Plus::Drop),
            })
        );
        let off = Video::of(track, None).set_hdr10plus(None);
        assert!(matches!(off, Message::Intents(_, set) if set.is_empty()));
    }
}
