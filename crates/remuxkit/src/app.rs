use std::path::PathBuf;
use std::sync::Arc;

use iced::futures::stream;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, rule, scrollable, space, text};
use iced::{
    Center, Color, Event, Fill, FillPortion, Font, Subscription, Task, border, event, window,
};
use remuxkit_core::error::Error;
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::tools::Tools;
use tokio::sync::{Semaphore, mpsc};

use crate::files::{self, FileEntry, FileId, Files, Probe};
use crate::theme::{self, Element, Theme};

/// The panes share the width proportionally: 25% / 50% / 25%
const RAIL_PORTION: u16 = 1;
const WORKBENCH_PORTION: u16 = 2;

/// Probes running at once; each one is four child processes and a 4K
/// frame decode, so a dropped season must not start them all together
const PROBE_CONCURRENCY: usize = 4;

#[derive(Debug)]
pub struct App {
    theme: Theme,
    tools: Tools,
    /// `None` until the boot-time check returns
    tools_check: Option<Result<(), Arc<Error>>>,
    probe_limit: Arc<Semaphore>,
    files: Files,
    active: Option<FileId>,
    /// Files are being dragged over the window
    drag_over: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    ToolsChecked(Result<(), Arc<Error>>),
    AddFiles,
    /// Files or directories to open: from the dialog, a directory listing,
    /// or the command line
    Open(Vec<PathBuf>),
    DragOver(bool),
    FileDropped(PathBuf),
    Probed(FileId, Result<MediaInfo, Arc<Error>>),
    Select(FileId),
}

