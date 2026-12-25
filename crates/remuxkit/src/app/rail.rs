use std::iter;

use iced::widget::text::Wrapping;
use iced::widget::{
    Id, button, column, container, progress_bar, row, scrollable, space, stack, text,
};
use iced::{Center, Fill};
use remuxkit_core::job::{JobOutcome, Verification};
use remuxkit_core::plan::StepKind;
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::probe::display::{format_duration, format_size};

use super::dialogs::TAKES_BOTH;
use super::{App, Message, RAIL_PADDING, Shown, rail_row_id};
use crate::files::{FileEntry, JobState, Probe, describe};
use crate::focus::{Area, RAIL};
use crate::jobs;
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Tone, mono};

/// The stop of the card that adds files
pub(super) const ADD_FILES: Id = Id::new("rail.add_files");
/// The stop of the button that adds folders
const ADD_FOLDERS: Id = Id::new("rail.add_folders");
const FOLDERS_WIDTH: f32 = 34.0;
/// The stop of the footer's `Keybinds`
const KEYBINDS: Id = Id::new("rail.keybinds");
/// The stop of the footer's `Licences`
const LICENCES: Id = Id::new("rail.licences");

impl App {
    pub(super) fn files_rail(&self) -> Element<'_, Message> {
        let invite = row![
            theme::icon::glyph(match TAKES_BOTH {
                true => theme::icon::FOLDER_PLUS,
                false => theme::icon::PLUS,
            })
            .size(theme::text::SMALL),
            text("Drop files or folders here or click to add")
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph),
        ]
        .spacing(8)
        .align_y(Center);
        // as high as the title box beside it
        let drop_zone = button(container(invite).center_x(Fill))
            .on_press(Message::AddFiles)
            .width(Fill)
            .padding(widgets::CARD_PADDING)
            .style(theme::button::drop_zone(self.drag_over));
        let drop_zone = self.focus.control(Area::Rail, ADD_FILES, drop_zone);
        let drop_zone = match TAKES_BOTH {
            true => drop_zone,
            false => self.beside_folders_button(drop_zone),
        };

        // the open file, or the first of the selected ones, is where the
        // rail's keys go on from
        let ringed = self.first_shown().filter(|_| self.focus.rings(&RAIL));
        let rows = self
            .files
            .iter()
            .map(|f| self.file_row(f, ringed == Some(f.id)))
            .flat_map(|row| [row, widgets::hairline(|t| t.border_subtle)]);
        let list = scrollable(column(rows))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill);
        // an empty list is no stop, since nothing in it could show the focus
        let list: Element<'_, Message> = match self.files.iter().next().is_none() {
            true => list.into(),
            false => self.focus.region(Area::Rail, RAIL, false, list),
        };

        let body = column![drop_zone]
            .extend(self.selection_head())
            .extend([list, self.tools_footer()]);
        container(body.spacing(12))
            .width(Fill)
            .height(Fill)
            .padding(RAIL_PADDING)
            .style(theme::container::rail)
            .into()
    }

    /// The card with a button for folders beside it, for a system whose
    /// dialog of files takes none
    fn beside_folders_button<'a>(&'a self, card: Element<'a, Message>) -> Element<'a, Message> {
        let glyph = theme::icon::glyph(theme::icon::FOLDER_PLUS).size(theme::text::SMALL);
        let folders = button(container(glyph).center(Fill))
            .on_press(Message::AddFolders)
            .width(FOLDERS_WIDTH)
            .height(Fill)
            .padding(0)
            .style(theme::button::card);
        let folders = widgets::hinted(folders, "Add folders");
        let folders = self.focus.control(Area::Rail, ADD_FOLDERS, folders);

        // a row does not know the card's height before it lays the button
        // out, so the button lies over the room that the row leaves
        let beside = row![card, space().width(FOLDERS_WIDTH)].spacing(8);
        stack![beside, container(folders).align_right(Fill).height(Fill)].into()
    }

    /// `ringed` is the row that the rail's keys are at
    fn file_row<'a>(&'a self, file: &'a FileEntry, ringed: bool) -> Element<'a, Message> {
        let active = match self.shown {
            Shown::Selection => self.bulk.holds(file.id),
            shown => shown.file() == Some(file.id),
        };
        // the job's state or the probe's in case no job is running
        let (status, style): (String, fn(&Theme) -> text::Style) = match (&file.probe, &file.job) {
            (Probe::Waiting, _) => ("waiting…".to_owned(), theme::text::dim),
            (Probe::Pending, _) => ("probing…".to_owned(), theme::text::dim),
            // the centre pane holds the error
            (Probe::Failed(_), _) => ("probe failed".to_owned(), theme::text::danger),
            (Probe::Ready(session), None) => {
                (summary(&session.context().sources[0]), theme::text::dim)
            }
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
                .font(theme::font::row_title(active))
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::name(active))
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

        let row = button(body)
            .on_press(Message::RailRow(file.id))
            .width(Fill)
            .padding(0)
            .style(theme::button::rail_row(active, ringed));

        container(row).id(rail_row_id(file.id)).into()
    }

    /// Under a hairline at the rail's foot: remuxkit and the libraries with
    /// their versions. Once the check of the tools has failed, why the
    /// tools cannot be used stands in their place. Under them, `Keybinds`
    /// and `Licences` open their pages
    fn tools_footer(&self) -> Element<'_, Message> {
        let line = |s: &str| {
            widgets::selectable_mono(s.to_owned())
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::dim)
        };
        let status: Element<'_, Message> = match &self.tools_check {
            None | Some(Ok(())) => line(&version_lines()).into(),
            Some(Err(e)) => widgets::strip(describe(e), Tone::Warning),
        };
        let page = |label, message| {
            widgets::small_button(label)
                .on_press(message)
                .style(theme::button::secondary)
        };
        let keybinds = page("Keybinds", Message::OpenKeybinds);
        let licences = page("Licences", Message::OpenLicences);
        let pages = row![
            self.focus.control(Area::Rail, KEYBINDS, keybinds),
            self.focus.control(Area::Rail, LICENCES, licences),
        ]
        .spacing(6);

        column![widgets::hairline(|t| t.border_subtle), status, pages]
            .spacing(10)
            .into()
    }
}

