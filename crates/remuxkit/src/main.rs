// Hide the console window in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;

use iced::{Settings, Size, window};

use app::App;

const WINDOW_SIZE: Size = Size::new(1240.0, 760.0);

fn main() -> iced::Result {
    iced::application(App::boot, App::update, App::view)
        .title("remuxkit")
        .settings(Settings {
            default_text_size: 13.into(),
            ..Settings::default()
        })
        .window(window::Settings {
            size: WINDOW_SIZE,
            min_size: Some(Size::new(900.0, 560.0)),
            ..window::Settings::default()
        })
        .theme(App::theme)
        .run()
}
