use std::cell::Cell;
use std::time::Instant;

use iced::advanced::layout::{self, Layout};
use iced::advanced::text::Renderer as _;
use iced::advanced::widget::Tree;
use iced::advanced::{
    Clipboard, Renderer as _, Shell, Text, Widget, mouse, overlay, renderer, text,
};
use iced::widget::Scrollable;
use iced::{Event, Length, Pixels, Point, Rectangle, Renderer, Size, Vector, alignment, touch};

use super::State;
use super::picker::Picker;
use crate::theme::{self, Element, Theme};

/// The widgets of a pick list's open list, kept between its drawings
#[derive(Debug)]
pub(super) struct ListTree(Tree);

impl Default for ListTree {
    fn default() -> Self {
        ListTree(Tree::empty())
    }
}

/// A pick list's open list. It opens below the pick list wherever it fits
/// there, else where the window has more room. It scrolls where it does
/// not fit.
///
/// A choice that cannot be picked is greyed out, and a press on it picks
/// nothing. A box beside the list says why, or what a choice does. It is
/// the box of the row the keys mark, or of the row under the pointer,
/// whichever moved last
pub(super) struct OpenList<'a, 'b, Message> {
    rows: Scrollable<'b, Message, Theme, Renderer>,
    tree: &'b mut Tree,
    picker: &'b Picker<'a, Message>,
    marked: &'b Cell<Option<usize>>,
    marked_by_keys: &'b Cell<bool>,
    scrolled: &'b Cell<f32>,
    /// The pick list in the window
    field: Rectangle,
}

impl<'a: 'b, 'b, Message: 'b> OpenList<'a, 'b, Message> {
    /// The list of `picker`, opened on the pick list laid out at `layout`
    pub(super) fn of(
        picker: &'b Picker<'a, Message>,
        state: &'b mut State,
        layout: Layout<'_>,
        translation: Vector,
    ) -> overlay::Element<'b, Message, Theme, Renderer> {
        let State {
            open,
            marked,
            marked_by_keys,
            pressed_at,
            list,
            scrolled,
            ..
        } = state;
        let marked = Cell::from_mut(marked);
        let marked_by_keys = Cell::from_mut(marked_by_keys);
        let scrolled = Cell::from_mut(scrolled);
        let rows = Element::new(Rows {
            picker,
            open: Cell::from_mut(open),
            marked,
            marked_by_keys,
            pressed_at: Cell::from_mut(pressed_at),
            scrolled,
        });
        let rows = Scrollable::new(rows).height(Length::Shrink);
        list.0.diff(&rows as &dyn Widget<_, _, _>);

        overlay::Element::new(Box::new(OpenList {
            rows,
            tree: &mut list.0,
            picker,
            marked,
            marked_by_keys,
            scrolled,
            field: layout.bounds() + translation,
        }))
    }

    /// The row whose note shows, and the top of the row in the window.
    /// `list` is the layout of the list. A row scrolled out of the list
    /// shows no note
    fn noted_row(&self, list: Layout<'_>, cursor: mouse::Cursor) -> Option<(usize, f32)> {
        let shown = list.bounds();
        let rows = list.children().next()?.bounds();
        let scrolled = self.scrolled.get();
        let under_pointer = || {
            let at = cursor.position_in(shown)?;

            Some(((at.y + shown.y - rows.y + scrolled) / row_height()) as usize)
        };
        let row = match self.marked_by_keys.get() {
            true => self.marked.get()?,
            false => under_pointer()?,
        };
        let top = rows.y + row as f32 * row_height() - scrolled;
        let in_sight = top + row_height() > shown.y && top < shown.y + shown.height;

        in_sight.then_some((row, top))
    }

    /// The note to show, in its box. The box goes on the list's left where
    /// it fits, else on its right. `layout` is the window's, with the
    /// list's layout as its child
    fn placed_note(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> Option<PlacedNote<'b>> {
        let window = layout.bounds();
        let list = layout.children().next()?;
        let (row, row_top) = self.noted_row(list, cursor)?;
        let note = self.picker.note(row)?;

        let size = crate::widgets::hint_box_size(renderer, note);
        let list_bounds = list.bounds();
        let left = list_bounds.x - NOTE_GAP - size.width;
        let x = match left >= window.x {
            true => left,
            false => (list_bounds.x + list_bounds.width + NOTE_GAP).min(window.width - size.width),
        };
        let y = row_top.min(window.height - size.height).max(window.y);

        Some(PlacedNote {
            note,
            bounds: Rectangle::new(Point::new(x, y), size),
        })
    }
}

