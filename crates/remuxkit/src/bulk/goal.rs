//! The control of the Dolby Vision goal of the selected files

use std::fmt;

use iced::widget::{Id, column, container, row, space, text, toggler};
use iced::{Center, Fill, padding};
use remuxkit_core::bulk::{DvGoal, DvOutcome, WhyNothing};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{
    DvTarget, Intents, PeakSource, RpuSource, TrackSelection, output_codec, written_stream_targets,
};

use super::presses::video_processing;
use super::table::sessions;
use super::{Message, video};
use crate::files::{Edits, FileEntry, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element, Section};
use crate::widgets::{self, picker};
use crate::workbench::{DecodeOnFacts, TITLE_PADDING, decode_on_picker, peak_hint, target_hint};

const GOAL: Id = Id::new("bulk.goal");
const GEAR: Id = Id::new("bulk.video.gear");
const FROM_HDR10PLUS: Id = Id::new("bulk.from_hdr10plus");
const HDR10PLUS_PEAK: Id = Id::new("bulk.hdr10plus_peak");
const BY_MEASURING: Id = Id::new("bulk.by_measuring");
const MEASURED_PEAK: Id = Id::new("bulk.measured_peak");

/// What the Dolby Vision control of a selection offers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalPick {
    /// Each track keeps the Dolby Vision it came with
    Leave,
    To(DvTarget),
}

impl GoalPick {
    /// The picks for `files`, which hold `shown`. P8.1 is always offered,
    /// and the targets that few tracks take only where one of the kept
    /// tracks takes them
    fn offered(files: &[&FileEntry], shown: Option<GoalPick>) -> Vec<GoalPick> {
        let taken: Vec<DvTarget> = sessions(files)
            .flat_map(|(_, session)| {
                let context = session.context();
                let edits = session.edits();
                let tracks = edits.spec.tracks.iter().map(TrackSelection::track_ref);
                let kept = tracks.filter(|track| !edits.left_out.contains(track));

                kept.filter_map(|track| {
                    let video = context.sources.get(track.source)?.video(track.id)?;
                    let encode = edits.spec.transform(track).and_then(Intents::video_encode);
                    let codec = output_codec(video, encode.as_ref());
                    let own = &RpuSource::Track;

                    Some(written_stream_targets(video, own, &context.files, codec))
                })
                .flatten()
            })
            .collect();
        let few = [
            DvTarget::Profile81Mapped,
            DvTarget::Mel,
            DvTarget::Profile84,
        ];
        let few = few
            .into_iter()
            .filter(|target| taken.contains(target) || shown == Some(GoalPick::To(*target)));

        [GoalPick::Leave, GoalPick::To(DvTarget::Profile81)]
            .into_iter()
            .chain(few.map(GoalPick::To))
            .chain([GoalPick::To(DvTarget::Removed)])
            .collect()
    }

    /// What the control holds for a file. `None` for a file whose Dolby
    /// Vision was edited alone
    fn of(edits: &Edits) -> Option<GoalPick> {
        if let Some(asked) = &edits.asked {
            return Some(GoalPick::To(asked.goal.target));
        }
        let edited = edits.spec.transforms.iter().any(|transform| {
            let set = (transform.intents.video()).and_then(|video| video.dolby_vision.as_ref());
            let by_encode = edits.dv_by_encode.iter();
            let by_encode = by_encode.map(|(track, set)| (*track, Some(set)));

            set.is_some_and(|set| set.source != RpuSource::Track || set.target != DvTarget::Keep)
                && !by_encode
                    .into_iter()
                    .any(|made| made == (transform.track, set))
        });

        (!edited).then_some(GoalPick::Leave)
    }

    fn hint(self) -> &'static str {
        match self {
            GoalPick::Leave => "Every file keeps the Dolby Vision it came with",
            GoalPick::To(DvTarget::Removed) => "Files without Dolby Vision stay as they are",
            GoalPick::To(DvTarget::Profile81) => {
                "Files that are P8.1 already, or have no Dolby Vision, stay as they are"
            }
            // each says what it does, and the files it is not for stay
            GoalPick::To(target) => target_hint(target, false, false),
        }
    }
}