impl App {
    pub fn boot() -> (App, Task<Message>) {
        let tools = Tools::discover();
        let check = {
            let tools = tools.clone();
            Task::perform(async move { tools.verify().await }, |r| {
                Message::ToolsChecked(r.map_err(Arc::new))
            })
        };

        let mut app = App {
            theme: Theme::default(),
            tools,
            tools_check: None,
            probe_limit: Arc::new(Semaphore::new(PROBE_CONCURRENCY)),
            files: Files::default(),
            active: None,
            drag_over: false,
        };

        // files given on the command line ("Open with…")
        let open = app.open_all(std::env::args_os().skip(1).map(PathBuf::from).collect());
        (app, Task::batch([check, open]))
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ToolsChecked(result) => {
                self.tools_check = Some(result);
                Task::none()
            }
            Message::AddFiles => Task::perform(pick_files(), Message::Open),
            Message::Open(paths) => self.open_all(paths),
            Message::DragOver(over) => {
                self.drag_over = over;
                Task::none()
            }
            Message::FileDropped(path) => {
                self.drag_over = false;
                self.open_all(vec![path])
            }
            Message::Probed(id, result) => {
                if let Some(file) = self.files.get_mut(id) {
                    file.probe = match result {
                        Ok(info) => Probe::Ready(info),
                        Err(e) => Probe::Failed(e),
                    };
                }
                Task::none()
            }
            Message::Select(id) => {
                self.active = Some(id);
                Task::none()
            }
        }
    }

    /// Open files and start probing them; directories are walked in the
    /// background and stream back as [`Message::Open`] batches.
    fn open_all(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        let (dirs, files): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| p.is_dir());

        let mut tasks = Vec::new();
        for path in files {
            let (id, is_new) = self.files.open(path.clone());
            if self.active.is_none() {
                self.active = Some(id);
            }

            if is_new {
                tasks.push(self.probe(id, path));
            }
        }

        if !dirs.is_empty() {
            tasks.push(walk(dirs));
        }
        Task::batch(tasks)
    }

    fn probe(&self, id: FileId, path: PathBuf) -> Task<Message> {
        let tools = self.tools.clone();
        let limit = Arc::clone(&self.probe_limit);
        Task::perform(
            async move {
                let _permit = limit.acquire_owned().await.expect("never closed");
                probe::probe_with(&tools, &path).await
            },
            move |r| Message::Probed(id, r.map_err(Arc::new)),
        )
    }

    pub fn subscription(&self) -> Subscription<Message> {
        event::listen_with(|event, _status, _window| match event {
            Event::Window(window::Event::FileHovered(_)) => Some(Message::DragOver(true)),
            Event::Window(window::Event::FilesHoveredLeft) => Some(Message::DragOver(false)),
            Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
            _ => None,
        })
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    fn active_file(&self) -> Option<&FileEntry> {
        self.files.get(self.active?)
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
        let drop_zone = button(
            text("Drop files or folders here, or click to add")
                .width(Fill)
                .center(),
        )
        .on_press(Message::AddFiles)
        .width(Fill)
        .padding([16, 12])
        .style(theme::button::drop_zone(self.drag_over));

        let list = scrollable(column(self.files.iter().map(|f| self.file_row(f))).spacing(6))
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::new()
                    .width(6)
                    .scroller_width(6)
                    .spacing(6),
            ))
            .height(Fill);

        container(column![drop_zone, list, self.tools_footer()].spacing(12))
            .width(FillPortion(RAIL_PORTION))
            .height(Fill)
            .padding([16, 14])
            .style(theme::container::rail)
            .into()
    }

    fn file_row<'a>(&'a self, file: &'a FileEntry) -> Element<'a, Message> {
        let (status, style): (String, fn(&Theme) -> text::Style) = match &file.probe {
            Probe::Pending => ("probing…".to_owned(), theme::text::faint),
            Probe::Ready(info) => (summary(info), theme::text::dim),
            Probe::Failed(e) => (e.to_string(), theme::text::danger),
        };

        button(
            column![
                text(file.name()).wrapping(Wrapping::WordOrGlyph),
                text(status)
                    .size(theme::text::SMALL)
                    .font(Font::MONOSPACE)
                    .style(style),
            ]
            .spacing(3),
        )
        .on_press(Message::Select(file.id))
        .width(Fill)
        .padding([10, 12])
        .style(theme::button::file_row(self.active == Some(file.id)))
        .into()
    }

    fn tools_footer(&self) -> Element<'_, Message> {
        let line = match &self.tools_check {
            None => text("checking tools…").style(theme::text::faint),
            Some(Ok(())) => text("ffprobe · mkvmerge · mediainfo").style(theme::text::faint),
            Some(Err(e)) => text(e.to_string()).style(theme::text::warning),
        };
        line.size(theme::text::SMALL).font(Font::MONOSPACE).into()
    }

    fn workbench(&self) -> Element<'_, Message> {
        let header = match self.active_file() {
            Some(file) => column![text(file.name()).size(theme::text::TITLE)],
            None => column![
                text("No file open").size(theme::text::TITLE),
                text("Drop video files anywhere on the window, or click the card on the left")
                    .style(theme::text::faint),
            ],
        }
        .spacing(6);

        container(column![header, self.palette_preview()].spacing(32))
            .width(FillPortion(WORKBENCH_PORTION))
            .height(Fill)
            .padding([18, 20])
            .into()
    }

    fn job_rail(&self) -> Element<'_, Message> {
        container(space())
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

        row(swatches
            .into_iter()
            .map(|(name, color)| swatch(name, color)))
        .spacing(10)
        .wrap()
        .into()
    }
}

/// Walk `dirs` on a blocking thread, streaming each directory's videos as
/// they are found; the walk stops if the stream is dropped
fn walk(dirs: Vec<PathBuf>) -> Task<Message> {
    let (tx, rx) = mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        files::find_videos(&dirs, |batch| tx.blocking_send(batch).is_ok());
    });

    Task::stream(stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|batch| (batch, rx))
    }))
    .map(Message::Open)
}

async fn pick_files() -> Vec<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title("Add files")
        .add_filter("Video files", files::VIDEO_EXTENSIONS)
        .add_filter("All files", &["*"])
        .pick_files()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|h| h.path().to_owned())
        .collect()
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
            .size(theme::text::SMALL)
            .font(Font::MONOSPACE)
            .style(theme::text::dim),
    ]
    .spacing(4)
    .align_x(Center)
    .into()
}
