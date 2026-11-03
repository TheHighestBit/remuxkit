use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, overlay, renderer};
use iced::{Event, Fill, Length, Point, Rectangle, Renderer, Shrink, Size, Vector};

use crate::theme::{Element, Theme};

const SPACING: f32 = 7.0;

/// A row filling its cell where the first item gives way to the rest
pub fn lead<'a, Message: 'a>(first: impl Into<Element<'a, Message>>) -> Lead<'a, Message> {
    Lead {
        children: vec![first.into()],
    }
}

/// How wide a lead must be to show items of these widths whole
pub fn lead_width(widths: impl IntoIterator<Item = f32>) -> f32 {
    let (sum, count) = (widths.into_iter()).fold((0.0, 0), |(sum, count), w| (sum + w, count + 1));

    sum + SPACING * (count as f32 - 1.0).max(0.0)
}

pub struct Lead<'a, Message> {
    children: Vec<Element<'a, Message>>,
}

impl<'a, Message> Lead<'a, Message> {
    pub fn push(mut self, item: impl Into<Element<'a, Message>>) -> Self {
        self.children.push(item.into());
        self
    }

    pub fn extend(self, items: impl IntoIterator<Item = Element<'a, Message>>) -> Self {
        items.into_iter().fold(self, Self::push)
    }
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
        let mut used = 0.0;
        let mut rest = Vec::with_capacity(self.children.len());
        for (child, tree) in self.children.iter_mut().zip(&mut tree.children).skip(1) {
            let limits = layout::Limits::new(Size::ZERO, max);
            let node = child.as_widget_mut().layout(tree, renderer, &limits);
            used += node.size().width + SPACING;
            rest.push(node);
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
                x += size.width + SPACING;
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
        let bounds = layout.bounds();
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
                && let Some(clip) = layout.bounds().intersection(&viewport)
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
        overlay::from_children(
            &mut self.children,
            tree,
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message: 'a> From<Lead<'a, Message>> for Element<'a, Message> {
    fn from(lead: Lead<'a, Message>) -> Self {
        Element::new(lead)
    }
}
