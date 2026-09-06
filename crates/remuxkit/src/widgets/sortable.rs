use iced::advanced::layout::{self, Layout};
use iced::advanced::text::{self, LineHeight, Renderer as _, Shaping, Text, Wrapping};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, overlay, renderer};
use iced::alignment;
use iced::keyboard::{self, key};
use iced::time::Instant;
use iced::{
    Alignment, Border, Color, Event, Length, Pixels, Point, Rectangle, Renderer, Shadow, Size,
    Vector, border, padding, window,
};

use crate::theme::{self, Element, Theme};

/// A column whose rows can be dragged into a new order by the grip drawn in
/// front of each. Rows are keyed so their widget state follows them
pub fn sortable<'a, K, Message>(
    rows: impl IntoIterator<Item = (K, Element<'a, Message>)>,
    on_reorder: impl Fn(K, usize) -> Message + 'a,
) -> Sortable<'a, K, Message> {
    let (keys, children) = rows.into_iter().unzip();
    Sortable {
        keys,
        children,
        spacing: 0.0,
        handle: 18.0,
        on_reorder: Box::new(on_reorder),
        on_scroll: None,
    }
}

/// Within this many pixels of the visible edge a drag scrolls the list
const EDGE: f32 = 40.0;
/// Pixels per second right at the edge; it eases in from zero at `EDGE`
const SCROLL_SPEED: f32 = 900.0;
/// The grip glyph's em; its ink is about half that wide
const GRIP_SIZE: f32 = 24.0;

pub struct Sortable<'a, K, Message> {
    keys: Vec<K>,
    children: Vec<Element<'a, Message>>,
    spacing: f32,
    /// The width of the grab zone in front of every row
    handle: f32,
    /// A row's key and the index it was dropped at
    on_reorder: Box<dyn Fn(K, usize) -> Message + 'a>,
    /// How far the enclosing scrollable should scroll to follow a drag
    on_scroll: Option<Box<dyn Fn(f32) -> Message + 'a>>,
}

impl<'a, K, Message> Sortable<'a, K, Message> {
    pub fn spacing(mut self, spacing: impl Into<Pixels>) -> Self {
        self.spacing = spacing.into().0;
        self
    }

    pub fn handle(mut self, width: impl Into<Pixels>) -> Self {
        self.handle = width.into().0;
        self
    }

    /// Lets a drag near the top or bottom of the visible area scroll the list
    pub fn on_scroll(mut self, on_scroll: impl Fn(f32) -> Message + 'a) -> Self {
        self.on_scroll = Some(Box::new(on_scroll));
        self
    }

    /// The row whose grab zone is under `position`
    fn handle_at(&self, layout: Layout<'_>, position: Point) -> Option<usize> {
        let x = layout.bounds().x;
        layout.children().position(|row| {
            let row = row.bounds();
            Rectangle {
                x,
                width: self.handle,
                ..row
            }
            .contains(position)
        })
    }

    fn interaction(
        &self,
        state: &State<K>,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) -> Option<mouse::Interaction> {
        if state.drag.is_some() {
            Some(mouse::Interaction::Grabbing)
        } else {
            cursor
                .position()
                .and_then(|p| self.handle_at(layout, p))
                .map(|_| mouse::Interaction::Grab)
        }
    }

    /// The grip, centred on the row's head
    fn draw_handle(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        x: f32,
        row: Layout<'_>,
        status: Status,
    ) {
        let style = theme::sortable::style(theme, status);
        let head = head(row);
        let zone = Rectangle {
            x,
            y: head.y,
            width: self.handle,
            height: head.height,
        };
        renderer.fill_text(
            Text {
                content: theme::icon::GRIP.to_string(),
                bounds: zone.size(),
                size: GRIP_SIZE.into(),
                line_height: LineHeight::default(),
                font: theme::font::ICON,
                align_x: text::Alignment::Center,
                align_y: alignment::Vertical::Center,
                shaping: Shaping::Basic,
                wrapping: Wrapping::None,
            },
            zone.center(),
            style.handle,
            zone,
        );
    }
}

/// A row's first block
fn head(row: Layout<'_>) -> Rectangle {
    row.children().next().map_or(row.bounds(), |l| l.bounds())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Idle,
    /// The pointer is over the grip
    Hovered,
    /// The row is in flight
    Dragging,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    pub handle: Color,
    /// Around the row in flight
    pub shadow: Shadow,
    /// Over the row in flight
    pub border: Border,
}

#[derive(Debug)]
struct State<K> {
    keys: Vec<K>,
    drag: Option<Drag>,
    last_interaction: Option<mouse::Interaction>,
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    /// The row being carried, by position in the list
    index: usize,
    origin: Point,
    cursor: Point,
    /// Where it lands if released now
    target: usize,
    /// The last frame that scrolled the list, while the pointer is at an edge
    scrolled: Option<Instant>,
}

