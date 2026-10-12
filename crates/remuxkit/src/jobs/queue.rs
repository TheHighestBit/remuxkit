use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, operation, row, scrollable, space, text};
use iced::{Center, Fill, Padding, Task};

use super::{Message, step_count};
use crate::files::{FileEntry, FileId, JobState};
use crate::focus::{Area, Focus, QUEUE as QUEUE_LIST};
use crate::theme::{self, Element, Theme};
use crate::widgets::sortable::sortable;
use crate::widgets::{self, hairline, mono};

/// The grip zone in front of a queued row
const HANDLE: f32 = 18.0;
const QUEUE: &str = "jobs.queue";
const PAUSED: Id = Id::new("jobs.paused");

pub fn scroll(dy: f32) -> Task<Message> {
    operation::scroll_by(QUEUE, AbsoluteOffset { x: 0.0, y: dy })
}

/// The QUEUE pane: `queue` is the running job, then the queued ones in
/// start order; a row selects its file
pub fn queue<'a>(
    queue: &[&'a FileEntry],
    active: Option<FileId>,
    paused: bool,
    palette: &Theme,
    focus: &Focus,
) -> Element<'a, Message> {
    let (running, queued): (Vec<&'a FileEntry>, Vec<&'a FileEntry>) = queue
        .iter()
        .copied()
        .partition(|f| matches!(f.job, Some(JobState::Running { .. })));
    let summary = match (running.len(), queued.len()) {
        (r, 0) => format!("{r} running"),
        (0, q) => format!("{q} queued"),
        (r, q) => format!("{r} running · {q} queued"),
    };

    // the open file is the one the list's keys are on. With the open file
    // out of the queue, the list draws the ring itself
    let ringed = focus.rings(&QUEUE_LIST);
    let lists_open_file = queue.iter().any(|file| Some(file.id) == active);
    let row = |file: &&'a FileEntry| {
        let active = active == Some(file.id);
        queue_row(file, active, active && ringed, palette)
    };
    // the running job keeps its place; the queued ones can be dragged
    let mut rows = column(running.iter().map(row));
    if !queued.is_empty() {
        rows = rows.push(
            sortable(
                queued.iter().map(|file| (file.id, row(file))),
                Message::Move,
            )
            .on_scroll(Message::Scroll)
            .handle(HANDLE),
        );
    }

    column![
        row![
            mono(summary)
                .size(theme::text::SMALL)
                .style(theme::text::dim),
            space::horizontal(),
            focus.control(
                Area::Queue,
                PAUSED,
                widgets::small_button("paused")
                    .on_press(Message::Pause(!paused))
                    .style(theme::button::pill(paused)),
            ),
        ]
        .spacing(6)
        .align_y(Center),
        focus.region(
            Area::Queue,
            QUEUE_LIST,
            !lists_open_file,
            scrollable(rows)
                .id(QUEUE)
                .direction(scrollable::Direction::Vertical(
                    theme::scrollable::thin_scrollbar(),
                ))
                .height(Fill),
        ),
    ]
    .spacing(6)
    .into()
}

/// The id of the QUEUE row of the file `file`, which the keys scroll into
/// view
pub fn queue_row_id(file: FileId) -> Id {
    Id::from(format!("queue.{file:?}"))
}

/// A status dot, the file name, the percentage while it runs. `ringed` is
/// set while the list's keys are on the row
fn queue_row<'a>(
    file: &'a FileEntry,
    active: bool,
    ringed: bool,
    palette: &Theme,
) -> Element<'a, Message> {
    let dot = file.job.as_ref().map(|job| {
        container(space())
            .width(6)
            .height(6)
            .style(theme::container::dot(palette.job_color(job)))
    });
    let progress = match &file.job {
        Some(JobState::Running {
            cancelling: true, ..
        }) => Some("cancelling…".to_owned()),
        Some(JobState::Running { run, .. }) => {
            run.steps.progress().map(|p| match step_count(&run.steps) {
                Some(count) => format!("{count} · {:.0}%", p * 100.0),
                None => format!("{:.0}%", p * 100.0),
            })
        }
        _ => None,
    };

    let line = row![space().width(HANDLE)]
        .extend(dot.map(Element::from))
        .push(
            container(
                text(file.name())
                    .size(theme::text::SMALL)
                    .wrapping(Wrapping::None)
                    .style(theme::text::color(if active {
                        |t| t.text
                    } else {
                        |t| t.text_soft
                    })),
            )
            .width(Fill)
            .clip(true),
        )
        .extend(progress.map(|p| {
            mono(p)
                .size(theme::text::SMALL)
                .style(theme::text::color(|t| t.running))
                .into()
        }))
        .spacing(8)
        .align_y(Center);

    // the grip's gutter is the row's left padding
    let row = button(line)
        .on_press(Message::Select(file.id))
        .width(Fill)
        .padding(Padding {
            top: 6.0,
            right: 8.0,
            bottom: 6.0,
            left: 0.0,
        })
        .style(theme::button::rail_row(active, ringed));

    column![
        container(row).id(queue_row_id(file.id)),
        hairline(|t| t.border_subtle),
    ]
    .into()
}
