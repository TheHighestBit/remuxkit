// Hide the console window in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod bouncer;
mod files;
mod jobs;
mod sortable;
mod theme;
mod widgets;
mod workbench;

use std::borrow::Cow;

use iced::{Settings, window};

use app::App;

fn main() -> iced::Result {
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
            ..window::Settings::default()
        })
        .theme(App::theme)
        .subscription(App::subscription)
        .run()
}
