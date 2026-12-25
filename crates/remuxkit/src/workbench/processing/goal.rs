//! What the Dolby Vision section of many tracks asks of them all: the profile
//! they go to, and whether P8.1 is made where there is none to convert

use std::fmt;

use iced::Center;
use iced::widget::{Id, row, text};
use remuxkit_core::bulk::{DvGoal, DvOutcome, WhyNothing};
use remuxkit_core::spec::{
    DolbyVision, DvTarget, Intents, PeakSource, RpuSource, TrackRef, output_codec,
    written_stream_targets,
};

use super::many::{ManyTrack, takes_dolby_vision};
use super::{
    MIXED, alike, first_target, hdr10plus_measurable, hdr10plus_present, peak_hint, target_hint,
};
use crate::files::Edits;
use crate::focus::Focus;
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::Message;

const GOAL: Id = Id::new("processing.goal");
const FROM_HDR10PLUS: Id = Id::new("processing.goal.from_hdr10plus");
const HDR10PLUS_PEAK: Id = Id::new("processing.goal.hdr10plus_peak");
const BY_MEASURING: Id = Id::new("processing.goal.by_measuring");
const MEASURED_PEAK: Id = Id::new("processing.goal.measured_peak");

/// A choice of the profile picker. `Keep` leaves each track the Dolby Vision
/// it came with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GoalPick(DvTarget);

impl GoalPick {
    /// The picks for `tracks`, which hold `shown`. P8.1 is always offered,
    /// and the others only where one of the tracks takes them
    fn offered(tracks: &[ManyTrack<'_>], shown: Option<GoalPick>) -> Vec<GoalPick> {
        let taken: Vec<DvTarget> = tracks.iter().flat_map(own_targets).collect();
        let taken = |target: &DvTarget| match target {
            DvTarget::Profile81 | DvTarget::Keep => true,
            _ => taken.contains(target) || shown == Some(GoalPick(*target)),
        };
        let all = [
            DvTarget::Profile81,
            DvTarget::Profile81Mapped,
            DvTarget::Mel,
            DvTarget::Profile84,
            DvTarget::Removed,
            DvTarget::Keep,
        ];

        all.into_iter().filter(taken).map(GoalPick).collect()
    }

    /// What the picker holds for `track`. What its encode needs is no pick.
    /// `None` for RPUs that its own file was given from elsewhere
    fn of(track: TrackRef, edits: &Edits) -> Option<GoalPick> {
        if let Some(asked) = edits.asked.iter().find(|asked| asked.track == track) {
            return Some(GoalPick(asked.goal.target));
        }
        let video = edits.spec.transform(track).and_then(Intents::video);
        let set = video.and_then(|video| video.dolby_vision.as_ref());
        let by_encode = |set: &&DolbyVision| {
            let mut made = edits.dv_by_encode.iter();

            made.any(|(of, made)| *of == track && made == *set)
        };
        let Some(set) = set.filter(|set| !by_encode(set)) else {
            return Some(GoalPick(DvTarget::Keep));
        };

        (set.source == RpuSource::Track).then_some(GoalPick(set.target))
    }

    fn hint(&self) -> &'static str {
        match self.0 {
            DvTarget::Keep => "Converts nothing but what an encode needs converted",
            DvTarget::Removed => "Tracks without Dolby Vision stay as they are",
            DvTarget::Profile81 => {
                "Tracks that are P8.1 already, or have no Dolby Vision, stay as they are"
            }
            // each says what it does, and the tracks it is not for stay
            target => target_hint(target, false, false),
        }
    }
}

impl fmt::Display for GoalPick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.name_in(None))
    }
}

/// What the picker shows for `tracks`. `None` while they differ
fn shown_goal(tracks: &[ManyTrack<'_>]) -> Option<GoalPick> {
    alike(tracks.iter().map(|of| GoalPick::of(of.track, of.edits))).flatten()
}

/// The targets of the RPUs that the track came with. Empty without any
fn own_targets(of: &ManyTrack<'_>) -> Vec<DvTarget> {
    let Some(video) = of.video() else {
        return Vec::new();
    };
    let encode = of.intents().and_then(Intents::video_encode);
    let codec = output_codec(video, encode.as_ref());

    written_stream_targets(video, &RpuSource::Track, &of.context.files, codec)
}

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

    /// The peak a switch starts from, the one the section of a single track
    /// starts from
    fn first_peak(self) -> PeakSource {
        match self {
            MadeFrom::Hdr10Plus => PeakSource::default(),
            MadeFrom::Measuring => PeakSource::MEASUREMENT_DEFAULT,
        }
    }
}