/// The index the carried row lands on: past every other row it covers by
/// more than half. The leading edge does the crossing, not the middle: at
/// the list's ends the middles of two rows can only meet, never pass
fn target(rows: &[Rectangle], index: usize, dy: f32) -> usize {
    let top = rows[index].y + dy;
    let bottom = top + rows[index].height;
    rows.iter()
        .enumerate()
        .filter(|(i, r)| match i.cmp(&index) {
            std::cmp::Ordering::Less => r.center_y() <= top,
            std::cmp::Ordering::Equal => false,
            std::cmp::Ordering::Greater => r.center_y() < bottom,
        })
        .count()
}

/// The carried row stays inside the list
fn clamp_dy(list: Rectangle, row: Rectangle, dy: f32) -> f32 {
    let min = list.y - row.y;
    let max = (list.y + list.height) - (row.y + row.height);
    dy.clamp(min.min(0.0), max.max(0.0))
}

/// How fast to scroll for a pointer at `y` while the list spans `list` and
/// the visible part is `viewport`, in pixels per second; positive is down.
/// Nothing when the list is already fully in view on that side
fn scroll_speed(y: f32, list: Rectangle, viewport: Rectangle) -> f32 {
    let top = viewport.y;
    let bottom = viewport.y + viewport.height;
    let ease = |depth: f32| (depth / EDGE).clamp(0.0, 1.0) * SCROLL_SPEED;

    if y < top + EDGE && list.y < top {
        -ease(top + EDGE - y)
    } else if y > bottom - EDGE && list.y + list.height > bottom {
        ease(y - (bottom - EDGE))
    } else {
        0.0
    }
}

/// How far row `i` steps aside while row `index` heads for `target`
fn shift(i: usize, index: usize, target: usize, by: f32) -> f32 {
    if index < i && i <= target {
        -by
    } else if target <= i && i < index {
        by
    } else {
        0.0
    }
}

