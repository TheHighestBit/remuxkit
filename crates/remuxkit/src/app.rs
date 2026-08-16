use iced::widget::{column, container, row, rule, text};
use iced::{Element, Fill, FillPortion, Task};

/// The panes share the width proportionally: 25% / 50% / 25%
const RAIL_PORTION: u16 = 1;
const WORKBENCH_PORTION: u16 = 2;

#[derive(Debug, Default)]
pub struct App {}

#[derive(Debug, Clone)]
pub enum Message {}

impl App {
    pub fn boot() -> (App, Task<Message>) {
        (App::default(), Task::none())
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {}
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

    /// Left rail: the open files and presets
    fn files_rail(&self) -> Element<'_, Message> {
        container(column![text("Files")])
            .width(FillPortion(RAIL_PORTION))
            .height(Fill)
            .padding([14, 12])
            .into()
    }

    /// Centre pane: the active file and the work being done to it
    fn workbench(&self) -> Element<'_, Message> {
        container(column![text("No file open")])
            .width(FillPortion(WORKBENCH_PORTION))
            .height(Fill)
            .padding([16, 18])
            .into()
    }

    /// Right rail: output settings, pending changes, and the running job
    fn job_rail(&self) -> Element<'_, Message> {
        container(column![text("Output")])
            .width(FillPortion(RAIL_PORTION))
            .height(Fill)
            .padding([16, 14])
            .into()
    }
}
