// Hide the console window in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod bulk;
mod covers;
mod files;
mod focus;
mod jobs;
mod keybinds;
mod licences;
#[cfg(target_os = "macos")]
mod macos_quit;
mod parameter_editor;
mod saved_sets;
mod theme;
mod track_details;
mod user_store;
mod widgets;
#[cfg(windows)]
mod windows_drop;
mod workbench;

use std::borrow::Cow;

use iced::{Settings, window};

use app::App;

fn main() -> iced::Result {
    // A tool or a measuring child runs before iced starts and before
    // `App::boot` opens the arguments as files
    remuxkit_ffmpeg::run_tool_if_selected();
    remuxkit_core::measure_child::run_if_selected();

    iced::application(App::boot, App::update, App::view)
        .title("remuxkit")
        .settings(Settings {
            fonts: theme::font::FILES
                .iter()
                .map(|f| Cow::Borrowed(*f))
                .collect(),
            default_font: theme::font::UI,
            default_text_size: theme::text::BODY.into(),
            ..Settings::default()
        })
        .window(window::Settings {
            size: app::WINDOW_SIZE,
            min_size: Some(app::MIN_WINDOW_SIZE),
            // need to clean up any running jobs before we exit
            exit_on_close_request: false,
            icon: Some(icon()),
            // Wayland has no window icons. The compositor takes the icon of
            // the desktop entry named after this id
            #[cfg(target_os = "linux")]
            platform_specific: window::settings::PlatformSpecific {
                application_id: "remuxkit".to_owned(),
                ..Default::default()
            },
            ..window::Settings::default()
        })
        .theme(App::theme)
        .subscription(App::subscription)
        .run()
}

/// The icon of the title bar, the taskbar button and the task switcher.
fn icon() -> window::Icon {
    let rgba = include_bytes!("../assets/remuxkit-256.rgba");

    window::icon::from_rgba(rgba.to_vec(), 256, 256).expect("the icon is 256×256 RGBA")
}