impl<K, Message> Widget<Message, Theme, Renderer> for Sortable<'_, K, Message>
where
    K: Copy + PartialEq + 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<K>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State {
            keys: self.keys.clone(),
            drag: None,
            last_interaction: None,
        })
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        let Tree {
            state, children, ..
        } = tree;
        let state = state.downcast_mut::<State<K>>();

        tree::diff_children_custom_with_search(
            children,
            &self.children,
            |tree, child| child.as_widget().diff(tree),
            |index| {
                self.keys.get(index).or_else(|| self.keys.last()).copied()
                    != Some(state.keys[index])
            },
            |child| Tree::new(child.as_widget()),
        );

        // a drag indexes the rows it started with
        if state.keys != self.keys {
            state.keys.clone_from(&self.keys);
            state.drag = None;
        }
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Shrink,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::flex::resolve(
            layout::flex::Axis::Vertical,
            renderer,
            limits,
            Length::Fill,
            Length::Shrink,
            padding::left(self.handle),
            self.spacing,
            Alignment::Start,
            &mut self.children,
            &mut tree.children,
        )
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
            self.children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
                .for_each(|((child, state), layout)| {
                    child
                        .as_widget_mut()
                        .operate(state, layout, renderer, operation);
                });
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
        let Tree {
            state, children, ..
        } = tree;
        let state = state.downcast_mut::<State<K>>();

        // rows see no pointer while one of them is in flight
        let child_cursor = if state.drag.is_some() {
            mouse::Cursor::Unavailable
        } else {
            cursor
        };
        for ((child, tree), layout) in self
            .children
            .iter_mut()
            .zip(children.iter_mut())
            .zip(layout.children())
        {
            child.as_widget_mut().update(
                tree,
                event,
                layout,
                child_cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }

        // the pointer may have moved, or the list scrolled under it
        if let Some(drag) = &mut state.drag
            && let Some(position) = cursor.land().position()
            && position != drag.cursor
        {
            let rows: Vec<Rectangle> = layout.children().map(|l| l.bounds()).collect();
            let dy = clamp_dy(
                layout.bounds(),
                rows[drag.index],
                position.y - drag.origin.y,
            );
            drag.cursor = position;
            drag.target = target(&rows, drag.index, dy);
            shell.request_redraw();
        }

        if !shell.is_event_captured() {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    if state.drag.is_none() =>
                {
                    if let Some(position) = cursor.position()
                        && let Some(index) = self.handle_at(layout, position)
                    {
                        state.drag = Some(Drag {
                            index,
                            origin: position,
                            cursor: position,
                            target: index,
                            scrolled: None,
                        });
                        shell.capture_event();
                        shell.request_redraw();
                    }
                }
                Event::Window(window::Event::RedrawRequested(now)) => {
                    if let Some(drag) = &mut state.drag
                        && let Some(on_scroll) = &self.on_scroll
                    {
                        let speed = scroll_speed(drag.cursor.y, layout.bounds(), *viewport);
                        if speed == 0.0 {
                            drag.scrolled = None;
                        } else {
                            // the first frame at the edge only starts the clock
                            if let Some(last) = drag.scrolled {
                                let dt = (*now - last).as_secs_f32().min(0.05);
                                shell.publish(on_scroll(speed * dt));
                            }

                            drag.scrolled = Some(*now);
                            shell.request_redraw();
                        }
                    }
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    if let Some(drag) = state.drag.take() {
                        if drag.target != drag.index {
                            shell.publish((self.on_reorder)(self.keys[drag.index], drag.target));
                        }
                        shell.capture_event();
                        shell.request_redraw();
                    }
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key::Named::Escape),
                    ..
                }) if state.drag.is_some() => {
                    state.drag = None;
                    shell.capture_event();
                    shell.request_redraw();
                }
                _ => {}
            }
        }

        // the pointer shape follows the grip without waiting for a redraw
        // something else asked for
        if shell.redraw_request() != window::RedrawRequest::NextFrame {
            let interaction = self.interaction(state, layout, cursor);
            if let Event::Window(window::Event::RedrawRequested(_)) = event {
                state.last_interaction = interaction;
            } else if state.last_interaction != interaction {
                shell.request_redraw();
            }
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
        let state = tree.state.downcast_ref::<State<K>>();
        if let Some(interaction) = self.interaction(state, layout, cursor) {
            return interaction;
        }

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
        let state = tree.state.downcast_ref::<State<K>>();
        let list = layout.bounds();
        let rows: Vec<Rectangle> = layout.children().map(|l| l.bounds()).collect();
        let drag = state.drag.map(|d| {
            let dy = clamp_dy(list, rows[d.index], d.cursor.y - d.origin.y);
            (d, dy)
        });
        let child_cursor = if drag.is_some() {
            mouse::Cursor::Unavailable
        } else {
            cursor
        };
        let hovered = drag
            .is_none()
            .then(|| cursor.position().and_then(|p| self.handle_at(layout, p)))
            .flatten();

        for (i, ((child, tree), child_layout)) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .enumerate()
        {
            if drag.is_some_and(|(d, _)| d.index == i) {
                continue;
            }
            let offset = drag.map_or(0.0, |(d, _)| {
                shift(i, d.index, d.target, rows[d.index].height + self.spacing)
            });
            let status = if hovered == Some(i) {
                Status::Hovered
            } else {
                Status::Idle
            };
            // a translated child must see the viewport in its own frame, or
            // it culls itself as off-screen
            let seen = Rectangle {
                y: viewport.y - offset,
                ..*viewport
            };
            let paint = |renderer: &mut Renderer| {
                child.as_widget().draw(
                    tree,
                    renderer,
                    theme,
                    style,
                    child_layout,
                    child_cursor,
                    &seen,
                );
                self.draw_handle(renderer, theme, list.x, child_layout, status);
            };
            if offset != 0.0 {
                renderer.with_translation(Vector::new(0.0, offset), paint);
            } else {
                paint(renderer);
            }
        }

        // the carried row last, above the rest, where the pointer took it
        if let Some((d, dy)) = drag
            && let Some(((child, tree), child_layout)) = self
                .children
                .iter()
                .zip(&tree.children)
                .zip(layout.children())
                .nth(d.index)
        {
            let bounds = rows[d.index];
            renderer.with_layer(*viewport, |renderer| {
                renderer.with_translation(Vector::new(0.0, dy), |renderer| {
                    let lifted = theme::sortable::style(theme, Status::Dragging);
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds,
                            border: border::rounded(5),
                            shadow: lifted.shadow,
                            ..renderer::Quad::default()
                        },
                        theme.bg,
                    );
                    child.as_widget().draw(
                        tree,
                        renderer,
                        theme,
                        style,
                        child_layout,
                        mouse::Cursor::Unavailable,
                        &Rectangle {
                            y: viewport.y - dy,
                            ..*viewport
                        },
                    );
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds,
                            border: lifted.border,
                            ..renderer::Quad::default()
                        },
                        Color::TRANSPARENT,
                    );
                    self.draw_handle(renderer, theme, list.x, child_layout, Status::Dragging);
                });
            });
        }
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

