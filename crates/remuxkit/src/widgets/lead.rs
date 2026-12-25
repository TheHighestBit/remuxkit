use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, overlay, renderer};
use iced::{Event, Fill, Length, Point, Rectangle, Renderer, Shrink, Size, Vector};

use crate::theme::{self, Element, Theme};

const SPACING: f32 = 7.0;
/// The room the first item keeps from the items that can be left out. A
/// first item that is narrower keeps its own width
const FIRST_LEAST: f32 = 80.0;
/// How far the focus ring of an item reaches out of it
const RING: f32 = theme::FOCUS_RING_GAP + theme::FOCUS_RING_WIDTH;

/// A row filling its cell where the first item gives way to the rest
pub fn lead<'a, Message: 'a>(first: impl Into<Element<'a, Message>>) -> Lead<'a, Message> {
    Lead {
        children: vec![first.into()],
        spare: 0,
    }
}

/// How wide a lead must be to show items of these widths whole
pub fn lead_width(widths: impl IntoIterator<Item = f32>) -> f32 {
    let (sum, count) = (widths.into_iter()).fold((0.0, 0), |(sum, count), w| (sum + w, count + 1));

    sum + SPACING * (count as f32 - 1.0).max(0.0)
}

pub struct Lead<'a, Message> {
    children: Vec<Element<'a, Message>>,
    /// How many of the last children are left out where they do not fit
    spare: usize,
}

impl<'a, Message> Lead<'a, Message> {
    pub fn push(mut self, item: impl Into<Element<'a, Message>>) -> Self {
        self.children.push(item.into());
        self
    }

    pub fn extend(self, items: impl IntoIterator<Item = Element<'a, Message>>) -> Self {
        items.into_iter().fold(self, Self::push)
    }

    /// Ends the row with `items`, as many of them as fit whole beside the
    /// first item. From the first that does not fit, they are left out
    pub fn spare(mut self, items: impl IntoIterator<Item = Element<'a, Message>>) -> Self {
        let before = self.children.len();
        self.children.extend(items);
        self.spare = self.children.len() - before;

        self
    }
}

/// Whether the item laid out at `layout` shows. An item that is left out
/// has no size and none of its children's layouts, so it is given nothing
fn shows(layout: &Layout<'_>) -> bool {
    layout.bounds().size() != Size::ZERO
}

impl<Message> Widget<Message, Theme, Renderer> for Lead<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.children);
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Fill,
            height: Shrink,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        let whole = layout::Limits::new(Size::ZERO, max);
        let count = self.children.len();
        let spare_from = count - self.spare;
        let mut children = self.children.iter_mut().zip(&mut tree.children);
        let first_keeps = match children.next() {
            Some((first, tree)) if self.spare > 0 => {
                let first = first.as_widget_mut().layout(tree, renderer, &whole);
                first.size().width.min(FIRST_LEAST)
            }
            _ => 0.0,
        };

        let mut used = 0.0;
        let mut left_out = false;
        let mut rest = Vec::with_capacity(count);
        for (place, (child, tree)) in (1..).zip(children) {
            let node = child.as_widget_mut().layout(tree, renderer, &whole);
            let width = node.size().width + SPACING;
            left_out |= place >= spare_from && first_keeps + used + width > max.width;
            if left_out {
                rest.push(layout::Node::new(Size::ZERO));
            } else {
                used += width;
                rest.push(node);
            }
        }
        let left = layout::Limits::new(
            Size::ZERO,
            Size::new((max.width - used).max(0.0), max.height),
        );
        let first = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .next()
            .map(|(child, tree)| child.as_widget_mut().layout(tree, renderer, &left));

        let nodes: Vec<layout::Node> = first.into_iter().chain(rest).collect();
        let height = nodes.iter().map(|n| n.size().height).fold(0.0, f32::max);
        let mut x = 0.0;
        let nodes = nodes
            .into_iter()
            .map(|node| {
                let size = node.size();
                let node = node.move_to(Point::new(x, (height - size.height) / 2.0));
                if size != Size::ZERO {
                    x += size.width + SPACING;
                }
                node
            })
            .collect();
        layout::Node::with_children(Size::new(max.width, height), nodes)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((child, tree), layout) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
                .filter(|(_, layout)| shows(layout))
            {
                child
                    .as_widget_mut()
                    .operate(tree, layout, renderer, operation);
            }
        });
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
        for ((child, tree), layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| shows(layout))
        {
            child.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| shows(layout))
            .map(|((child, tree), layout)| {
                child
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
            .max()
            .unwrap_or_default()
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
        // the ring of a focused item goes around it
        let bounds = layout.bounds().expand(RING);
        let Some(viewport) = bounds.intersection(viewport) else {
            return;
        };
        let mut children = self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children());

        renderer.with_layer(viewport, |renderer| {
            // the first is cut at its own box
            if let Some(((first, tree), layout)) = children.next()
                && let Some(clip) = layout.bounds().expand(RING).intersection(&viewport)
            {
                renderer.with_layer(clip, |renderer| {
                    first
                        .as_widget()
                        .draw(tree, renderer, theme, style, layout, cursor, &clip);
                });
            }
            for ((child, tree), layout) in
                children.filter(|(_, layout)| layout.bounds().intersects(&viewport))
            {
                child
                    .as_widget()
                    .draw(tree, renderer, theme, style, layout, cursor, &viewport);
            }
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let overlays: Vec<_> = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| shows(layout))
            .filter_map(|((child, tree), layout)| {
                child
                    .as_widget_mut()
                    .overlay(tree, layout, renderer, viewport, translation)
            })
            .collect();

        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }
}

