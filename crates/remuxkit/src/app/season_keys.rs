//! Tests of the keys of the table of a season, from the window's own stops on

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::operation::{self, Operation, Outcome, focusable};
use iced::advanced::widget::{Id, Tree};
use iced::advanced::{Shell, clipboard, mouse};
use iced::keyboard::key::{self, Named};
use iced::keyboard::{self, Key, Location, Modifiers};
use iced::{Event, Pixels, Rectangle, Renderer, Size};
use remuxkit_core::probe::Track;
use remuxkit_core::spec::TrackRef;
use remuxkit_core::testing::{subtitle, video};

use super::keys::KeyPress;
use super::seasons::{press, row_of, season, send, sound};
use super::{App, Message};
use crate::bulk::{self, RowEdit};
use crate::files::FileId;
use crate::focus::{Area, Focus, Seen};
use crate::theme::{self, Element};
use crate::widgets::stop::{StopKind, StopWalk, stops};

/// The window of an app, laid out without a screen
struct Window {
    app: App,
    tree: Tree,
    renderer: Renderer,
}

impl Window {
    fn new(app: App) -> Window {
        let size = Pixels(theme::text::BODY);
        let renderer = Renderer::Secondary(iced_tiny_skia::Renderer::new(theme::font::UI, size));

        Window {
            tree: Tree::empty(),
            app,
            renderer,
        }
    }

    /// Does `act` with the view as it is drawn now
    fn drawn<T>(
        &mut self,
        act: impl FnOnce(&mut Element<'_, Message>, &mut Tree, Layout<'_>, &Renderer) -> T,
    ) -> T {
        let mut view = self.app.view();
        self.tree.diff(&view);
        let limits = layout::Limits::new(Size::ZERO, Size::new(1100.0, 700.0));
        let node = (view.as_widget_mut()).layout(&mut self.tree, &self.renderer, &limits);

        act(
            &mut view,
            &mut self.tree,
            Layout::new(&node),
            &self.renderer,
        )
    }

    fn operate<T: 'static>(&mut self, mut operation: impl Operation<T>) -> Option<T> {
        self.drawn(|view, tree, layout, renderer| {
            let mut operate = operation::black_box(&mut operation);
            (view.as_widget_mut()).operate(tree, layout, renderer, &mut operate);
        });

        match operation.finish() {
            Outcome::Some(found) => Some(found),
            _ => None,
        }
    }

    fn stops(&mut self) -> StopWalk {
        self.operate(stops()).unwrap()
    }

    /// Presses `key`. The widgets get it first, and then the app
    fn key(&mut self, key: Key, modifiers: Modifiers) {
        let text = match &key {
            Key::Character(typed) => Some(typed.clone()),
            _ => None,
        };
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key.clone(),
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            location: Location::Standard,
            modifiers,
            text,
            repeat: false,
        });
        let (messages, captured) = self.drawn(|view, tree, layout, renderer| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            view.as_widget_mut().update(
                tree,
                &event,
                layout,
                mouse::Cursor::Unavailable,
                renderer,
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(Size::new(1100.0, 700.0)),
            );
            let captured = shell.is_event_captured();

            (messages, captured)
        });
        for message in messages {
            let _ = self.app.update(message);
        }

        let press = KeyPress {
            key: key.clone(),
            modifiers,
            repeat: false,
        };
        let _ = self.app.update(Message::Key(press, captured));
        let is_escape = key.as_ref() == Key::Named(Named::Escape);
        if captured || is_escape || !(modifiers - Modifiers::SHIFT).is_empty() {
            return;
        }

        let before = self.app.focus.at.clone();
        let walk = self.stops();
        let _ = (self.app).update(Message::KeyAmongStops(key, modifiers, walk));
        if self.app.focus.at != before {
            self.follow_focus();
        }
    }

    /// Gives the typing to the field that has the focus, as the app has the
    /// window do
    fn follow_focus(&mut self) {
        let at = self.app.focus.at.clone();
        let walk = self.stops();
        let is_field = |id: &Id| {
            let mut stops = walk.stops.iter();
            stops.any(|stop| stop.id == *id && stop.kind == StopKind::Field)
        };
        match is_field(&at) {
            true => self.operate(focusable::focus::<()>(at)),
            false => self.operate(focusable::unfocus::<()>()),
        };
    }

    fn press(&mut self, key: Named) {
        self.key(Key::Named(key), Modifiers::empty());
    }

    /// The top of the line under the cursor of the table
    fn cursor(&mut self) -> f32 {
        struct Cursor(Option<f32>);

        impl Operation<f32> for Cursor {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<f32>)) {
                operate(self);
            }

            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
                if id == Some(&bulk::CURSOR) {
                    assert_eq!(self.0, None, "one cursor");
                    self.0 = Some(bounds.y);
                }
            }

            fn finish(&self) -> Outcome<f32> {
                self.0.map_or(Outcome::None, Outcome::Some)
            }
        }

        self.operate(Cursor(None)).expect("a cursor")
    }

    /// Where Tab goes from the table before it leaves the workbench
    fn tabs(&mut self) -> Vec<Id> {
        let mut at = Vec::new();
        self.app.focus = Focus::table(Seen::Shown);
        loop {
            self.press(Named::Tab);
            if self.app.focus.area != Area::Workbench || self.app.focus.on_table() {
                return at;
            }
            at.push(self.app.focus.at.clone());
        }
    }
}