/// How many of `tracks` P8.1 can be made for in the way `made_from`
fn count_made_from(tracks: &[ManyTrack<'_>], made_from: MadeFrom) -> usize {
    let is_made = |of: &&ManyTrack<'_>| {
        let mut asked = of.edits.asked.iter();
        let asked = asked.find(|asked| asked.track == of.track);
        let outcome = asked.and_then(|asked| asked.outcome.as_ref());

        outcome.and_then(MadeFrom::of) == Some(made_from)
    };

    tracks.iter().filter(is_made).count()
}

/// What the switch of the section starts `tracks` with: what that of a
/// single track starts it with, where they agree. P8.1 otherwise, for those
/// that have a Dolby Vision to convert. `None` where there is nothing to do
pub fn first_goal(tracks: &[ManyTrack<'_>]) -> Option<DvGoal> {
    let start = |of: &ManyTrack<'_>| {
        let own = own_targets(of);
        let source = of.context.sources.get(of.track.source)?;
        if !takes_dolby_vision(of.track, of.context) {
            None
        } else if !own.is_empty() {
            Some((first_target(&own), None))
        } else if hdr10plus_present(of.track, source) {
            Some((DvTarget::Profile81, Some(MadeFrom::Hdr10Plus)))
        } else {
            let measures = hdr10plus_measurable(of.track, source);
            measures.then_some((DvTarget::Profile81, Some(MadeFrom::Measuring)))
        }
    };
    let starts: Vec<(DvTarget, Option<MadeFrom>)> = tracks.iter().filter_map(start).collect();
    if starts.is_empty() {
        return None;
    }

    let target = alike(starts.iter().map(|(target, _)| *target));
    let goal = DvGoal::of(target.unwrap_or(DvTarget::Profile81));
    // it is made for them all, or for none until a switch says so
    let ways: Option<Vec<MadeFrom>> = starts.iter().map(|(_, way)| *way).collect();
    let goal = (ways.into_iter().flatten()).fold(goal, |goal, way| {
        way.with_peak(goal, Some(way.first_peak()))
    });

    (goal.target != DvTarget::Keep).then_some(goal)
}

/// The profile picker of `tracks`. Under it, while the profile is P8.1, a
/// switch for each way to make it for those without a Dolby Vision to
/// convert. A way that none of them takes has no switch
pub(super) fn rows<'a>(tracks: &[ManyTrack<'_>], focus: &Focus) -> Vec<Element<'a, Message>> {
    let shown = shown_goal(tracks);
    let offered = GoalPick::offered(tracks, shown);
    let profile = super::picker(focus, GOAL, offered, shown, |pick| {
        Message::Goal((pick.0 != DvTarget::Keep).then(|| DvGoal::of(pick.0)))
    })
    .placeholder(MIXED)
    .hint(GoalPick::hint);
    let profile = super::labelled("Profile", None, profile);

    let asked = tracks.iter().flat_map(|of| {
        let asked = of.edits.asked.iter();
        asked.filter(|asked| asked.track == of.track)
    });
    let mut goals = asked.map(|asked| asked.goal);
    let to_81 = goals.find(|goal| goal.target == DvTarget::Profile81);
    let made = to_81.into_iter().flat_map(|goal| {
        let ways = [MadeFrom::Hdr10Plus, MadeFrom::Measuring].into_iter();
        let ways = ways.map(|way| (way, count_made_from(tracks, way)));

        ways.filter(|(_, count)| *count > 0)
            .flat_map(move |(way, count)| made_rows(way, count, goal, focus))
    });

    std::iter::once(profile).chain(made).collect()
}

