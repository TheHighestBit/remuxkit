//! The window as tests press its keys, laid out without a screen

use std::sync::Once;

use iced::advanced::graphics::text::font_system;
use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::operation::{self, Operation, Outcome, focusable};
use iced::advanced::widget::{Id, Tree};
use iced::advanced::{Shell, clipboard, mouse};
use iced::keyboard::key::{self, Named};
use iced::keyboard::{self, Key, Location, Modifiers};
use iced::{Event, Pixels, Rectangle, Renderer, Size};

use super::keys::KeyPress;
use super::{App, Message};
use crate::bulk;
use crate::focus::{Area, Focus, Seen};
use crate::theme::{self, Element};
use crate::widgets::stop::{StopKind, StopWalk, stops};

/// The window of an app, laid out without a screen
pub(super) struct Window {
    pub(super) app: App,
    tree: Tree,
    renderer: Renderer,
}

impl Window {
    pub(super) fn new(app: App) -> Window {
        // looking for each glyph in the fonts of the system takes long
        static FONTS: Once = Once::new();
        FONTS.call_once(|| {
            let mut fonts = font_system().write().unwrap();
            for font in theme::font::FILES {
                fonts.load_font((*font).into());
            }
        });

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

    fn operate<T: 'static>(&mut self, operation: impl Operation<T>) -> Option<T> {
        self.drawn(|view, tree, layout, renderer| walk(view, tree, layout, renderer, operation))
    }

    pub(super) fn stops(&mut self) -> StopWalk {
        self.operate(stops()).unwrap()
    }

    /// Presses `key`. The widgets get it first, and then the app
    pub(super) fn key(&mut self, key: Key, modifiers: Modifiers) {
        let text = match &key {
            Key::Character(typed) => Some(typed.clone()),
            Key::Named(Named::Space) => Some(" ".into()),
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
        let (messages, captured, walk) = self.drawn(|view, tree, layout, renderer| {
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
            let walk = walk(view, tree, layout, renderer, stops());

            (messages, captured, walk.unwrap())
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
        let tabs = key.as_ref() == Key::Named(Named::Tab);
        let _ = (self.app).update(Message::KeyAmongStops(key, modifiers, walk));
        if self.app.focus.at != before {
            self.follow_focus(tabs);
        }
    }

    /// Gives the typing to the field that has the focus, as the app has the
    /// window do. A language box takes it from the key that opens it, and
    /// not where the focus `tabs` to it
    fn follow_focus(&mut self, tabs: bool) {
        let at = self.app.focus.at.clone();
        let walk = self.stops();
        let types = |kind| match kind {
            StopKind::Field => true,
            StopKind::Search => !tabs,
            StopKind::Control | StopKind::Picker | StopKind::Region => false,
        };
        let mut stops = walk.stops.iter();
        let takes_typing = stops.any(|stop| stop.id == at && types(stop.kind));
        match takes_typing {
            true => self.operate(focusable::focus::<()>(at)),
            false => self.operate(focusable::unfocus::<()>()),
        };
    }

    pub(super) fn press(&mut self, key: Named) {
        self.key(Key::Named(key), Modifiers::empty());
    }

    /// The top of the line under the cursor of the table
    pub(super) fn cursor(&mut self) -> f32 {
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
    pub(super) fn tabs(&mut self) -> Vec<Id> {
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

/// Walks `view` with `operation`, and hands on what that finds
fn walk<T: 'static>(
    view: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    mut operation: impl Operation<T>,
) -> Option<T> {
    let view = view.as_widget_mut();
    view.operate(
        tree,
        layout,
        renderer,
        &mut operation::black_box(&mut operation),
    );

    match operation.finish() {
        Outcome::Some(found) => Some(found),
        _ => None,
    }
}
