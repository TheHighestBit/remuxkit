use iced::widget::{column, pick_list, row, text, text_input};
use iced::{Center, Fill};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{Intents, Rational, TrackRef, TrackSync};

use crate::theme::{self, Element};
use crate::workbench::Message;

/// Which of the sync's two fields a keystroke is in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncField {
    Shift,
    Stretch,
}

impl SyncField {
    pub(crate) fn accepts(self, typed: &str) -> bool {
        match self {
            SyncField::Shift => {
                let digits = typed.strip_prefix(['+', '-']).unwrap_or(typed);
                digits.bytes().all(|b| b.is_ascii_digit())
            }
            SyncField::Stretch => typed
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.' || b == b'/'),
        }
    }

    /// `sync` with this field set from `typed`, when it reads as a value.
    /// An empty field is no shift, or no stretch
    pub(crate) fn apply(self, sync: TrackSync, typed: &str) -> Option<TrackSync> {
        match self {
            SyncField::Shift => {
                let shift_ms = if typed.is_empty() {
                    0
                } else {
                    typed.parse().ok()?
                };
                Some(TrackSync { shift_ms, ..sync })
            }
            SyncField::Stretch => {
                let stretch = if typed.is_empty() {
                    None
                } else {
                    Some(typed.parse::<Rational>().ok()?)
                };
                Some(TrackSync { stretch, ..sync })
            }
        }
    }
}

/// The sync's fields as typed, so a lone `-` survives a keystroke. `None`
/// shows the intent's own value
#[derive(Debug, Default)]
pub(crate) struct Drafts {
    shift: Option<String>,
    stretch: Option<String>,
}

impl Drafts {
    pub(crate) fn set(&mut self, field: SyncField, typed: String) {
        match field {
            SyncField::Shift => self.shift = Some(typed),
            SyncField::Stretch => self.stretch = Some(typed),
        }
    }

    /// The text the shift and the stretch fields show: what was typed,
    /// else the sync's own value
    pub(crate) fn shown(&self, sync: TrackSync) -> (String, String) {
        let shift = (self.shift.clone()).unwrap_or_else(|| sync.shift_ms.to_string());
        let stretch = (self.stretch.clone())
            .unwrap_or_else(|| sync.stretch.map_or_else(String::new, |r| r.to_string()));
        (shift, stretch)
    }
}

/// A common drift: a subtitle timed for one frame rate, on a video of
/// another. Picking one types its ratio into the stretch field
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Preset {
    /// The frame rate the subtitle was timed for
    from: &'static str,
    /// The video's
    to: &'static str,
}

/// PAL's 4% speed-up and back, from film rate and from 24 fps
const PRESETS: [Preset; 4] = [
    Preset {
        from: "25",
        to: "23.976",
    },
    Preset {
        from: "23.976",
        to: "25",
    },
    Preset {
        from: "24",
        to: "23.976",
    },
    Preset {
        from: "23.976",
        to: "24",
    },
];

impl Preset {
    /// The ratio it types into the stretch field
    fn typed(self) -> String {
        format!("{}/{}", self.from, self.to)
    }

    /// The preset whose ratio `stretch` is, however it was typed
    fn of(stretch: Option<Rational>) -> Option<Preset> {
        PRESETS
            .into_iter()
            .find(|p| p.typed().parse().ok() == stretch)
    }
}

/// `25 → 23.976 fps`: the subtitle's rate, then the video's
impl std::fmt::Display for Preset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} → {} fps", self.from, self.to)
    }
}

/// The sync section: the switch, then the shift and the stretch, laid
/// out as the summary reads them, `-1500 ms × 25/23.976`
pub(super) fn view<'a>(
    track: TrackRef,
    kind: TrackKind,
    intents: Option<&Intents>,
    drafts: &Drafts,
) -> Element<'a, Message> {
    let sync = intents.and_then(Intents::sync);
    let base = intents.cloned().unwrap_or_else(|| Intents::of(kind));
    let header = super::header(
        "Sync",
        sync.is_some(),
        move |on| Message::Intents(track, switched(base.clone(), on)),
        sync.unwrap_or_default().to_string(),
    );
    let Some(sync) = sync else {
        return super::section(header, false);
    };

    let (shift, stretch) = drafts.shown(sync);
    let fields = row![
        field(shift, "0", move |typed| {
            Message::SyncDraft(track, SyncField::Shift, typed)
        }),
        unit("ms"),
    ]
    .spacing(6)
    .align_y(Center);
    // audio plays its samples at their own rate, so a shift is all it takes
    if !TrackSync::can_stretch(kind) {
        return super::section(column![header, fields].spacing(8), true);
    }

    // an empty stretch is none; its placeholder shows the format with the
    // case it is for, a 25 fps subtitle on a 23.976 fps video
    let fields = fields
        .push(unit("×"))
        .push(field(stretch, "25/23.976", move |typed| {
            Message::SyncDraft(track, SyncField::Stretch, typed)
        }));
    let presets = pick_list(
        PRESETS.to_vec(),
        Preset::of(sync.stretch),
        move |p: Preset| Message::SyncDraft(track, SyncField::Stretch, p.typed()),
    )
    .placeholder("subtitle fps → video fps");

    let body = column![header, fields, super::picker(presets)].spacing(8);
    super::section(body, true)
}