/// The rail row's one-word job status, `remuxing · 62%`, `done · 5.9 GiB`.
/// A job that ran to its end is `diverged` when its output diverges from
/// its spec, and `unverified` when the output could not be verified
pub(super) fn job_status(job: &JobState) -> (String, fn(&Theme) -> text::Style) {
    match job {
        JobState::Queued(_) => ("queued".to_owned(), theme::text::dim),
        JobState::Running {
            cancelling: true, ..
        } => ("cancelling…".to_owned(), theme::text::dim),
        JobState::Running { run, .. } => {
            let steps = &run.steps;
            let running = steps.running().map(|(_, step)| step);
            let line = match (steps.progress(), running) {
                _ if steps.verifying() => "verifying…".to_owned(),
                (Some(p), Some(step)) => format!("{} · {:.0}%", step.verb, p * 100.0),
                // an edit in place that has reported no progress
                (None, Some(step)) if step.kind == StepKind::EditInPlace => {
                    format!("{}…", step.verb)
                }
                _ => "starting…".to_owned(),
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
            let mut line = match (&report.verification, report.outcome) {
                (Verification::Diverged(_), _) => "diverged".to_owned(),
                (Verification::Failed(_), _) => "unverified".to_owned(),
                (Verification::Clean, JobOutcome::Success) => "done".to_owned(),
                (Verification::Clean, JobOutcome::SuccessWithWarnings) => {
                    "done · with warnings".to_owned()
                }
            };
            if let Some(size) = report.output.as_ref().and_then(|o| o.container.size_bytes) {
                line.push_str(&format!(" · {}", format_size(size)));
            }
            (line, theme::text::finished(&report.verification))
        }
        JobState::Failed { .. } => ("failed".to_owned(), theme::text::danger),
    }
}

/// A line for remuxkit and one for each library, as `x265  4.3`, with the
/// versions in one column
fn version_lines() -> String {
    let remuxkit = ("remuxkit", env!("CARGO_PKG_VERSION"));
    let versions = || iter::once(&remuxkit).chain(remuxkit_ffmpeg::LIBRARY_VERSIONS);
    let name_width = versions().map(|(name, _)| name.len());
    let name_width = name_width.max().unwrap_or(0);
    let lines = versions().map(|(name, version)| format!("{name:<name_width$}  {version}"));

    lines.collect::<Vec<_>>().join("\n")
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
