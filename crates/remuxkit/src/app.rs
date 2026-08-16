use std::path::PathBuf;
use std::sync::Arc;

use iced::futures::stream;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, rule, scrollable, space, text};
use iced::window::Window;
use iced::{Event, Fill, FillPortion, Subscription, Task, event, window};
use remuxkit_core::error::Error;
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::tools::Tools;
use tokio::sync::{Semaphore, mpsc};

use crate::files::{self, FileEntry, FileId, Files, Probe, describe};
use crate::theme::{self, Element, Theme};
use crate::workbench;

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
    /// The add-files dialog is showing
    dialog_open: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    ToolsChecked(Result<(), Arc<Error>>),
    AddFiles,
    /// The dialog closed with these paths, or none if the user cancelled
    FilesPicked(Vec<PathBuf>),
    /// One directory's worth of files from a walk
    Found(Vec<PathBuf>),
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
            dialog_open: false,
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
            Message::AddFiles => {
                if self.dialog_open {
                    return Task::none();
                }
                self.dialog_open = true;

                // parented to the window so it is modal and stays on top
                window::latest().then(|id| match id {
                    Some(id) => window::run(id, pick_files)
                        .then(|picked| Task::perform(picked, Message::FilesPicked)),
                    None => Task::done(Message::FilesPicked(Vec::new())),
                })
            }
            Message::FilesPicked(paths) => {
                self.dialog_open = false;
                self.open_all(paths)
            }
            Message::Found(paths) => self.open_files(paths),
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

    /// Open user-given paths: files are opened, directories are walked in
    /// the background and stream back as [`Message::Found`] batches
    fn open_all(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        let (dirs, files): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .map(|p| std::path::absolute(&p).unwrap_or(p))
            .partition(|p| p.is_dir());

        let mut tasks = vec![self.open_files(files)];
        if !dirs.is_empty() {
            tasks.push(walk(dirs));
        }
        Task::batch(tasks)
    }

    fn open_files(&mut self, files: Vec<PathBuf>) -> Task<Message> {
        let mut probes = Vec::new();
        for path in files {
            let (id, needs_probe) = self.files.open(path.clone());
            if self.active.is_none() {
                self.active = Some(id);
            }

            if needs_probe {
                probes.push(self.probe(id, path));
            }
        }

        Task::batch(probes)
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
        .padding([13, 10])
        .style(theme::button::drop_zone(self.drag_over));

        let list = scrollable(column(self.files.iter().map(|f| self.file_row(f))).spacing(4))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill);

        container(column![drop_zone, list, self.tools_footer()].spacing(12))
            .width(FillPortion(RAIL_PORTION))
            .height(Fill)
            .padding([14, 12])
            .style(theme::container::rail)
            .into()
    }

    fn file_row<'a>(&'a self, file: &'a FileEntry) -> Element<'a, Message> {
        let (status, style): (String, fn(&Theme) -> text::Style) = match &file.probe {
            Probe::Pending => ("probing…".to_owned(), theme::text::faint),
            Probe::Ready(info) => (summary(info), theme::text::dim),
            Probe::Failed(e) => (describe(e), theme::text::danger),
        };

        button(
            column![
                text(file.name())
                    .font(theme::font::UI_MEDIUM)
                    .wrapping(Wrapping::WordOrGlyph),
                text(status)
                    .size(theme::text::SMALL)
                    .font(theme::font::MONO)
                    .wrapping(Wrapping::WordOrGlyph)
                    .style(style),
            ]
            .spacing(4),
        )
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

    fn workbench(&self) -> Element<'_, Message> {
        container(workbench::view(self.active_file()))
            .width(FillPortion(WORKBENCH_PORTION))
            .height(Fill)
            .padding([16, 18])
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
}

/// Walk `dirs` on a blocking thread, streaming each directory's videos as
/// they are found. Dropping the stream (e.g. the app exiting) ends the
/// walk at the next directory
fn walk(dirs: Vec<PathBuf>) -> Task<Message> {
    let (tx, rx) = mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        files::find_videos(
            &dirs,
            |batch| tx.blocking_send(batch).is_ok(),
            || tx.is_closed(),
        );
    });

    Task::stream(stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|batch| (batch, rx))
    }))
    .map(Message::Found)
}

/// The add-files dialog, owned by `parent`
fn pick_files(parent: &dyn Window) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Add files")
        .add_filter("Video files", files::VIDEO_EXTENSIONS)
        .add_filter("All files", &["*"])
        .set_parent(parent)
        .pick_files();

    async move {
        picked
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|h| h.path().to_owned())
            .collect()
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