/// Three files with a video, two sounds and a subtitle track
fn episodes() -> (Window, Vec<FileId>) {
    let tracks = || -> Vec<Track> {
        vec![
            video(0),
            sound(1, "truehd", "en"),
            sound(2, "ac3", "de"),
            subtitle(3),
        ]
    };
    let (app, ids) = season(&[tracks(), tracks(), tracks()]);

    (Window::new(app), ids)
}

/// The lines of `episodes`: VIDEO and its row, AUDIO and its two, SUBTITLES
/// and its row, TITLE and ATTACHMENTS. No file has chapters
const LINES: usize = 9;

#[test]
fn the_cursor_goes_over_every_heading_and_row_and_stops_at_the_ends() {
    let (mut window, _) = episodes();
    let first = window.cursor();
    window.press(Named::ArrowDown);
    assert_eq!(window.app.focus.seen, Seen::Shown);
    assert_eq!(window.cursor(), first, "the first key only shows it");

    let mut tops = vec![first];
    for _ in 1..LINES {
        window.press(Named::ArrowDown);
        tops.push(window.cursor());
    }
    assert!(tops.is_sorted_by(|above, below| above < below), "{tops:?}");
    window.press(Named::ArrowDown);
    assert_eq!(window.cursor(), tops[LINES - 1]);

    window.press(Named::ArrowUp);
    assert_eq!(window.cursor(), tops[LINES - 2]);
    window.press(Named::Home);
    assert_eq!(window.cursor(), first);
    window.press(Named::End);
    assert_eq!(window.cursor(), tops[LINES - 1]);
    window.press(Named::PageUp);
    assert_eq!(window.cursor(), first, "ten lines are more than there are");
}

#[test]
fn tab_goes_to_the_controls_of_the_line_under_the_cursor_alone() {
    let (mut window, ids) = episodes();
    // a press of the pointer takes the cursor to the row that it opens
    let row = (ids[0], TrackRef::input(1));
    send(&mut window.app, bulk::Message::Unfold(row, true));
    let all = window.stops().stops;
    let on_row = window.tabs();
    let name = bulk::name_field(&row_of(&window.app, ids[0], TrackRef::input(1)));
    assert!(on_row.contains(&name), "{on_row:?}");

    window.app.focus = Focus::table(Seen::Shown);
    window.press(Named::Home);
    let on_video = window.tabs();
    assert!(!on_video.is_empty(), "the goal of its Dolby Vision");
    assert!(on_video.iter().all(|id| !on_row.contains(id)));

    // a press goes to any other control too
    let other = all.iter().find(|stop| stop.id == name).unwrap();
    let _ = window.app.on_press();
    let _ = window.app.on_placed(Some(other.clone()));
    assert_eq!(window.app.focus.at, name);
    window.press(Named::Tab);
    assert_ne!(window.app.focus.area, Area::Workbench);
}

#[test]
fn the_keys_carry_on_from_a_row_that_was_pressed() {
    let (mut window, ids) = episodes();
    window.press(Named::End);
    window.press(Named::End);
    let last = window.cursor();

    let _ = window.app.on_press();
    let edit = RowEdit::Keep(false);
    press(&mut window.app, ids[0], 2, edit);
    let pressed = window.cursor();
    assert!(pressed < last);
    assert_eq!(window.app.focus.seen, Seen::Placed);
    window.press(Named::ArrowDown);
    assert!(window.cursor() > pressed, "at once");
}
