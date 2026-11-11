use std::hash::{DefaultHasher, Hash, Hasher};

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget, mouse, renderer};
use iced::widget::text::{self, IntoFragment, LineHeight, Wrapping};
use iced::{Event, Font, Length, Pixels, Rectangle, Renderer, Size};

use crate::theme::{Element, Theme};

/// Text the pointer selects. A drag selects a range. A double click
/// selects a word, and a triple click a line. Ctrl+C copies the selection,
/// Cmd+C on macOS. A press elsewhere drops the selection. So does Escape
pub fn selectable<'a>(content: impl IntoFragment<'a>) -> Selectable<'a> {
    let content = content.into_fragment();
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);

    Selectable {
        text: iced_selection::Text::new(content),
        content: hasher.finish(),
    }
}

/// The text [`selectable`] builds. Each method sets what the text
/// widget's method of that name sets
pub struct Selectable<'a> {
    text: iced_selection::Text<'a, Theme, Renderer>,
    /// The hash of the text
    content: u64,
}

impl<'a> Selectable<'a> {
    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.text = self.text.size(size);
        self
    }

    pub fn font(mut self, font: impl Into<Font>) -> Self {
        self.text = self.text.font(font);
        self
    }

    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.text = self.text.width(width);
        self
    }

    pub fn line_height(mut self, line_height: impl Into<LineHeight>) -> Self {
        self.text = self.text.line_height(line_height);
        self
    }

    pub fn wrapping(mut self, wrapping: Wrapping) -> Self {
        self.text = self.text.wrapping(wrapping);
        self
    }

    /// Takes a look from `theme::text`, as the text widget does
    pub fn style(mut self, style: impl Fn(&Theme) -> text::Style + 'a) -> Self {
        self.text = self.text.class(Box::new(style) as text::StyleFn<'a, Theme>);
        self
    }
}

impl<'a, Message: 'a> From<Selectable<'a>> for Element<'a, Message> {
    fn from(selectable: Selectable<'a>) -> Self {
        Element::new(UnselectedOnNewText {
            text: selectable.text.into(),
            content: selectable.content,
        })
    }
}

/// `text`, which loses its selection when its text changes. The text
/// widget keeps a selection as lines and places in them. A new text may
/// have fewer lines, and the widget's keys then panic
struct UnselectedOnNewText<'a, Message> {
    text: Element<'a, Message>,
    /// The hash of the text
    content: u64,
}

/// The hash of the text the selection was made in
struct SelectedIn(u64);

impl<Message> Widget<Message, Theme, Renderer> for UnselectedOnNewText<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SelectedIn>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(SelectedIn(self.content))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.text)]
    }

    fn diff(&self, tree: &mut Tree) {
        let selected_in = tree.state.downcast_mut::<SelectedIn>();
        if selected_in.0 == self.content {
            tree.diff_children(std::slice::from_ref(&self.text));
            return;
        }

        selected_in.0 = self.content;
        tree.children = self.children();
    }

    fn size(&self) -> Size<Length> {
        self.text.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.text.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.text
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.text
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.text.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.text.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.text.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
}

#[cfg(test)]
mod tests {
    use iced::advanced::clipboard::Kind;
    use iced::keyboard::{self, Key, Location, Modifiers, key};
    use iced::{Point, Vector};

    use super::*;

    /// What the text wrote to the clipboard
    #[derive(Default)]
    struct Copied(Vec<String>);

    impl Clipboard for Copied {
        fn read(&self, _kind: Kind) -> Option<String> {
            None
        }

        fn write(&mut self, _kind: Kind, contents: String) {
            self.0.push(contents);
        }
    }

    /// A selectable text laid out on its own, which takes events as the
    /// window would hand them to it
    struct Lone {
        element: Element<'static, ()>,
        tree: Tree,
        node: layout::Node,
        renderer: Renderer,
        copied: Copied,
    }

    impl Lone {
        fn new(content: &'static str) -> Lone {
            let mut element: Element<'static, ()> = selectable(content).into();
            let renderer =
                Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::default(), Pixels(14.0)));
            let mut tree = Tree::new(&element);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &Lone::limits());

            Lone {
                element,
                tree,
                node,
                renderer,
                copied: Copied::default(),
            }
        }

        fn limits() -> layout::Limits {
            layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0))
        }

        /// Builds the text again with `content`, as the window does after
        /// a message
        fn rebuild(&mut self, content: &'static str) {
            self.element = selectable(content).into();
            self.element.as_widget().diff(&mut self.tree);
            self.node = self.element.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &Lone::limits(),
            );
        }

        fn send(&mut self, event: Event, cursor: mouse::Cursor) {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 100.0));
            self.element.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                cursor,
                &self.renderer,
                &mut self.copied,
                &mut shell,
                &viewport,
            );
        }

        /// Drags the pointer from the text's left end to its right end
        fn drag_across(&mut self) {
            let bounds = self.node.bounds();
            let middle = Vector::new(0.0, bounds.height / 2.0);
            let from = Point::new(bounds.x, bounds.y) + middle;
            let to = Point::new(bounds.x + bounds.width, bounds.y) + middle;
            let left = mouse::Button::Left;
            self.send(
                Event::Mouse(mouse::Event::ButtonPressed(left)),
                mouse::Cursor::Available(from),
            );
            self.send(
                Event::Mouse(mouse::Event::CursorMoved { position: to }),
                mouse::Cursor::Available(to),
            );
            self.send(
                Event::Mouse(mouse::Event::ButtonReleased(left)),
                mouse::Cursor::Available(to),
            );
        }

        /// Presses Ctrl+C, or Cmd+C on macOS. Gives what the text copied
        fn copy(&mut self) -> Vec<String> {
            let held = keyboard::Event::ModifiersChanged(Modifiers::COMMAND);
            self.send(Event::Keyboard(held), mouse::Cursor::Unavailable);
            let c = Key::Character("c".into());
            let pressed = keyboard::Event::KeyPressed {
                key: c.clone(),
                modified_key: c,
                physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                location: Location::Standard,
                modifiers: Modifiers::COMMAND,
                text: None,
                repeat: false,
            };
            self.send(Event::Keyboard(pressed), mouse::Cursor::Unavailable);

            std::mem::take(&mut self.copied.0)
        }
    }

    #[test]
    fn a_drag_selects_what_the_copy_key_copies() {
        let mut text = Lone::new("one two");
        assert!(text.copy().is_empty(), "nothing is selected");

        text.drag_across();
        assert_eq!(text.copy(), ["one two"]);

        // a press elsewhere drops the selection
        let elsewhere = mouse::Cursor::Available(Point::new(300.0, 90.0));
        let pressed = mouse::Event::ButtonPressed(mouse::Button::Left);
        text.send(Event::Mouse(pressed), elsewhere);
        assert!(text.copy().is_empty());
    }

    #[test]
    fn a_new_text_starts_without_the_selection() {
        let mut text = Lone::new("one two");
        text.drag_across();

        text.rebuild("one two");
        assert_eq!(text.copy(), ["one two"], "the same text keeps it");

        text.rebuild("three");
        assert!(text.copy().is_empty());
    }
}