impl<'a, Message: 'a> From<Lead<'a, Message>> for Element<'a, Message> {
    fn from(lead: Lead<'a, Message>) -> Self {
        Element::new(lead)
    }
}

#[cfg(test)]
mod tests {
    use iced::widget::{container, space};
    use iced::{Font, Pixels};

    use super::*;

    /// An item 20 high that is `width` wide where it has the room
    fn item(width: f32) -> Element<'static, ()> {
        container(space())
            .max_width(width)
            .width(Fill)
            .height(20)
            .into()
    }

    /// How wide each item of `lead` is laid out in a cell `width` wide
    fn widths(mut lead: Lead<'static, ()>, width: f32) -> Vec<f32> {
        let renderer =
            Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::default(), Pixels(14.0)));
        let element: &mut dyn Widget<(), Theme, Renderer> = &mut lead;
        let mut tree = Tree::new(&*element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(width, 40.0));
        let node = element.layout(&mut tree, &renderer, &limits);

        node.children()
            .iter()
            .map(|node| node.size().width)
            .collect()
    }

    #[test]
    fn the_first_item_gives_way_to_an_item_that_always_shows() {
        let row = || lead(item(200.0)).push(item(50.0));

        assert_eq!(widths(row(), 300.0), [200.0, 50.0]);
        assert_eq!(widths(row(), 100.0), [100.0 - 50.0 - SPACING, 50.0]);
    }

    #[test]
    fn a_spare_item_is_left_out_before_the_first_item_is_squeezed_away() {
        let row = || {
            lead(item(200.0))
                .push(item(16.0))
                .spare([item(60.0), item(40.0)])
        };

        assert_eq!(widths(row(), 400.0), [200.0, 16.0, 60.0, 40.0]);
        // the first item keeps `FIRST_LEAST` from both of them
        let [first, pencil, chip, last] = widths(row(), 180.0)[..] else {
            unreachable!()
        };
        assert!(first >= FIRST_LEAST);
        assert_eq!((pencil, chip, last), (16.0, 60.0, 0.0));
        // nothing after the first that does not fit shows, though it would
        let [first, pencil, chip, last] = widths(row(), 150.0)[..] else {
            unreachable!()
        };
        assert!(first >= FIRST_LEAST);
        assert_eq!((pencil, chip, last), (16.0, 0.0, 0.0));
    }

    #[test]
    fn a_first_item_narrower_than_its_least_leaves_the_rest_to_the_spare_items() {
        let row = lead(item(30.0)).spare([item(60.0)]);

        assert_eq!(widths(row, 30.0 + SPACING + 60.0), [30.0, 60.0]);
    }
}