impl fmt::Display for GoalPick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GoalPick::Leave => "Leave as it is",
            GoalPick::To(DvTarget::Removed) => "Remove",
            GoalPick::To(target) => target.name_in(None),
        })
    }
}

/// What the Dolby Vision control shows. `None` while the files differ
fn shown_goal(files: &[&FileEntry]) -> Option<GoalPick> {
    let with_video = sessions(files).filter(|(_, session)| {
        let tracks = &session.edits().spec.tracks;
        tracks.iter().any(|track| track.kind == TrackKind::Video)
    });
    let mut goals = with_video.map(|(_, session)| GoalPick::of(session.edits()));
    let first = goals.next()??;

    goals.all(|goal| goal == Some(first)).then_some(first)
}

/// VIDEO's heading, with the control of the Dolby Vision goal, and the gear
/// of every video track where one of them can be encoded. `in_pane` says
/// that the gear's pane is open
pub fn video_heading<'a>(
    files: &[&'a FileEntry],
    in_pane: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let title = text("VIDEO")
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::section(Section::Tracks(Some(
            TrackKind::Video,
        ))));
    let shown = shown_goal(files);
    let goal = picker(
        focus,
        (Area::Workbench, GOAL),
        GoalPick::offered(files, shown),
        shown,
        |pick| {
            Message::Goal(match pick {
                GoalPick::Leave => None,
                GoalPick::To(target) => Some(DvGoal::of(target)),
            })
        },
    )
    .placeholder("mixed")
    .hint(|pick| pick.hint());
    let label = text("Dolby Vision")
        .size(theme::text::SMALL)
        .style(theme::text::soft);
    let read: Vec<&Session> = sessions(files).map(|(_, session)| session).collect();
    let gear = video_processing(&read).map(|press| {
        let encoded = read.iter().all(|session| {
            let spec = &session.edits().spec;
            let mut tracks = video::encodable_in(session.edits(), session.context());

            tracks.all(|track| {
                let intents = spec.transform(track);
                intents.and_then(Intents::video_encode).is_some()
            })
        });
        let gear = widgets::glyph_square(theme::icon::SETTINGS)
            .on_press(press)
            .style(theme::button::gear(in_pane, encoded));

        let gear = widgets::hinted(focus.control(Area::Workbench, GEAR, gear), "Processing");
        container(gear)
            .padding(padding::right(GEAR_FROM_END))
            .into()
    });
    let line = row![
        title,
        space().width(Fill),
        label,
        container(goal).width(GOAL_WIDTH)
    ]
    .extend(gear)
    .spacing(8)
    .align_y(Center);

    container(line)
        .padding(padding::vertical(4.0).left(TITLE_PADDING[1]).right(14.0))
        .style(theme::container::group_row(focus.rings_row()))
        .into()
}

/// Fits `Leave as it is` and the chevron
const GOAL_WIDTH: f32 = 140.0;
/// Puts the gear over those of the rows, which have their `↺` beside them
const GEAR_FROM_END: f32 = 24.0;

/// How P8.1 is made for a track without Dolby Vision. Each way has a
/// switch, since measuring decodes the whole picture of a file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MadeFrom {
    Hdr10Plus,
    Measuring,
}

impl MadeFrom {
    /// The way that `outcome` is about: the one its P8.1 is made in, or the
    /// one it could be made in
    fn of(outcome: &DvOutcome) -> Option<MadeFrom> {
        match outcome {
            DvOutcome::Set(set) => match set.source {
                RpuSource::Hdr10Plus { .. } => Some(MadeFrom::Hdr10Plus),
                RpuSource::MeasuredHdr10Plus { .. } => Some(MadeFrom::Measuring),
                _ => None,
            },
            DvOutcome::Nothing(WhyNothing::Hdr10Plus(_)) => Some(MadeFrom::Hdr10Plus),
            DvOutcome::Nothing(WhyNothing::Hdr10(_)) => Some(MadeFrom::Measuring),
            DvOutcome::Nothing(_) | DvOutcome::Unmet(_) => None,
        }
    }

    /// The peak that `goal` makes it with. `None` while the switch is off
    fn peak(self, goal: &DvGoal) -> Option<PeakSource> {
        match self {
            MadeFrom::Hdr10Plus => goal.from_hdr10plus,
            MadeFrom::Measuring => goal.by_measuring,
        }
    }