/// What the list says of a choice, and where its box goes beside the
/// choice's row
struct PlacedNote<'b> {
    note: &'b str,
    bounds: Rectangle,
}

/// Between the list and a choice's note
const NOTE_GAP: f32 = 4.0;

impl<'a: 'b, 'b, Message: 'b> overlay::Overlay<Message, Theme, Renderer>
    for OpenList<'a, 'b, Message>
{
    /// The window, with the list's layout as its one child. An overlay at
    /// the root is drawn in a layer clipped to its layout, and a note
    /// shows outside the list
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let field = self.field;
        let below = bounds.height - (field.y + field.height);
        let above = field.y;
        let mut laid_out = |room: f32| {
            let most = Size::new(bounds.width - field.x, room);
            let limits = layout::Limits::new(Size::ZERO, most).width(field.width);

            Widget::layout(&mut self.rows, self.tree, renderer, &limits)
        };

        let whole = laid_out(f32::INFINITY);
        let under = Point::new(field.x, field.y + field.height);
        let list = match (whole.size().height <= below, below >= above) {
            (true, _) => whole.move_to(under),
            (false, true) => laid_out(below).move_to(under),
            (false, false) => {
                let list = laid_out(above);
                let top = field.y - list.size().height;

                list.move_to(Point::new(field.x, top))
            }
        };

        layout::Node::with_children(bounds, vec![list])
    }

    /// The list, then the note beside it
    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        let Some(list) = layout.children().next() else {
            return;
        };

        let look = theme::menu::default(theme);
        let bounds = list.bounds();
        let ground = renderer::Quad {
            bounds,
            border: look.border,
            shadow: look.shadow,
            ..renderer::Quad::default()
        };
        renderer.fill_quad(ground, look.background);
        Widget::draw(
            &self.rows, self.tree, renderer, theme, style, list, cursor, &bounds,
        );

        let Some(placed) = self.placed_note(layout, cursor, renderer) else {
            return;
        };

        // a layer of its own keeps the list's text from being drawn over the
        // box
        let room = crate::widgets::shadow_room();
        renderer.with_layer(placed.bounds.expand(room), |renderer| {
            crate::widgets::draw_hint_box(renderer, theme, style, placed.note, placed.bounds);
        });
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let Some(list) = layout.children().next() else {
            return;
        };

        let bounds = list.bounds();
        Widget::update(
            &mut self.rows,
            self.tree,
            event,
            list,
            cursor,
            renderer,
            clipboard,
            shell,
            &bounds,
        );
    }

    /// A note's box takes the pointer, so nothing under it lights up or
    /// takes a press. A press there closes the list
    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let Some(list) = layout.children().next() else {
            return mouse::Interaction::None;
        };

        let over_note = (self.placed_note(layout, cursor, renderer))
            .is_some_and(|placed| cursor.is_over(placed.bounds));
        if over_note {
            return mouse::Interaction::Idle;
        }

        Widget::mouse_interaction(
            &self.rows,
            self.tree,
            list,
            cursor,
            &list.bounds(),
            renderer,
        )
    }
}

/// The height of one row of an open list
fn row_height() -> f32 {
    let line = text::LineHeight::default().to_absolute(Pixels(theme::text::MONO));

    f32::from(line) + theme::PICKER_PADDING.y()
}

