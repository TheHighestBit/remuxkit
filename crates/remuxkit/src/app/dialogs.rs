use std::path::{Path, PathBuf};

use iced::window::Window;
use remuxkit_core::{probe, spec};
use rfd::FileHandle;

use crate::files;
use crate::workbench::HdrFilePurpose;

/// Whether one dialog of the system takes files and folders. The dialogs of
/// Windows and Linux take either the one or the other
pub(super) const TAKES_BOTH: bool = cfg!(target_os = "macos");

/// Whether the user quits though a job runs or waits, asked in a dialog
/// owned by `parent`. Quitting stops the job and drops the queue
pub(super) fn confirm_quit(parent: &dyn Window) -> impl Future<Output = bool> + Send + use<> {
    let asked = rfd::AsyncMessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Quit remuxkit")
        .set_description("A job is running or queued. Quit anyway?")
        .set_buttons(rfd::MessageButtons::YesNo)
        .set_parent(parent)
        .show();

    async move { asked.await == rfd::MessageDialogResult::Yes }
}

/// Says in a dialog owned by `parent` that `folders` have no `wanted`
pub(super) fn tell_of_nothing(
    parent: &dyn Window,
    folders: &[PathBuf],
    wanted: &str,
) -> impl Future<Output = ()> + Send + use<> {
    let told = rfd::AsyncMessageDialog::new().set_parent(parent);

    tell_in(told, folders, wanted)
}

fn tell_in(
    dialog: rfd::AsyncMessageDialog,
    folders: &[PathBuf],
    wanted: &str,
) -> impl Future<Output = ()> + Send + use<> {
    let place = match folders {
        [folder] => {
            let name = folder.file_name().unwrap_or(folder.as_os_str());
            format!("“{}”", name.to_string_lossy())
        }
        _ => "the picked folders".to_owned(),
    };
    let told = dialog
        .set_title("Nothing to add")
        .set_description(format!("There are no {wanted} in {place}."))
        .show();

    async move {
        told.await;
    }
}

/// The add-files dialog, owned by `parent`. It takes folders too where the
/// system's dialog can
pub(super) fn pick_files(parent: &dyn Window) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title(match TAKES_BOTH {
            true => "Add files or folders",
            false => "Add files",
        })
        .add_filter("Media files", &files::media_extensions())
        .add_filter("Video files", files::VIDEO_EXTENSIONS)
        .add_filter("All files", &["*"])
        .set_parent(parent);

    paths(files_or_folders(picked))
}

/// The dialog of folders whose videos are opened, owned by `parent`
pub(super) fn pick_folders(
    parent: &dyn Window,
) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Add folders")
        .set_parent(parent)
        .pick_folders();

    paths(picked)
}

/// Opens `dialog` for files, and for folders where one dialog takes both
#[cfg(target_os = "macos")]
fn files_or_folders(
    dialog: rfd::AsyncFileDialog,
) -> impl Future<Output = Option<Vec<FileHandle>>> + Send {
    dialog.pick_files_or_folders()
}

#[cfg(not(target_os = "macos"))]
fn files_or_folders(
    dialog: rfd::AsyncFileDialog,
) -> impl Future<Output = Option<Vec<FileHandle>>> + Send {
    dialog.pick_files()
}

/// The dialog of a section's `+` for the file at `input`, owned by `parent`
pub(super) fn pick_extra(
    parent: &dyn Window,
    kind: probe::TrackKind,
    input: PathBuf,
) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let mut label = kind.to_string();
    label[..1].make_ascii_uppercase();
    let picked = rfd::AsyncFileDialog::new()
        .set_title(format!("Add {kind} tracks"))
        .add_filter(format!("{label} files"), &files::extensions(kind))
        .add_filter("All files", &["*"])
        .set_parent(parent);
    let wanted = match kind {
        probe::TrackKind::Video => "other video files",
        probe::TrackKind::Audio => "audio files or other videos",
        probe::TrackKind::Subtitle => "subtitle files or other videos",
    };

    files_in_picked(parent, files_or_folders(picked), wanted, move |folder| {
        files::tracks_in(folder, kind, &input)
    })
}

/// The files among what was `picked`, and those that `held` finds in the
/// folders among it. Where that is none, a dialog owned by `parent` says
/// that the folders have no `wanted`
fn files_in_picked<P, H>(
    parent: &dyn Window,
    picked: P,
    wanted: &'static str,
    held: H,
) -> impl Future<Output = Vec<PathBuf>> + Send + use<P, H>
where
    P: Future<Output = Option<Vec<FileHandle>>> + Send,
    H: Fn(&Path) -> Vec<PathBuf> + Send + 'static,
{
    let told = rfd::AsyncMessageDialog::new().set_parent(parent);

    async move {
        let picked = paths(picked).await;
        let folders = picked.clone();
        let read = move || files::in_place_of_folders(picked, held);
        let found = tokio::task::spawn_blocking(read).await.unwrap_or_default();
        if found.is_empty() && !folders.is_empty() {
            // the folders in a folder are not looked at
            tell_in(told, &folders, &format!("{wanted} directly")).await;
        }

        found
    }
}

