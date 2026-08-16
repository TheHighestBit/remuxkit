use iced::widget::{column, container, row, rule, space, text};
use iced::{Center, Color, Fill, FillPortion, Font, Task, border};

use crate::theme::{self, Element, Theme};

/// The panes share the width proportionally: 25% / 50% / 25%
const RAIL_PORTION: u16 = 1;
const WORKBENCH_PORTION: u16 = 2;

#[derive(Debug, Default)]
pub struct App {
    theme: Theme,
}

#[derive(Debug, Clone)]
pub enum Message {}

impl App {
    pub fn boot() -> (App, Task<Message>) {
        (App::default(), Task::none())
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {}
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    pub fn view(&self) -> Element<'_, Message> {
        row![
            self.files_rail(),
            rule::vertical(1),
            self.workbench(),
            rule::vertical(1),
            self.job_rail(),
        ]
        .height(Fill)
        .into()
    }

    fn files_rail(&self) -> Element<'_, Message> {
        container(column![section_header("Files")])
            .width(FillPortion(RAIL_PORTION))
            .height(Fill)
            .padding([14, 12])
            .style(theme::container::rail)
            .into()
    }

    fn workbench(&self) -> Element<'_, Message> {
        let empty = column![
            text("No file open").size(18),
            text("Drop a video file on the window, or add one from the Files rail")
                .style(theme::text::faint),
        ]
        .spacing(6);

        container(column![empty, self.palette_preview()].spacing(32))
            .width(FillPortion(WORKBENCH_PORTION))
            .height(Fill)
            .padding([16, 18])
            .into()
    }

    fn job_rail(&self) -> Element<'_, Message> {
        container(column![section_header("Output")])
            .width(FillPortion(RAIL_PORTION))
            .height(Fill)
            .padding([16, 14])
            .style(theme::container::rail)
            .into()
    }

    /// Temporary: the palette laid out in the empty workbench while the
    /// theme settles. Goes away with the first real centre-pane content.
    fn palette_preview(&self) -> Element<'_, Message> {
        let t = &self.theme;
        let swatches = [
            ("bg", t.bg),
            ("rail", t.bg_rail),
            ("surface", t.surface),
            ("raised", t.surface_raised),
            ("border", t.border),
            ("text", t.text),
            ("dim", t.text_dim),
            ("faint", t.text_faint),
            ("accent", t.accent),
            ("alt", t.accent_alt),
            ("running", t.running),
            ("success", t.success),
            ("warning", t.warning),
            ("danger", t.danger),
        ];

        column![
            section_header("Palette"),
            row(swatches
                .into_iter()
                .map(|(name, color)| swatch(name, color)))
            .spacing(10)
            .wrap(),
        ]
        .spacing(10)
        .into()
    }
}

fn section_header<'a>(label: &'a str) -> Element<'a, Message> {
    text(label).size(11).style(theme::text::dim).into()
}

fn swatch<'a>(name: &'static str, color: Color) -> Element<'a, Message> {
    column![
        container(space())
            .width(40)
            .height(24)
            .style(move |t: &Theme| {
                container::Style::default()
                    .background(color)
                    .border(border::rounded(3).color(t.border).width(1))
            }),
        text(name)
            .size(10)
            .font(Font::MONOSPACE)
            .style(theme::text::dim),
    ]
    .spacing(4)
    .align_x(Center)
    .into()
}