    /// `goal` with `peak` for this way
    fn with_peak(self, goal: DvGoal, peak: Option<PeakSource>) -> DvGoal {
        match self {
            MadeFrom::Hdr10Plus => DvGoal {
                from_hdr10plus: peak,
                ..goal
            },
            MadeFrom::Measuring => DvGoal {
                by_measuring: peak,
                ..goal
            },
        }
    }

    /// The peak a switch starts from, the one the pane of a single file
    /// starts from
    fn first_peak(self) -> PeakSource {
        match self {
            MadeFrom::Hdr10Plus => PeakSource::default(),
            MadeFrom::Measuring => PeakSource::MEASUREMENT_DEFAULT,
        }
    }
}

/// The files that P8.1 can be made for in the way `made_from`
fn count_made_from(files: &[&FileEntry], made_from: MadeFrom) -> usize {
    let takes = |session: &Session| {
        let asked = session.edits().asked.iter();
        let mut outcomes = asked.flat_map(|asked| &asked.outcomes);

        outcomes.any(|(_, outcome)| MadeFrom::of(outcome) == Some(made_from))
    };

    sessions(files)
        .filter(|(_, session)| takes(session))
        .count()
}

/// The switches under VIDEO while the goal is P8.1, for the files that have
/// no Dolby Vision to convert. A way that no file takes has no switch
pub fn made_dolby_vision<'a>(
    files: &[&'a FileEntry],
    decode_on: DecodeOnFacts<'_>,
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let goals = sessions(files).filter_map(|(_, session)| session.edits().asked.as_ref());
    let to_81 = goals.map(|asked| asked.goal);
    let Some(goal) = (to_81.into_iter()).find(|goal| goal.target == DvTarget::Profile81) else {
        return Vec::new();
    };

    let ways = [MadeFrom::Hdr10Plus, MadeFrom::Measuring].into_iter();
    let ways = ways.map(|way| (way, count_made_from(files, way)));

    ways.filter(|(_, count)| *count > 0)
        .map(|(way, count)| made_line(way, count, goal, decode_on, focus))
        .collect()
}

/// `Also from HDR10+ · 2 files`, with its switch, and the peak once it is on
fn made_line<'a>(
    way: MadeFrom,
    count: usize,
    goal: DvGoal,
    decode_on: DecodeOnFacts<'_>,
    focus: &Focus,
) -> Element<'a, Message> {
    let (words, hint, switch_id, peak_id) = match way {
        MadeFrom::Hdr10Plus => (
            "Also from HDR10+",
            "Makes P8.1 for files that have HDR10+ and no Dolby Vision",
            FROM_HDR10PLUS,
            HDR10PLUS_PEAK,
        ),
        MadeFrom::Measuring => (
            "Also by measuring",
            "Makes P8.1 for HDR10 files. It decodes the whole picture of each (slow)",
            BY_MEASURING,
            MEASURED_PEAK,
        ),
    };
    let peak = way.peak(&goal);
    let switch = toggler(peak.is_some())
        .on_toggle(move |on| {
            let peak = on.then(|| way.first_peak());
            Message::GoalWays(way.with_peak(goal, peak))
        })
        .size(14)
        .style(theme::toggler::switch);
    let label = text(format!("{words} · {}", plural(count, "file")))
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph);
    let mut line = row![
        focus.control(Area::Workbench, switch_id, switch),
        widgets::hinted(label, hint),
        space().width(Fill).height(MADE_LINE),
    ]
    .spacing(8)
    .align_y(Center);

    if let Some(peak) = peak {
        let peaks = PeakSource::ALL.into_iter();
        let peaks = peaks.filter(|peak| way == MadeFrom::Measuring || !peak.needs_measurement());
        let peak = picker(
            focus,
            (Area::Workbench, peak_id),
            peaks.collect(),
            Some(peak),
            move |peak| Message::GoalWays(way.with_peak(goal, Some(peak))),
        )
        .hint(peak_hint);
        let label = text("Peak source")
            .size(theme::text::SMALL)
            .style(theme::text::soft);
        line = line.push(label).push(container(peak).width(PEAK_WIDTH));
    }
    let line = container(line).padding([4.0, TITLE_PADDING[1]]);

    // only a measurement decodes
    let decodes = way == MadeFrom::Measuring && peak.is_some();
    let decode_on = decodes.then(|| {
        let picker = decode_on_picker(focus, Area::Workbench, decode_on).map(Message::DecodeOn);

        container(picker).padding([4.0, TITLE_PADDING[1]]).into()
    });

    column![line].extend(decode_on).into()
}

