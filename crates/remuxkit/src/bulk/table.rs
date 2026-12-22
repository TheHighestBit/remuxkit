use std::fmt;

use iced::widget::{Id, column, container, row, scrollable, space, text};
use iced::{Center, Fill, padding};
use remuxkit_core::bulk::DvGoal;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{DvTarget, RpuSource};

use super::Message;
use crate::files::{Edits, FileEntry, FileId, Probe, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element, Section};
use crate::widgets::{self, picker};
use crate::workbench::{SIDE, TITLE_PADDING};

const GOAL: Id = Id::new("bulk.goal");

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
pub fn view<'a>(files: &[&'a FileEntry], focus: &Focus) -> Element<'a, Message> {
    let table = scrollable(column![video(files, focus)].spacing(18))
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

/// VIDEO, with the control of the Dolby Vision goal
fn video<'a>(files: &[&'a FileEntry], focus: &Focus) -> Element<'a, Message> {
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
    fn edits_reach_no_file_with_a_job_or_a_report() {
        let mut files = rail(vec![hdr10(0), hdr10(0), hdr10(0)]);
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        files.get_mut(ids[0]).unwrap().job = Some(JobState::Queued(Tools::default()));
        files.get_mut(ids[1]).unwrap().job = Some(crate::files::failed_job());
        assert_eq!(reached(&all(&files)), [ids[2]]);
    }
}