/// `Also from HDR10+ · 2 tracks` with its switch, and the peak once it is on
fn made_rows<'a>(
    way: MadeFrom,
    count: usize,
    goal: DvGoal,
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let (words, hint, switch_id, peak_id) = match way {
        MadeFrom::Hdr10Plus => (
            "Also from HDR10+",
            "Makes P8.1 for tracks that have HDR10+ and no Dolby Vision",
            FROM_HDR10PLUS,
            HDR10PLUS_PEAK,
        ),
        MadeFrom::Measuring => (
            "Also by measuring",
            "Makes P8.1 for HDR10 tracks. It decodes the whole picture of each (slow)",
            BY_MEASURING,
            MEASURED_PEAK,
        ),
    };
    let peak = way.peak(&goal);
    let switch = super::switch(focus, switch_id, peak.is_some(), move |on| {
        let peak = on.then(|| way.first_peak());
        Message::GoalWays(way.with_peak(goal, peak))
    });
    let words = text(format!("{words} · {}", plural(count, "track")));
    let words = widgets::hinted(words.size(theme::text::SMALL), hint);
    let line = row![switch, words].spacing(8).align_y(Center).into();

    let peak = peak.map(|peak| {
        let peaks = PeakSource::ALL.into_iter();
        let peaks = peaks.filter(|peak| way == MadeFrom::Measuring || !peak.needs_measurement());
        let set = move |peak| Message::GoalWays(way.with_peak(goal, Some(peak)));
        let picker = super::picker(focus, peak_id, peaks.collect(), Some(peak), set);
        let hint = Some("Sets the peak brightness of each generated shot");

        super::labelled("Peak source", hint, picker.hint(peak_hint))
    });

    std::iter::once(line).chain(peak).collect()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{dolby_vision_7, hdr10, video};

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::{Files, Probe};
    use crate::workbench::{State, VideoEdit, goal, update};

    const TO_81: DvGoal = DvGoal {
        target: DvTarget::Profile81,
        from_hdr10plus: None,
        by_measuring: None,
    };

    fn ask(files: &mut Files, goal: Option<DvGoal>) {
        for file in files.iter_mut() {
            let session = file.editable().unwrap();
            session.edit(|context, edits| goal::ask(edits, context, goal, |_| true));
        }
    }

    /// The first track of each file
    fn all(files: &Files) -> Vec<ManyTrack<'_>> {
        let first = files.iter().map(|file| {
            let Probe::Ready(session) = &file.probe else {
                unreachable!("a read file")
            };

            ManyTrack {
                track: TrackRef::input(0),
                file: file.name(),
                context: session.context(),
                edits: session.edits(),
                line_trial: None,
                crop_detection: None,
            }
        });

        first.collect()
    }

    #[test]
    fn the_picker_shows_the_goal_every_track_has_and_nothing_while_they_differ() {
        let mut files = rail(&[vec![dolby_vision_7(0)], vec![hdr10(0)]]);
        assert_eq!(shown_goal(&all(&files)), Some(GoalPick(DvTarget::Keep)));
        ask(&mut files, Some(TO_81));
        let to_81 = Some(GoalPick(DvTarget::Profile81));
        assert_eq!(shown_goal(&all(&files)), to_81);

        // that of the first file is edited alone
        let first = files.iter_mut().next().unwrap();
        first.editable().unwrap().edit(|context, edits| {
            let edit = VideoEdit::Target(DvTarget::Mel);
            let edit = Message::VideoEdit(TrackRef::input(0), edit);
            let _ = update(&mut State::default(), edits, context, edit);
        });
        assert_eq!(shown_goal(&all(&files)), None);

        ask(&mut files, None);
        assert_eq!(shown_goal(&all(&files)), Some(GoalPick(DvTarget::Keep)));
    }

    #[test]
    fn a_target_that_few_tracks_take_is_offered_where_one_takes_it() {
        let to = GoalPick;
        let always = [to(DvTarget::Profile81), to(DvTarget::Keep)];
        let without = rail(&[vec![hdr10(0)]]);
        assert_eq!(GoalPick::offered(&all(&without), None), always);

        let files = rail(&[vec![hdr10(0)], vec![dolby_vision_7(0)]]);
        let offered = GoalPick::offered(&all(&files), None);
        let [mel, none] = [to(DvTarget::Mel), to(DvTarget::Removed)];
        assert!(offered.contains(&mel) && offered.contains(&none));

        // the pick stays in the list where no track takes it any more
        assert!(GoalPick::offered(&all(&without), Some(mel)).contains(&mel));
    }

    #[test]
    fn the_switch_starts_with_what_that_of_a_single_track_does() {
        let first = |tracks: &[Track]| {
            let files: Vec<Vec<Track>> = tracks.iter().map(|track| vec![track.clone()]).collect();

            first_goal(&all(&rail(&files)))
        };
        assert_eq!(first(&[dolby_vision_7(0), dolby_vision_7(0)]), Some(TO_81));
        let to_measure = || {
            let mut track = hdr10(0);
            if let Track::Video(video) = &mut track {
                video.pix_fmt = Some("yuv420p10le".to_owned());
                video.color.matrix = Some("bt2020nc".to_owned());
            }
            track
        };
        let measured = MadeFrom::Measuring.with_peak(TO_81, Some(PeakSource::MEASUREMENT_DEFAULT));
        assert_eq!(first(&[to_measure(), to_measure()]), Some(measured));
        assert_eq!(first(&[video(0)]), None);

        // it measures no track beside one that has a Dolby Vision
        assert_eq!(first(&[dolby_vision_7(0), to_measure()]), Some(TO_81));
    }

    #[test]
    fn a_switch_counts_the_tracks_it_is_for_whether_it_is_on_or_off() {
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
