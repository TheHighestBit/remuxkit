use std::time::Duration;

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, overlay, renderer};
use iced::time::Instant;
use iced::{Event, Length, Point, Rectangle, Renderer, Size, Vector, window};

use crate::theme::{Element, Theme};

/// How long the pointer rests on the body before the box shows
const DELAY: Duration = Duration::from_millis(200);

/// `body` with `tip` floating under it. `tip` shows while the pointer rests
/// on `body`, and for as long as `pinned` holds. `gap` is between the two.
/// `margin` is how far `tip` draws past its own bounds, for a shadow.
/// Without a `tip` nothing shows
pub fn tip_under<'a, Message: 'a>(
    body: Element<'a, Message>,
    tip: Option<Element<'a, Message>>,
    pinned: bool,
    gap: f32,
    margin: f32,
) -> Element<'a, Message> {
    Element::new(TipUnder {
        body,
        tip,
        holds: |_| true,
        pinned,
        gap,
        margin,
    })
}

/// `body` with `tip` floating under it while the pointer rests on `body`,
/// as [`tip_under`] shows it. `tip` shows only while `holds` is true of the
/// state `body` was last laid out with
pub fn tip_while<'a, Message: 'a>(
    holds: fn(&Tree) -> bool,
    body: Element<'a, Message>,
    tip: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(TipUnder {
        body,
        tip: Some(tip),
        holds,
        pinned: false,
        gap: super::TIP_GAP,
        margin: super::shadow_room(),
    })
}

struct TipUnder<'a, Message> {
    body: Element<'a, Message>,
    tip: Option<Element<'a, Message>>,
    /// Whether the body has something for the tip to say
    holds: fn(&Tree) -> bool,
    pinned: bool,
    gap: f32,
    margin: f32,
}

/// Where the pointer is to the body
#[derive(Debug, Clone, Copy, Default)]
enum Pointer {
    #[default]
    Away,
    Resting {
        since: Instant,
    },
    /// The pointer has rested for [`DELAY`]. The tip shows
    Rested,
}

impl<Message> Widget<Message, Theme, Renderer> for TipUnder<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Pointer>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Pointer::default())
    }

    fn children(&self) -> Vec<Tree> {
        let tip = self.tip.as_ref().map(Tree::new);

        std::iter::once(Tree::new(&self.body)).chain(tip).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        match &self.tip {
            Some(tip) => tree.diff_children(&[self.body.as_widget(), tip.as_widget()]),
            None => tree.diff_children(std::slice::from_ref(&self.body)),
        }
    }

    fn size(&self) -> Size<Length> {
        self.body.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.body.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.body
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
        self.body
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
        let redraw = matches!(event, Event::Window(window::Event::RedrawRequested(_)));
        if redraw || matches!(event, Event::Mouse(_)) {
            let tips = self.tip.is_some() && (self.holds)(&tree.children[0]);
            let over = tips && cursor.is_over(layout.bounds());
            let pointer = tree.state.downcast_mut::<Pointer>();
            let now = Instant::now();
            match (*pointer, over) {
                (Pointer::Away, true) => {
                    *pointer = Pointer::Resting { since: now };
                    shell.request_redraw_at(now + DELAY);
                }
                (Pointer::Resting { since }, true) if since.elapsed() < DELAY => {
                    shell.request_redraw_at(since + DELAY);
                }
                // an overlay is laid out with the layout it shows over
                (Pointer::Resting { .. }, true) => {
                    *pointer = Pointer::Rested;
                    shell.invalidate_layout();
                    shell.request_redraw();
                }
                (Pointer::Resting { .. }, false) => *pointer = Pointer::Away,
                (Pointer::Rested, false) => {
                    *pointer = Pointer::Away;
                    shell.invalidate_layout();
                    if !redraw {
                        shell.request_redraw();
                    }
                }
                (Pointer::Away, false) | (Pointer::Rested, true) => {}
            }
        }

        self.body.as_widget_mut().update(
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
        self.body.as_widget().mouse_interaction(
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
        self.body.as_widget().draw(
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
        let rested = matches!(tree.state.downcast_ref::<Pointer>(), Pointer::Rested);
        let shows = self.pinned || rested;
        let mut trees = tree.children.iter_mut();
        let body = self.body.as_widget_mut().overlay(
            trees.next()?,
            layout,
            renderer,
            viewport,
            translation,
        );
        let tip = match (&mut self.tip, trees.next()) {
            (Some(tip), Some(tree)) if shows => Some(overlay::Element::new(Box::new(Shown {
                tip,
                tree,
                under: layout.bounds() + translation,
                gap: self.gap,
                margin: self.margin,
            }))),
            _ => None,
        };
        if body.is_none() && tip.is_none() {
            return None;
        }

        let shown = body.into_iter().chain(tip).collect();

        Some(overlay::Group::with_children(shown).overlay())
    }
}

/// A tip while it shows, under the bounds `under` of its body
struct Shown<'a, 'b, Message> {
    tip: &'b mut Element<'a, Message>,
    tree: &'b mut Tree,
    under: Rectangle,
    gap: f32,
    margin: f32,
}

impl<Message> overlay::Overlay<Message, Theme, Renderer> for Shown<'_, '_, Message> {
    /// The tip is centred under the body and kept inside the window. It
    /// goes above the body where the window ends too soon below
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let limits = layout::Limits::new(Size::ZERO, bounds);
        let tip = self.tip.as_widget_mut();
        let node = tip.layout(self.tree, renderer, &limits);
        let size = node.size();
        let centred = self.under.x + (self.under.width - size.width) / 2.0;
        let x = centred.min(bounds.width - size.width).max(0.0);
        let below = self.under.y + self.under.height + self.gap;
        let above = self.under.y - self.gap - size.height;
        let y = match below + size.height > bounds.height && above >= 0.0 {
            true => above,
            false => below,
        };

        node.move_to(Point::new(x, y))
    }

    /// The tip has a layer of its own, so nothing under it draws over it
    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        let reach = layout.bounds().expand(self.margin);
        renderer.with_layer(reach, |renderer| {
            let tip = self.tip.as_widget();
            tip.draw(self.tree, renderer, theme, style, layout, cursor, &reach);
        });
    }
}