/// The dialog of the folder that outputs go to, owned by `parent` and
/// starting from `current`
pub(super) fn pick_folder(
    parent: &dyn Window,
    current: &Path,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Save every remux in")
        .set_directory(current)
        .set_parent(parent)
        .pick_folder();

    async move { picked.await.map(picked_path) }
}

/// The attachments `+` dialog, owned by `parent`
pub(super) fn pick_attachments(
    parent: &dyn Window,
) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let picked = files_or_folders(of_attachments(parent, "Attach files"));

    files_in_picked(parent, picked, "images or fonts", files::attachments_in)
}

/// The dialog of a file to attach to many, owned by `parent`
pub(super) fn pick_attachment(
    parent: &dyn Window,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let picked = of_attachments(parent, "Attach a file to every selected file").pick_file();

    async move { picked.await.map(picked_path) }
}

fn of_attachments(parent: &dyn Window, title: &str) -> rfd::AsyncFileDialog {
    rfd::AsyncFileDialog::new()
        .set_title(title)
        .add_filter("Cover art & fonts", files::ATTACHMENT_EXTENSIONS)
        .add_filter("All files", &["*"])
        .set_parent(parent)
}

/// A video section's file dialog, owned by `parent`
pub(super) fn pick_hdr_file(
    parent: &dyn Window,
    purpose: HdrFilePurpose,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let (title, filter, extension) = match purpose {
        HdrFilePurpose::Rpu => ("Take RPUs from", "RPU files", "bin"),
        HdrFilePurpose::Generate => ("Generate RPUs from", "HDR10+ JSON", "json"),
        HdrFilePurpose::Hdr10Plus => ("Take HDR10+ from", "HDR10+ JSON", "json"),
    };
    let picked = rfd::AsyncFileDialog::new()
        .set_title(title)
        .add_filter(filter, &[extension])
        .add_filter("All files", &["*"])
        .set_parent(parent)
        .pick_file();

    async move { picked.await.map(picked_path) }
}

/// The dialog of the CHAPTERS `+`, owned by `parent`
pub(super) fn pick_chapter_file(
    parent: &dyn Window,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Take chapters from")
        .add_filter("Chapter files", files::CHAPTER_FILE_EXTENSIONS)
        .add_filter("All files", &["*"])
        .set_parent(parent)
        .pick_file();

    async move { picked.await.map(picked_path) }
}

/// The picked files' paths; none when the dialog was cancelled
async fn paths(picked: impl Future<Output = Option<Vec<FileHandle>>>) -> Vec<PathBuf> {
    picked
        .await
        .unwrap_or_default()
        .into_iter()
        .map(picked_path)
        .collect()
}

/// A dialog on Windows gives a path of more than 260 characters behind
/// `\\?\` or under short names
fn picked_path(picked: FileHandle) -> PathBuf {
    files::under_own_names(picked.path().to_owned())
}

/// The save dialog for a job's output path, owned by `parent` and
/// starting from `current`
pub(super) fn pick_output(
    parent: &dyn Window,
    current: &Path,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let dialog = rfd::AsyncFileDialog::new()
        .set_title("Save remux as")
        .add_filter("Matroska / WebM", &["mkv", "mka", "mks", "webm"])
        .add_filter("All files", &["*"])
        .set_parent(parent);

    save_as(dialog, current)
}

/// The save dialog for one extraction's path
pub(super) fn pick_extract(
    parent: &dyn Window,
    current: &Path,
    subject: spec::ExtractRef,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let title = match subject {
        spec::ExtractRef::Track(_) => "Save track as",
        spec::ExtractRef::Attachment(_) => "Save attachment as",
        spec::ExtractRef::Rpu(_) => "Save RPU file as",
        spec::ExtractRef::Hdr10Plus(_) => "Save HDR10+ file as",
        spec::ExtractRef::Chapters => "Save chapters as",
    };
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title(title)
        .set_parent(parent);
    for ext in files::extensions_to_save_as(subject, current) {
        dialog = dialog.add_filter(format!("{} files", ext.to_ascii_uppercase()), &[ext]);
    }

    save_as(dialog.add_filter("All files", &["*"]), current)
}

/// `dialog` opened on `current`'s folder with its name filled in.
/// Returns the picked path, or `None` if the user cancelled.
fn save_as(
    mut dialog: rfd::AsyncFileDialog,
    current: &Path,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    if let Some(dir) = current.parent() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = current.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }

    let picked = dialog.save_file();
    async move { picked.await.map(picked_path) }
}
