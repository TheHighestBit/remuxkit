use std::fmt;

use iced::widget::{Id, column, container, row, scrollable, space, text, toggler};
use iced::{Center, Fill, padding};
use remuxkit_core::bulk::{DvGoal, DvOutcome, WhyNothing};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{DvTarget, PeakSource, RpuSource};

use super::Message;
use crate::files::{Edits, FileEntry, FileId, Probe, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element, Section};
use crate::widgets::{self, picker};
use crate::workbench::{DecodeOnFacts, SIDE, TITLE_PADDING, decode_on_picker, peak_hint};

const GOAL: Id = Id::new("bulk.goal");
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
    const ALL: [GoalPick; 3] = [
        GoalPick::Leave,
        GoalPick::To(DvTarget::Profile81),
        GoalPick::To(DvTarget::Removed),
    ];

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
            GoalPick::To(_) => {
                "Files that are P8.1 already, or have no Dolby Vision, stay as they are"
            }
        }
    }
}

impl fmt::Display for GoalPick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GoalPick::Leave => "Leave as it is",
            GoalPick::To(DvTarget::Removed) => "Remove",
            GoalPick::To(_) => "P8.1",
        })
    }
}

/// The files that an edit of the selection reaches: those that were read
/// and that no job holds. A finished one is reached again once its report
/// is taken away
pub fn reached(files: &[&FileEntry]) -> Vec<FileId> {
    sessions(files).map(|(file, _)| file.id).collect()
}

fn sessions<'a>(files: &[&'a FileEntry]) -> impl Iterator<Item = (&'a FileEntry, &'a Session)> {
    files.iter().filter_map(|&file| match &file.probe {
        Probe::Ready(session) if file.job.is_none() => Some((file, &**session)),
        _ => None,
    })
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

/// The table of `files`, which were all read
pub fn view<'a>(
    files: &[&'a FileEntry],
    decode_on: DecodeOnFacts<'_>,
    focus: &Focus,
) -> Element<'a, Message> {
    let video = column![video_heading(files, focus)]
        .extend(made_dolby_vision(files, decode_on, focus))
        .spacing(4);
    let table = scrollable(column![video].spacing(18))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(Fill)
        .height(Fill);

    column![head(files), widgets::hairline(|t| t.border_subtle), table]
        .spacing(14)
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

/// How many files the edits reach, and which files these are. Those that a
/// job holds or has finished are counted apart
fn head<'a>(files: &[&'a FileEntry]) -> Element<'a, Message> {
    let reached: Vec<&FileEntry> = sessions(files).map(|(file, _)| file).collect();
    let title = widgets::pane_title(plural(reached.len(), "file"));
    let mut facts: Vec<String> = Vec::new();
    match reached[..] {
        [] => {}
        [only] => facts.push(only.name()),
        [first, .., last] => facts.push(format!("{} … {}", first.name(), last.name())),
    }
    let count = |of: fn(&FileEntry) -> bool| files.iter().filter(|file| of(file)).count();
    let held = count(FileEntry::held_by_job);
    if held > 0 {
        facts.push(format!("{held} in the queue"));
    }
    let finished = count(|file| file.job.is_some() && !file.held_by_job());
    if finished > 0 {
        facts.push(format!("{finished} finished"));
    }

    let facts = text(facts.join(" · "))
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(theme::text::dim);

    container(column![title, facts].spacing(4))
        .padding(TITLE_PADDING)
        .into()
}

/// VIDEO's heading, with the control of the Dolby Vision goal
fn video_heading<'a>(files: &[&'a FileEntry], focus: &Focus) -> Element<'a, Message> {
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
        GoalPick::ALL.to_vec(),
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
    let line = row![
        title,
        space().width(Fill),
        label,
        container(goal).width(GOAL_WIDTH)
    ]
    .spacing(8)
    .align_y(Center);

    container(line)
        .padding([4.0, TITLE_PADDING[1]])
        .style(theme::container::group_row(false))
        .into()
}

/// Fits `Leave as it is` and the chevron
const GOAL_WIDTH: f32 = 140.0;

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
fn made_dolby_vision<'a>(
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
            Message::Goal(Some(way.with_peak(goal, peak)))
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
            move |peak| Message::Goal(Some(way.with_peak(goal, Some(peak)))),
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
    use std::path::Path;

    use remuxkit_core::probe::Track;
    use remuxkit_core::spec::TrackRef;
    use remuxkit_core::testing::{audio, dolby_vision_7, hdr10, numbered_matroska_info};
    use remuxkit_core::tools::Tools;

    use super::*;
    use crate::files::{Files, JobState};
    use crate::workbench::{Message as OfOneFile, State, VideoEdit, goal, update};

    const TO_81: DvGoal = DvGoal {
        target: DvTarget::Profile81,
        from_hdr10plus: None,
        by_measuring: None,
    };

    /// A rail with a file for each of `videos`
    fn rail(videos: Vec<Track>) -> Files {
        let mut files = Files::default();
        for (at, video) in videos.into_iter().enumerate() {
            let path = Path::new("m").join(format!("{at}.mkv"));
            let (id, _) = files.open(path.clone());
            let probe = numbered_matroska_info(vec![video, audio(1)]);
            files.get_mut(id).unwrap().probe = Probe::ready(probe, &path);
        }

        files
    }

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
        let mut files = rail(vec![dolby_vision_7(0), hdr10(0)]);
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
    fn a_switch_counts_the_files_it_is_for_whether_it_is_on_or_off() {
        let mut files = rail(vec![dolby_vision_7(0), hdr10(0), hdr10(0)]);
        let measured = |files: &Files| count_made_from(&all(files), MadeFrom::Measuring);
        assert_eq!(measured(&files), 0, "nothing is asked for");

        ask(&mut files, Some(TO_81));
        assert_eq!(measured(&files), 2);
        assert_eq!(count_made_from(&all(&files), MadeFrom::Hdr10Plus), 0);

        let peak = Some(MadeFrom::Measuring.first_peak());
        ask(&mut files, Some(MadeFrom::Measuring.with_peak(TO_81, peak)));
        assert_eq!(measured(&files), 2);
    }

    #[test]
    fn edits_reach_no_file_with_a_job_or_a_report() {
        let mut files = rail(vec![hdr10(0), hdr10(0), hdr10(0)]);
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        files.get_mut(ids[0]).unwrap().job = Some(JobState::Queued(Tools::default()));
        files.get_mut(ids[1]).unwrap().job = Some(crate::files::failed_job());
        assert_eq!(reached(&all(&files)), [ids[2]]);
    }
}