/// `base` with its sync on at no shift, which validation holds back until
/// a value is typed, or off
fn switched(base: Intents, on: bool) -> Intents {
    base.with_sync(on.then(TrackSync::default))
}

fn field<'a>(
    value: String,
    placeholder: &str,
    on: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    text_input(placeholder, &value)
        .on_input(on)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .width(Fill)
        .style(theme::text_input::field)
        .into()
}

fn unit<'a>(s: &'static str) -> Element<'a, Message> {
    text(s)
        .size(theme::text::SMALL)
        .style(theme::text::dim)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(shift_ms: i64, stretch: Option<&str>) -> TrackSync {
        TrackSync {
            shift_ms,
            stretch: stretch.map(|r| r.parse().unwrap()),
        }
    }

    #[test]
    fn a_field_reads_what_is_typed_or_leaves_the_sync_alone() {
        let now = sync(250, Some("25/24"));
        let shift = |typed| SyncField::Shift.apply(now, typed);
        let stretch = |typed| SyncField::Stretch.apply(now, typed);

        assert_eq!(shift("-1500"), Some(sync(-1500, Some("25/24"))));
        assert_eq!(shift("+40"), Some(sync(40, Some("25/24"))));
        assert_eq!(shift(""), Some(sync(0, Some("25/24"))), "empty is no shift");
        for typing in ["-", "+", "1.5", "12a"] {
            assert_eq!(shift(typing), None, "{typing}");
        }

        assert_eq!(stretch("25/23.976"), Some(sync(250, Some("25000/23976"))));
        assert_eq!(stretch(""), Some(sync(250, None)), "empty is no stretch");
        for typing in ["25/", "/", "x"] {
            assert_eq!(stretch(typing), None, "{typing}");
        }
    }

    #[test]
    fn a_field_takes_only_what_it_can_hold() {
        let shift = |typed| SyncField::Shift.accepts(typed);
        for typing in ["", "-", "+", "-1500", "+40", "250"] {
            assert!(shift(typing), "{typing}");
        }
        for typing in ["1-", "--5", "+-5", "12a", " 5", "1.5", "5ms"] {
            assert!(!shift(typing), "{typing}");
        }

        // a slash first is the middle of an edit: `25` deleted before it
        let stretch = |typed| SyncField::Stretch.accepts(typed);
        for typing in ["", "25/23.976", "/23.976", "25.", "1.001"] {
            assert!(stretch(typing), "{typing}");
        }
        for typing in ["-1", "+2", "25:24", "x", "25 /24", "1,5"] {
            assert!(!stretch(typing), "{typing}");
        }
    }

    #[test]
    fn a_preset_types_a_ratio_the_stretch_field_takes() {
        for preset in PRESETS {
            let typed = preset.typed();
            assert!(SyncField::Stretch.accepts(&typed), "{typed}");
            let set = SyncField::Stretch.apply(TrackSync::default(), &typed);
            assert_eq!(Preset::of(set.unwrap().stretch), Some(preset), "{typed}");
        }

        // a PAL subtitle on a film-rate video is stretched out
        let pal = PRESETS[0];
        assert_eq!(pal.to_string(), "25 → 23.976 fps");
        assert_eq!(pal.typed(), "25/23.976");
        let stretch = |typed: &str| Some(typed.parse().unwrap());
        assert_eq!(
            Preset::of(stretch("25000/23976")),
            Some(pal),
            "the same ratio typed out whole"
        );
        assert_eq!(Preset::of(stretch("1.04")), None);
        assert_eq!(Preset::of(None), None);
    }

    #[test]
    fn the_switch_turns_on_at_no_shift_in_the_set_of_its_kind() {
        for kind in [TrackKind::Audio, TrackKind::Subtitle] {
            let on = switched(Intents::of(kind), true);
            assert_eq!((on.kind(), on.sync()), (kind, Some(TrackSync::default())));
            assert!(switched(on, false).is_empty());
        }
    }
}
