use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, progress_bar, row, scrollable, space, text};
use iced::{Center, Fill};
use remuxkit_core::job::JobOutcome;
use remuxkit_core::plan::StepKind;
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::probe::display::{format_duration, format_size};

use super::{App, Message};
use crate::files::{FileEntry, JobState, Probe, describe};
use crate::jobs;
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, mono};

impl App {
    pub(super) fn files_rail(&self) -> Element<'_, Message> {
        let drop_zone = button(
            text("Drop files or folders here, or click to add")
                .size(theme::text::SMALL)
                .width(Fill)
                .center(),
        )
        .on_press(Message::AddFiles)
        .width(Fill)
        .padding([12, 10])
        .style(theme::button::drop_zone(self.drag_over));

        let rows = self
            .files
            .iter()
            .map(|f| self.file_row(f))
            .flat_map(|row| [row, widgets::hairline(|t| t.border_subtle)]);
        let list = scrollable(column(rows))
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
        let active = self.active == Some(file.id);
        // the job's state or the probe's in case no job is running
        let (status, style): (String, fn(&Theme) -> text::Style) = match (&file.probe, &file.job) {
            (Probe::Waiting, _) => ("waiting…".to_owned(), theme::text::dim),
            (Probe::Pending, _) => ("probing…".to_owned(), theme::text::dim),
            (Probe::Failed(e), _) => (describe(e.as_ref()), theme::text::danger),
            (Probe::Ready(session), None) => (summary(&session.sources()[0]), theme::text::dim),
            (_, Some(job)) => job_status(job),
        };

        let rule = match (&file.job, &file.probe) {
            (Some(job), _) => self.theme.job_color(job),
            (None, Probe::Failed(_)) => self.theme.danger,
            (None, _) if active => self.theme.accent,
            (None, _) => self.theme.border,
        };

        let removable = !matches!(file.job, Some(JobState::Running { .. }));
        let name = row![
            text(file.name())
                .font(if active {
                    theme::font::UI_MEDIUM
                } else {
                    theme::font::UI
                })
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::color(if active {
                    |t| t.text
                } else {
                    |t| t.text_soft
                }))
                .width(Fill),
            widgets::close()
                .on_press_maybe(removable.then_some(Message::Remove(file.id)))
                .padding([1, 3]),
        ]
        .spacing(6)
        .align_y(Center);

        let status = mono(status)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(style);
        let status: Element<'_, Message> = match file.probe {
            Probe::Waiting | Probe::Pending => row![
                widgets::spinner(10.0, matches!(file.probe, Probe::Pending)),
                status
            ]
            .spacing(6)
            .align_y(Center)
            .into(),
            _ => status.into(),
        };

        let mut body = column![name, status].spacing(4);

        if let Some(JobState::Running { run, .. }) = &file.job {
            body = body.push(
                progress_bar(0.0..=1.0, jobs::bar_share(&run.steps))
                    .girth(3)
                    .length(Fill),
            );
        }

        let body = row![
            container(space())
                .width(2)
                .height(Fill)
                .style(theme::container::paint(rule)),
            container(body).width(Fill).padding([8, 10]),
        ];

        button(body)
            .on_press(Message::Select(file.id))
            .width(Fill)
            .padding(0)
            .style(theme::button::rail_row(active))
            .into()
    }

    fn tools_footer(&self) -> Element<'_, Message> {
        let line = match &self.tools_check {
            None => "checking tools…".to_owned(),
            Some(Ok(())) => "ffprobe · ffmpeg · mkvmerge · mediainfo".to_owned(),
            Some(Err(e)) => return widgets::strip(describe(e), |t| t.warning),
        };
        mono(line)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::dim)
            .into()
    }
}

/// The rail row's one-word job status, `remuxing · 62%`, `done · 5.9 GiB`
pub(super) fn job_status(job: &JobState) -> (String, fn(&Theme) -> text::Style) {
    match job {
        JobState::Queued => ("queued".to_owned(), theme::text::dim),
        JobState::Running {
            cancelling: true, ..
        } => ("cancelling…".to_owned(), theme::text::dim),
        JobState::Running { run, .. } => {
            let steps = &run.steps;
            let kind = steps.running().map(|(_, step)| step.kind);
            let line = match steps.progress() {
                _ if steps.verifying() => "verifying…".to_owned(),
                // mkvpropedit reports no progress
                None => match kind {
                    Some(kind @ StepKind::EditInPlace) => format!("{}…", kind.verb()),
                    _ => "starting…".to_owned(),
                },
                Some(p) => format!(
                    "{} · {:.0}%",
                    kind.unwrap_or(StepKind::Remux).verb(),
                    p * 100.0
                ),
            };
            let line = match jobs::step_count(steps) {
                Some(count) => format!("{count} · {line}"),
                None => line,
            };
            (line, |t: &Theme| text::Style {
                color: Some(t.running),
            })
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
