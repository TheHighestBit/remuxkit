use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget, mouse, overlay, renderer};
use iced::{Event, Length, Rectangle, Renderer, Size, Vector};

use crate::theme::{Element, Theme};

/// Sends `content` a press and a release of the left button at its middle,
/// as a click there would. A disabled button takes neither
pub(super) fn press_at_middle<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    clipboard: &mut dyn Clipboard,
    shell: &mut Shell<'_, Message>,
    viewport: &Rectangle,
) {
    let cursor = mouse::Cursor::Available(layout.bounds().center());
    // a button that took the press ignores a release in the same shell
    for event in [
        mouse::Event::ButtonPressed(mouse::Button::Left),
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ] {
        let mut messages = Vec::new();
        let mut scratch = Shell::new(&mut messages);
        content.as_widget_mut().update(
            tree,
            &Event::Mouse(event),
            layout,
            cursor,
            renderer,
            clipboard,
            &mut scratch,
            viewport,
        );
        shell.merge(scratch, |message| message);
    }
}

/// `content`, pressed at its middle with the first event after `armed`
/// turns on. The language box opens by this press, since iced cannot focus
/// a combo box by id
pub fn press_when<'a, Message: 'a>(
    armed: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(PressWhen {
        armed,
        content: content.into(),
    })
}

struct PressWhen<'a, Message> {
    armed: bool,
    content: Element<'a, Message>,
}

/// The press was sent since `armed` turned on
#[derive(Debug, Default)]
struct PressSent(bool);

impl<Message> Widget<Message, Theme, Renderer> for PressWhen<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<PressSent>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(PressSent::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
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
        self.content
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
        let Tree {
            state, children, ..
        } = tree;
        let pressed = state.downcast_mut::<PressSent>();
        match (self.armed, pressed.0) {
            (true, false) => {
                pressed.0 = true;
                let child = &mut children[0];
                let content = &mut self.content;
                press_at_middle(content, child, layout, renderer, clipboard, shell, viewport);
            }
            (false, true) => pressed.0 = false,
            (true, true) | (false, false) => {}
        }

        self.content.as_widget_mut().update(
            &mut children[0],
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
        self.content.as_widget().mouse_interaction(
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
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}