impl<'a, K, Message> From<Sortable<'a, K, Message>> for Element<'a, Message>
where
    K: Copy + PartialEq + 'static,
    Message: 'a,
{
    fn from(sortable: Sortable<'a, K, Message>) -> Self {
        Element::new(sortable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(heights: &[f32]) -> Vec<Rectangle> {
        let mut y = 0.0;
        heights
            .iter()
            .map(|&h| {
                let r = Rectangle::new(Point::new(0.0, y), Size::new(100.0, h));
                y += h + 3.0;
                r
            })
            .collect()
    }

    #[test]
    fn the_target_is_the_index_the_row_lands_on() {
        let rows = rows(&[40.0, 40.0, 40.0]);
        // rows at 0, 43 and 86; middles at 20, 63 and 106
        assert_eq!(target(&rows, 0, 0.0), 0);
        assert_eq!(
            target(&rows, 0, 20.0),
            0,
            "its bottom edge short of the second row's middle"
        );
        assert_eq!(target(&rows, 0, 25.0), 1, "past it");
        assert_eq!(target(&rows, 0, 70.0), 2, "past the third's");
        assert_eq!(
            target(&rows, 0, 86.0),
            2,
            "clamped at the bottom, where the middles only meet"
        );
        assert_eq!(target(&rows, 2, -25.0), 1, "and the same upwards");
        assert_eq!(target(&rows, 2, -86.0), 0, "clamped at the top");
        assert_eq!(target(&rows, 1, 5.0), 1, "a nudge changes nothing");
        assert_eq!(target(&rows, 1, -5.0), 1);

        // a tall row over short neighbours reaches both ends
        let uneven = self::rows(&[20.0, 80.0, 20.0]);
        assert_eq!(target(&uneven, 1, -23.0), 0);
        assert_eq!(target(&uneven, 1, 23.0), 2);
    }

    #[test]
    fn rows_between_the_slot_and_the_target_step_aside() {
        // row 0 heads for index 2: rows 1 and 2 move up, row 3 stays
        assert_eq!(shift(1, 0, 2, 43.0), -43.0);
        assert_eq!(shift(2, 0, 2, 43.0), -43.0);
        assert_eq!(shift(3, 0, 2, 43.0), 0.0);
        // row 3 heads for index 1: rows 1 and 2 move down, row 0 stays
        assert_eq!(shift(0, 3, 1, 43.0), 0.0);
        assert_eq!(shift(1, 3, 1, 43.0), 43.0);
        assert_eq!(shift(2, 3, 1, 43.0), 43.0);
    }

    #[test]
    fn a_drag_at_the_edge_scrolls_towards_the_hidden_rows() {
        let list = Rectangle::new(Point::new(0.0, 100.0), Size::new(100.0, 1000.0));
        let viewport = Rectangle::new(Point::new(0.0, 300.0), Size::new(100.0, 400.0));
        assert_eq!(scroll_speed(500.0, list, viewport), 0.0, "mid-view");
        assert!(
            scroll_speed(310.0, list, viewport) < 0.0,
            "near the top: up"
        );
        assert!(
            scroll_speed(690.0, list, viewport) > 0.0,
            "near the bottom: down"
        );
        assert_eq!(
            scroll_speed(300.0, list, viewport),
            -SCROLL_SPEED,
            "flat out at the edge"
        );
        assert!(
            scroll_speed(320.0, list, viewport) > scroll_speed(305.0, list, viewport),
            "eases in"
        );

        // the list is fully visible on that side: nothing to reveal
        let short = Rectangle::new(Point::new(0.0, 350.0), Size::new(100.0, 200.0));
        assert_eq!(scroll_speed(305.0, short, viewport), 0.0);
        assert_eq!(scroll_speed(695.0, short, viewport), 0.0);
    }

    #[test]
    fn the_carried_row_stays_inside_the_list() {
        let list = Rectangle::new(Point::ORIGIN, Size::new(100.0, 200.0));
        let row = Rectangle::new(Point::new(0.0, 50.0), Size::new(100.0, 40.0));
        assert_eq!(clamp_dy(list, row, -80.0), -50.0);
        assert_eq!(clamp_dy(list, row, 500.0), 110.0);
        assert_eq!(clamp_dy(list, row, 12.0), 12.0);
    }

    #[test]
    fn the_grip_sits_by_the_first_block() {
        let card = layout::Node::new(Size::new(200.0, 60.0));
        let strip = layout::Node::new(Size::new(200.0, 30.0)).move_to(Point::new(0.0, 70.0));
        let row = layout::Node::with_children(Size::new(200.0, 100.0), vec![card, strip]);
        assert_eq!(
            head(Layout::new(&row)),
            Rectangle::new(Point::ORIGIN, Size::new(200.0, 60.0)),
            "the strip under the card does not pull the grip down"
        );

        let bare = layout::Node::new(Size::new(200.0, 40.0));
        assert_eq!(head(Layout::new(&bare)).height, 40.0);
    }
}
