use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::Tree;
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, renderer};
use iced::{Border, Color, Event, Length, Rectangle, Renderer, Size, border};

use crate::theme::{Element, Theme};

/// The padlock, in pixels
const LOCK: f32 = 112.0;
/// How much of the pane's own colour lies over it
const TINT: f32 = 0.55;

/// Laid over a locked pane: dims everything under it, draws a padlock at
/// its centre and swallows presses, so nothing beneath takes input. The
/// wheel still reaches `on_scroll`, so the rows can be read
pub fn veil<'a, Message: 'a>(on_scroll: impl Fn(f32) -> Message + 'a) -> Element<'a, Message> {
    Element::new(Veil {
        on_scroll: Box::new(on_scroll),
    })
}

struct Veil<'a, Message> {
    /// The offset a wheel turn asks for
    on_scroll: Box<dyn Fn(f32) -> Message + 'a>,
}

impl<Message> Widget<Message, Theme, Renderer> for Veil<'_, Message> {
    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Fill,
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.resolve(Length::Fill, Length::Fill, Size::ZERO))
    }

    fn update(
        &mut self,
        _tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if !cursor.is_over(layout.bounds()) {
            return;
        }

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::ButtonReleased(_)) => {
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let dy = match *delta {
                    mouse::ScrollDelta::Lines { y, .. } => -y * 60.0,
                    mouse::ScrollDelta::Pixels { y, .. } => -y,
                };
                shell.publish((self.on_scroll)(dy));
                shell.capture_event();
            }
            _ => {}
        }
    }

    /// Reported so the stack keeps the cursor from the layers beneath: no
    /// hover, no text cursor over the inputs
    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Idle
        } else {
            mouse::Interaction::None
        }
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                ..renderer::Quad::default()
            },
            theme.bg.scale_alpha(TINT),
        );

        padlock(
            renderer,
            theme,
            Rectangle {
                x: bounds.center_x() - LOCK / 2.0,
                y: bounds.center_y() - LOCK / 2.0,
                width: LOCK,
                height: LOCK,
            },
        );
    }
}

/// Draws a padlock icon
fn padlock(renderer: &mut Renderer, theme: &Theme, bounds: Rectangle) {
    let s = bounds.width;
    // a box in fractions of the lock's size
    let at = |x: f32, y: f32, w: f32, h: f32| Rectangle {
        x: bounds.x + x * s,
        y: bounds.y + y * s,
        width: w * s,
        height: h * s,
    };
    let quad = |renderer: &mut Renderer, bounds: Rectangle, border: Border, fill: Color| {
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border,
                ..renderer::Quad::default()
            },
            fill,
        );
    };

    let ink = theme.text_faint;
    quad(
        renderer,
        at(0.25, 0.06, 0.5, 0.56),
        border::rounded(border::top(0.25 * s))
            .width(0.09 * s)
            .color(ink),
        Color::TRANSPARENT,
    );
    quad(
        renderer,
        at(0.1, 0.44, 0.8, 0.5),
        border::rounded(0.08 * s),
        ink,
    );
    quad(
        renderer,
        at(0.43, 0.56, 0.14, 0.14),
        border::rounded(0.07 * s),
        theme.bg,
    );
    quad(
        renderer,
        at(0.465, 0.66, 0.07, 0.16),
        border::rounded(0.02 * s),
        theme.bg,
    );
}
