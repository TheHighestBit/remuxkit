// Hide the console window in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

use iced::{Size, window};

use app::App;

const WINDOW_SIZE: Size = Size::new(1240.0, 760.0);

fn main() -> iced::Result {
    iced::application(App::boot, App::update, App::view)
        .title("remuxkit")
        .window(window::Settings {
            size: WINDOW_SIZE,
            min_size: Some(Size::new(900.0, 560.0)),
            ..window::Settings::default()
        })
        .theme(iced::Theme::Light)
        .run()
}