/// A line is as tall without its picker, so no other one moves when a switch
/// is turned
const MADE_LINE: f32 = 24.0;
/// Fits `max-scl-luminance` and the chevron
const PEAK_WIDTH: f32 = 170.0;

#[cfg(test)]
mod tests {
    use remuxkit_core::spec::TrackRef;
    use remuxkit_core::testing::{dolby_vision_7, hdr10};

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::Files;
    use crate::workbench::{Message as OfOneFile, State, VideoEdit, goal, update};

    const TO_81: DvGoal = DvGoal {
        target: DvTarget::Profile81,
        from_hdr10plus: None,
        by_measuring: None,
    };

    fn ask(files: &mut Files, goal: Option<DvGoal>) {
        for file in files.iter_mut() {
            let session = file.editable().unwrap();
            session.edit(|context, edits| goal::ask(edits, context, goal));
        }
    }

    fn all(files: &Files) -> Vec<&FileEntry> {
        files.iter().collect()
    }

    #[test]
    fn the_control_shows_the_goal_every_file_has_and_nothing_while_they_differ() {
        let mut files = rail(&[vec![dolby_vision_7(0)], vec![hdr10(0)]]);
        assert_eq!(shown_goal(&all(&files)), Some(GoalPick::Leave));
        ask(&mut files, Some(TO_81));
        let to_81 = Some(GoalPick::To(DvTarget::Profile81));
        assert_eq!(shown_goal(&all(&files)), to_81);

        // the first file's Dolby Vision is edited alone
        let first = files.iter_mut().next().unwrap();
        first.editable().unwrap().edit(|context, edits| {
            let edit = VideoEdit::Target(DvTarget::Mel);
            let edit = OfOneFile::VideoEdit(TrackRef::input(0), edit);
            let _ = update(&mut State::default(), edits, context, edit);
        });
        assert_eq!(shown_goal(&all(&files)), None);

        ask(&mut files, None);
        assert_eq!(shown_goal(&all(&files)), Some(GoalPick::Leave));
    }

    #[test]
    fn a_target_that_few_tracks_take_is_offered_where_one_takes_it() {
        let to = GoalPick::To;
        let always = [
            GoalPick::Leave,
            to(DvTarget::Profile81),
            to(DvTarget::Removed),
        ];
        let without = rail(&[vec![hdr10(0)]]);
        assert_eq!(GoalPick::offered(&all(&without), None), always);

        let mut files = rail(&[vec![hdr10(0)], vec![dolby_vision_7(0)]]);
        let mel = to(DvTarget::Mel);
        assert!(GoalPick::offered(&all(&files), None).contains(&mel));

        // the pick stays in the list once no track takes it any more
        let track = files.iter_mut().nth(1).unwrap();
        track
            .editable()
            .unwrap()
            .edit(|_, edits| edits.spec.tracks.clear());
        assert_eq!(GoalPick::offered(&all(&files), None), always);
        assert!(GoalPick::offered(&all(&files), Some(mel)).contains(&mel));
    }

    #[test]
    fn a_switch_counts_the_files_it_is_for_whether_it_is_on_or_off() {
        let mut files = rail(&[vec![dolby_vision_7(0)], vec![hdr10(0)], vec![hdr10(0)]]);
        let measured = |files: &Files| count_made_from(&all(files), MadeFrom::Measuring);
        assert_eq!(measured(&files), 0, "nothing is asked for");

        ask(&mut files, Some(TO_81));
        assert_eq!(measured(&files), 2);
        assert_eq!(count_made_from(&all(&files), MadeFrom::Hdr10Plus), 0);

        let peak = Some(MadeFrom::Measuring.first_peak());
        ask(&mut files, Some(MadeFrom::Measuring.with_peak(TO_81, peak)));
        assert_eq!(measured(&files), 2);
    }
}
