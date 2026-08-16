// Hide the console window in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod files;
mod theme;
mod workbench;

use std::borrow::Cow;

use iced::{Settings, Size, window};

use app::App;

const WINDOW_SIZE: Size = Size::new(1440.0, 900.0);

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
            size: WINDOW_SIZE,
            min_size: Some(Size::new(1000.0, 640.0)),
            ..window::Settings::default()
        })
        .theme(App::theme)
        .subscription(App::subscription)
        .run()
}
