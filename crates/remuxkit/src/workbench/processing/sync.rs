use iced::widget::{Id, column, row, text, text_input};
use iced::{Center, Fill};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{Rational, TrackSync};

use super::{Scope, alike};
use crate::focus::{Area as FocusArea, Focus};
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
pub struct Drafts {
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
    /// else the value the tracks share, else nothing. What was typed gives
    /// way once the tracks have another value than it says, as after Undo
    pub(crate) fn shown(&self, shared: &Shared) -> (String, String) {
        let typed = |field: SyncField, draft: &Option<String>| {
            let draft = draft.as_ref()?;
            let says = field.apply(TrackSync::default(), draft);
            let holds = says.is_none_or(|sync| match field {
                SyncField::Shift => shared.shift == Some(sync.shift_ms),
                SyncField::Stretch => shared.stretch == Some(sync.stretch),
            });

            holds.then(|| draft.clone())
        };
        let shift = typed(SyncField::Shift, &self.shift)
            .unwrap_or_else(|| shared.shift.map_or_else(String::new, |s| s.to_string()));
        let stretch = typed(SyncField::Stretch, &self.stretch).unwrap_or_else(|| {
            (shared.stretch.flatten()).map_or_else(String::new, |r| r.to_string())
        });
        (shift, stretch)
    }
}

/// What the syncs of the tracks in scope share. A part is `None` where
/// they differ, and the pane shows it as mixed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shared {
    /// Every track is synced
    on: bool,
    /// Some track is
    any: bool,
    whole: Option<TrackSync>,
    shift: Option<i64>,
    stretch: Option<Option<Rational>>,
}

impl Shared {
    pub(crate) fn of(syncs: &[Option<TrackSync>]) -> Shared {
        let on = !syncs.is_empty() && syncs.iter().all(Option::is_some);
        let set = || syncs.iter().flatten().copied();
        Shared {
            on,
            any: set().next().is_some(),
            whole: alike(set()).filter(|_| on),
            shift: alike(set().map(|s| s.shift_ms)).filter(|_| on),
            stretch: alike(set().map(|s| s.stretch)).filter(|_| on),
        }
    }

    /// The header's summary: the sync the tracks share, `0 ms` while
    /// none is synced, or `mixed`
    fn summary(&self) -> String {
        match self.whole {
            Some(sync) => sync.to_string(),
            None if !self.any => TrackSync::default().to_string(),
            None => "mixed".to_owned(),
        }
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

const SWITCH: Id = Id::new("processing.sync");
const SHIFT: Id = Id::new("processing.sync.shift");
const STRETCH: Id = Id::new("processing.sync.stretch");
const FRAME_RATE: Id = Id::new("processing.sync.frame_rate");

/// The sync section: the switch, then the shift and the stretch. `syncs`
/// are the tracks' in scope, one for a track's pane, each kept one for a
/// class's
pub(super) fn view<'a>(
    scope: Scope,
    kind: TrackKind,
    syncs: &[Option<TrackSync>],
    drafts: &Drafts,
    focus: &Focus,
) -> Element<'a, Message> {
    let shared = Shared::of(syncs);
    let header = super::header(
        focus,
        SWITCH,
        "Sync",
        shared.on,
        move |on| Message::SyncSwitch(scope, on),
        shared.summary(),
        None,
    );
    if !shared.on {
        return super::section(header, false);
    }

    let (shift, stretch) = drafts.shown(&shared);
    // a part the tracks do not share reads as mixed until one is typed
    let placeholder = |alike: bool, example| if alike { example } else { "mixed" };
    let shift = row![
        field(
            focus,
            SHIFT,
            shift,
            placeholder(shared.shift.is_some(), "0"),
            move |typed| { Message::SyncDraft(scope, SyncField::Shift, typed) }
        ),
        unit("ms"),
    ]
    .spacing(6)
    .align_y(Center);
    let hint = Some("Positive is later, negative is earlier");
    let shift = super::labelled("Shift", hint, shift);
    // audio plays its samples at their own rate, so a shift is all it takes
    if !TrackSync::can_stretch(kind) {
        return super::section(column![header, shift].spacing(8), true);
    }

    // an empty stretch is none; its placeholder shows the format with the
    // case it is for, a 25 fps subtitle on a 23.976 fps video
    let example = placeholder(shared.stretch.is_some(), "25/23.976");
    let stretch = field(focus, STRETCH, stretch, example, move |typed| {
        Message::SyncDraft(scope, SyncField::Stretch, typed)
    });
    let presets = super::picker(
        focus,
        FRAME_RATE,
        PRESETS.to_vec(),
        shared.stretch.and_then(Preset::of),
        move |p: Preset| Message::SyncDraft(scope, SyncField::Stretch, p.typed()),
    )
    .placeholder("subtitle → video");

    let stretch_hint = Some(
        "Fixes subtitles that were made for a different fps, e.g. 25/23.976 fits a 25 fps \
         subtitle to a 23.976 fps video",
    );
    let frame_rate_hint = Some("Sets the stretch from the two frame rates");
    let body = column![
        header,
        shift,
        super::labelled("Stretch", stretch_hint, stretch),
        super::labelled("Frame rate", frame_rate_hint, presets),
    ]
    .spacing(8);
    super::section(body, true)
}

/// A field that the keys reach as stop `id`
fn field<'a>(
    focus: &Focus,
    id: Id,
    value: String,
    placeholder: &str,
    on: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    let input = text_input(placeholder, &value)
        .on_input(on)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .width(Fill)
        .style(theme::text_input::field);

    focus.field(FocusArea::Right, id, input)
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
    fn tracks_share_what_they_all_have_and_mix_the_rest() {
        let a = sync(250, Some("25/24"));
        let b = sync(250, None);

        // one track shares all it has
        assert_eq!(Shared::of(&[Some(a)]).summary(), "+250 ms × 25/24");
        assert_eq!(Shared::of(&[None]).summary(), "0 ms");

        // the shift alike, the stretch not
        let mixed = Shared::of(&[Some(a), Some(b)]);
        assert_eq!(
            (mixed.on, mixed.shift, mixed.stretch),
            (true, Some(250), None)
        );
        assert_eq!(mixed.summary(), "mixed");
        assert_eq!(
            Drafts::default().shown(&mixed),
            ("250".to_owned(), String::new())
        );

        // some synced, some not: off, and mixed
        let partly = Shared::of(&[Some(a), None]);
        assert!(!partly.on);
        assert_eq!(partly.summary(), "mixed");
        assert_eq!(Shared::of(&[]).summary(), "0 ms");
    }
}