/// The rows of an open list, one per choice
struct Rows<'a, 'b, Message> {
    picker: &'b Picker<'a, Message>,
    open: &'b Cell<bool>,
    marked: &'b Cell<Option<usize>>,
    marked_by_keys: &'b Cell<bool>,
    pressed_at: &'b Cell<Option<Instant>>,
    /// How far the rows are scrolled, as they were last drawn
    scrolled: &'b Cell<f32>,
}

impl<Message> Rows<'_, '_, Message> {
    /// The row under the pointer
    fn row_under(&self, layout: Layout<'_>, cursor: mouse::Cursor) -> Option<usize> {
        let at = cursor.position_in(layout.bounds())?;
        let row = (at.y / row_height()) as usize;

        (row < self.picker.options.len()).then_some(row)
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Rows<'_, '_, Message> {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let rows = Size::new(0.0, row_height() * self.picker.options.len() as f32);

        layout::Node::new(limits.resolve(Length::Fill, Length::Shrink, rows))
    }

    /// The pointer marks the row it is over. A press picks the row and
    /// closes the list. A press on a row that cannot be picked is taken,
    /// and the list stays open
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
        let Some(row) = self.row_under(layout, cursor) else {
            return;
        };

        match event {
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if self.marked.get() != Some(row) || self.marked_by_keys.get() {
                    self.marked.set(Some(row));
                    self.marked_by_keys.set(false);
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                self.marked.set(Some(row));
                self.marked_by_keys.set(false);
                // the list took the press, so no stop saw it
                self.pressed_at.set(Some(Instant::now()));
                if self.picker.refusal(row).is_none() {
                    self.open.set(false);
                    shell.publish((self.picker.on_pick)(row));
                }

                shell.capture_event();
                shell.request_redraw();
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let Some(row) = self.row_under(layout, cursor) else {
            return mouse::Interaction::None;
        };

        match self.picker.refusal(row) {
            Some(_) => mouse::Interaction::NotAllowed,
            None => mouse::Interaction::Pointer,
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
        viewport: &Rectangle,
    ) {
        let look = theme::menu::default(theme);
        let bounds = layout.bounds();
        let height = row_height();
        // the scrolling list hands the part of the rows in sight
        let scrolled = (viewport.y - bounds.y).max(0.0);
        self.scrolled.set(scrolled);

        let first = (scrolled / height) as usize;
        let past_last = ((scrolled + viewport.height) / height).ceil() as usize;
        let in_sight = (self.picker.options.iter().enumerate())
            .take(past_last)
            .skip(first);
        for (row, choice) in in_sight {
            let row_bounds = Rectangle {
                y: bounds.y + height * row as f32,
                height,
                ..bounds
            };
            let marked = self.marked.get() == Some(row);
            let refused = self.picker.refusal(row).is_some();
            if marked {
                let inside = Rectangle {
                    x: row_bounds.x + look.border.width,
                    width: row_bounds.width - 2.0 * look.border.width,
                    ..row_bounds
                };
                let (border, ground) = match refused {
                    true => (theme::menu::refused_mark(theme), None),
                    false => (
                        iced::border::rounded(look.border.radius),
                        Some(look.selected_background),
                    ),
                };
                let quad = renderer::Quad {
                    bounds: inside,
                    border,
                    ..renderer::Quad::default()
                };
                renderer.fill_quad(quad, ground.unwrap_or(iced::Color::TRANSPARENT.into()));
            }

            let ink = match (refused, marked) {
                (true, _) => theme::menu::refused_choice(theme),
                (false, true) => look.selected_text_color,
                (false, false) => look.text_color,
            };
            let label = Text {
                content: choice.label.clone(),
                bounds: Size::new(f32::INFINITY, height),
                size: Pixels(theme::text::MONO),
                line_height: text::LineHeight::default(),
                font: theme::font::MONO,
                align_x: text::Alignment::Default,
                align_y: alignment::Vertical::Center,
                shaping: text::Shaping::default(),
                wrapping: text::Wrapping::None,
            };
            let at = Point::new(
                row_bounds.x + theme::PICKER_PADDING.left,
                row_bounds.center_y(),
            );
            renderer.fill_text(label, at, ink, *viewport);
        }
    }
}
