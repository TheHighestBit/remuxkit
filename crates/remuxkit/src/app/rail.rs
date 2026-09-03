use iced::Fill;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, progress_bar, row, scrollable, space, text};
use remuxkit_core::job::JobOutcome;
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::probe::display::{format_duration, format_size};

use super::{App, Message};
use crate::files::{FileEntry, JobState, Probe, describe};
use crate::theme::{self, Element, Theme};

impl App {
    pub(super) fn files_rail(&self) -> Element<'_, Message> {
        let drop_zone = button(
            text("Drop files or folders here, or click to add")
                .width(Fill)
                .center(),
        )
        .on_press(Message::AddFiles)
        .width(Fill)
        .padding([13, 10])
        .style(theme::button::drop_zone(self.drag_over));

        let list = scrollable(column(self.files.iter().map(|f| self.file_row(f))).spacing(4))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill);

        container(column![drop_zone, list, self.tools_footer()].spacing(12))
            .width(Fill)
            .height(Fill)
            .padding([14, 12])
            .style(theme::container::rail)
            .into()
    }

    fn file_row<'a>(&'a self, file: &'a FileEntry) -> Element<'a, Message> {
        // the job's state or the probe's in case no job is running
        let (status, style): (String, fn(&Theme) -> text::Style) = match (&file.probe, &file.job) {
            (Probe::Pending, _) => ("probing…".to_owned(), theme::text::faint),
            (Probe::Failed(e), _) => (describe(e.as_ref()), theme::text::danger),
            (Probe::Ready { sources, .. }, None) => (summary(&sources[0]), theme::text::dim),
            (_, Some(job)) => job_status(job),
        };

        let mut name = row![].spacing(6).align_y(iced::Center);
        if let Some(color) = file.job.as_ref().map(|j| self.theme.job_color(j)) {
            name = name.push(
                container(space())
                    .width(7)
                    .height(7)
                    .style(theme::container::dot(color)),
            );
        }
        let removable = !matches!(file.job, Some(JobState::Running { .. }));
        name = name
            .push(
                text(file.name())
                    .font(theme::font::UI_MEDIUM)
                    .wrapping(Wrapping::WordOrGlyph)
                    .width(Fill),
            )
            .push(
                button(theme::icon::glyph(theme::icon::CLOSE).size(theme::text::SMALL))
                    .on_press_maybe(removable.then_some(Message::Remove(file.id)))
                    .padding([1, 3])
                    .style(theme::button::ghost),
            );

        let mut body = column![
            name,
            text(status)
                .size(theme::text::SMALL)
                .font(theme::font::MONO)
                .wrapping(Wrapping::WordOrGlyph)
                .style(style),
        ]
        .spacing(4);

        if let Some(JobState::Running { progress, .. }) = &file.job {
            body = body.push(
                progress_bar(0.0..=1.0, progress.unwrap_or(0.0))
                    .girth(3)
                    .length(Fill),
            );
        }

        button(body)
            .on_press(Message::Select(file.id))
            .width(Fill)
            .padding([9, 10])
            .style(theme::button::file_row(self.active == Some(file.id)))
            .into()
    }

    fn tools_footer(&self) -> Element<'_, Message> {
        let line = match &self.tools_check {
            None => text("checking tools…").style(theme::text::faint),
            Some(Ok(())) => text("ffprobe · mkvmerge · mediainfo").style(theme::text::faint),
            Some(Err(e)) => text(describe(e)).style(theme::text::warning),
        };
        line.size(theme::text::SMALL)
            .font(theme::font::MONO)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    }
}

/// The rail row's one-word job status, `remuxing · 62%`, `done · 5.9 GiB`
fn job_status(job: &JobState) -> (String, fn(&Theme) -> text::Style) {
    match job {
        JobState::Queued => ("queued".to_owned(), theme::text::dim),
        JobState::Running {
            cancelling: true, ..
        } => ("cancelling…".to_owned(), theme::text::dim),
        JobState::Running { run, progress, .. } => {
            let in_place = run.spec.in_place();
            let verb = if in_place { "applying" } else { "remuxing" };
            let line = match progress {
                // mkvpropedit reports no progress
                None if in_place => "applying…".to_owned(),
                None => "starting…".to_owned(),
                Some(p) => format!("{verb} · {:.0}%", p * 100.0),
            };
            (line, theme::text::dim)
        }
        JobState::Done { report, .. } => {
            let mut line = match report.outcome {
                JobOutcome::Success => "done".to_owned(),
                JobOutcome::SuccessWithWarnings => "done · with warnings".to_owned(),
            };
            if let Some(size) = report.output.as_ref().and_then(|o| o.container.size_bytes) {
                line.push_str(&format!(" · {}", format_size(size)));
            }
            (line, |t: &Theme| text::Style {
                color: Some(t.success),
            })
        }
        JobState::Failed { .. } => ("failed".to_owned(), theme::text::danger),
    }
}

/// "8 tracks · 3:08:36 · 31.9 GiB", with whatever the probe knew
fn summary(info: &MediaInfo) -> String {
    let c = &info.container;
    let tracks = match info.tracks.len() {
        1 => "1 track".to_owned(),
        n => format!("{n} tracks"),
    };
    [
        Some(tracks),
        c.duration_secs.map(format_duration),
        c.size_bytes.map(format_size),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}
