use std::fmt;
use std::time::Instant;

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::Tree;
use iced::advanced::{Clipboard, Renderer as _, Shell, mouse, overlay, renderer};
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::overlay::menu::{self, Menu};
use iced::{Event, Length, Point, Rectangle, Renderer, Size, Vector};

use super::{State, Stop};
use crate::theme::{self, Theme};

/// The choices of a pick list. The keys step through them, and its open
/// list shows their hints
pub struct Choices<'a, Message> {
    /// Each choice as the list shows it
    pub labels: Vec<String>,
    pub chosen: Option<usize>,
    /// The choices that open a file dialog. ←/→ pass over them
    pub opens_dialog: Vec<bool>,
    /// What each choice does, one hint per choice, in the list's order.
    /// Empty for a list without hints
    pub hints: Vec<&'static str>,
    /// Whether ←/→ and Ctrl+wheel step through the choices. A step picks
    /// each choice it reaches. A list whose pick changes more than its own
    /// value does not step
    pub steps: bool,
    /// What picking the choice at an index sends
    pub on_pick: Box<dyn Fn(usize) -> Message + 'a>,
}

/// A choice in the stop's own list. It shows as its label
#[derive(Debug, Clone)]
pub(super) struct Choice {
    pub(super) index: usize,
    pub(super) label: String,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// A pick list's choices, their hints, and the look of the list its keys
/// open
pub(super) struct Picker<'a, Message> {
    pub(super) options: Vec<Choice>,
    pub(super) chosen: Option<usize>,
    /// The choices that open a file dialog
    pub(super) opens_dialog: Vec<bool>,
    /// What each choice does, in the list's order. Empty for a list
    /// without hints
    pub(super) hints: Vec<&'static str>,
    /// Whether ←/→ and Ctrl+wheel step through the choices
    pub(super) steps: bool,
    pub(super) on_pick: Box<dyn Fn(usize) -> Message + 'a>,
    pub(super) menu_class: menu::StyleFn<'a, Theme>,
}

/// What a key does to a pick list
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PickerKey {
    /// ←/→: pick the next choice that opens no dialog, in a list that
    /// steps
    Step {
        forward: bool,
    },
    Open,
    /// ↑/↓ in the open list
    Mark {
        forward: bool,
    },
    Pick,
    /// Escape, or Tab, which also moves the focus
    Close {
        moves_focus: bool,
    },
}

/// What `key` does to a pick list whose own list is `open`. A key held with
/// Ctrl or the logo key is left to the window, as Ctrl+Enter applies
pub(super) fn picker_key(key: &Key, modifiers: Modifiers, open: bool) -> Option<PickerKey> {
    let plain = !(modifiers.control() || modifiers.alt() || modifiers.logo());
    match (key.as_ref(), open) {
        (Key::Named(Named::ArrowDown), false) if modifiers.alt() => Some(PickerKey::Open),
        (Key::Named(Named::Enter | Named::Space), false) if plain => Some(PickerKey::Open),
        (Key::Named(Named::ArrowLeft), false) if plain => Some(PickerKey::Step { forward: false }),
        (Key::Named(Named::ArrowRight), false) if plain => Some(PickerKey::Step { forward: true }),
        (Key::Named(Named::ArrowUp), true) if plain => Some(PickerKey::Mark { forward: false }),
        (Key::Named(Named::ArrowDown), true) if plain => Some(PickerKey::Mark { forward: true }),
        (Key::Named(Named::Enter | Named::Space), true) if plain => Some(PickerKey::Pick),
        (Key::Named(Named::Escape), true) => Some(PickerKey::Close { moves_focus: false }),
        (Key::Named(Named::Tab), true) => Some(PickerKey::Close { moves_focus: true }),
        _ => None,
    }
}

/// The choice `forward` steps to from `chosen`, passing over the choices
/// that open a dialog. Nothing is chosen past either end
fn stepped(opens_dialog: &[bool], chosen: Option<usize>, forward: bool) -> Option<usize> {
    let picks = (0..opens_dialog.len()).filter(|&i| !opens_dialog[i]);
    match (chosen, forward) {
        (None, true) => picks.min(),
        (None, false) => picks.max(),
        (Some(at), true) => picks.filter(|&i| i > at).min(),
        (Some(at), false) => picks.filter(|&i| i < at).max(),
    }
}

impl<Message> Stop<'_, Message> {
    /// Acts on a pick list's key. A held key marks, but steps, opens and
    /// picks only once. Returns whether the key was taken
    pub(super) fn pick_by_key(
        &self,
        state: &mut State,
        key: &Key,
        modifiers: Modifiers,
        repeat: bool,
        shell: &mut Shell<'_, Message>,
    ) -> bool {
        let Some(picker) = &self.picker else {
            return false;
        };
        let Some(picker_key) = picker_key(key, modifiers, state.open) else {
            return false;
        };

        let count = picker.options.len();
        match picker_key {
            PickerKey::Step { .. } | PickerKey::Open | PickerKey::Pick if repeat => {}
            PickerKey::Step { .. } if !picker.steps => {}
            PickerKey::Step { forward } => {
                if let Some(to) = stepped(&picker.opens_dialog, picker.chosen, forward) {
                    shell.publish((picker.on_pick)(to));
                }
            }
            PickerKey::Open if count > 0 => {
                state.open = true;
                state.marked = Some(picker.chosen.unwrap_or(0));
            }
            PickerKey::Open => {}
            PickerKey::Mark { forward } => {
                let at = state.marked.unwrap_or(0);
                state.marked = Some(match forward {
                    true => (at + 1).min(count.saturating_sub(1)),
                    false => at.saturating_sub(1),
                });
            }
            PickerKey::Pick => {
                state.open = false;
                if let Some(at) = state.marked.filter(|&at| at < count) {
                    shell.publish((picker.on_pick)(at));
                }
            }
            // Tab closes the list and still moves the focus
            PickerKey::Close { moves_focus: true } => {
                state.open = false;
                shell.request_redraw();
                return false;
            }
            PickerKey::Close { moves_focus: false } => state.open = false,
        }

        shell.request_redraw();
        true
    }

    /// Closes the list the pointer opened on the pick list, if it is open.
    /// The keys open their own list in its place. Returns whether it was
    /// open
    pub(super) fn close_pointer_list(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        viewport: &Rectangle,
    ) -> bool {
        let child = &mut tree.children[0];
        let open = (self.content.as_widget_mut())
            .overlay(child, layout, renderer, viewport, Vector::ZERO)
            .is_some();
        if !open {
            return false;
        }

        // a press anywhere closes a pick list's list, and a press with no
        // cursor picks nothing
        let mut messages = Vec::new();
        let mut scratch = Shell::new(&mut messages);
        self.content.as_widget_mut().update(
            child,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            layout,
            mouse::Cursor::Unavailable,
            renderer,
            clipboard,
            &mut scratch,
            viewport,
        );

        true
    }

    /// The list the keys opened, under the pick list laid out at `layout`
    pub(super) fn keys_list<'b>(
        picker: &'b Picker<'_, Message>,
        state: &'b mut State,
        layout: Layout<'b>,
        viewport: &Rectangle,
        translation: Vector,
    ) -> overlay::Element<'b, Message, Theme, Renderer>
    where
        Message: 'b,
    {
        let bounds = layout.bounds();
        let State {
            open,
            marked,
            menu,
            pressed_at,
            ..
        } = state;
        let menu = Menu::new(
            menu,
            &picker.options,
            marked,
            move |choice: Choice| {
                *open = false;
                // the list took the press, so no stop saw it
                *pressed_at = Some(Instant::now());
                (picker.on_pick)(choice.index)
            },
            None,
            &picker.menu_class,
        )
        .width(bounds.width)
        .padding(theme::PICKER_PADDING)
        .font(theme::font::MONO)
        .text_size(theme::text::MONO);

        menu.overlay(
            layout.position() + translation,
            *viewport,
            bounds.height,
            Length::Shrink,
        )
    }
}

/// A pick list's open list. It opens below the pick list wherever it fits
/// there. iced's own list opens above whenever more of the window is above.
///
/// A choice's hint shows beside the list. In the list the keys opened, it
/// is the hint of the choice the keys mark. iced moves that mark to the
/// row under the pointer. In the list the pointer opened, it is the hint of
/// the row under the pointer
pub(super) struct OpensBelow<'b, Message> {
    list: overlay::Element<'b, Message, Theme, Renderer>,
    /// The top of the pick list in the window
    top: f32,
    /// The bottom of the pick list in the window
    bottom: f32,
    /// How many choices the list has
    choices: usize,
    /// What each choice does, in the list's order. Empty for a list without
    /// hints
    hints: &'b [&'static str],
    /// The choice the keys mark. `None` in the list the pointer opened
    marked: Option<usize>,
}

/// A choice's hint, and where its box goes beside the choice's row
struct PlacedHint {
    hint: &'static str,
    bounds: Rectangle,
}

impl<'b, Message: 'b> OpensBelow<'b, Message> {
    /// `list`, opened on the pick list laid out at `layout`. It holds
    /// `choices` choices, and the keys mark `marked`
    pub(super) fn wrap(
        list: overlay::Element<'b, Message, Theme, Renderer>,
        layout: Layout<'_>,
        translation: Vector,
        choices: usize,
        hints: &'b [&'static str],
        marked: Option<usize>,
    ) -> overlay::Element<'b, Message, Theme, Renderer> {
        let top = layout.position().y + translation.y;
        let bottom = top + layout.bounds().height;

        overlay::Element::new(Box::new(OpensBelow {
            list,
            top,
            bottom,
            choices,
            hints,
            marked,
        }))
    }

    /// The hint to show, and the top of its choice's row in the window.
    /// `list` is the layout of the open list
    fn shown_hint(&self, list: Layout<'_>, cursor: mouse::Cursor) -> Option<(&'static str, f32)> {
        let rows = list.children().next()?.bounds();
        // a list taller than its room scrolls, and its rows are then not
        // where they are laid out. The 0.5 takes up rounding
        if self.hints.is_empty() || rows.height > list.bounds().height + 0.5 {
            return None;
        }

        // iced gives every row of the list the same height
        let row_height = rows.height / self.choices as f32;
        let row = match self.marked {
            Some(marked) => marked,
            None => (cursor.position_in(rows)?.y / row_height) as usize,
        };
        let hint = self.hints.get(row)?;

        Some((hint, rows.y + row as f32 * row_height))
    }

    /// The shown hint in its box. The box goes on the list's left where it
    /// fits, else on its right. `layout` is the window's, with the list's
    /// layout as its child
    fn placed_hint(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> Option<PlacedHint> {
        let window = layout.bounds();
        let list = layout.children().next()?;
        let (hint, row_top) = self.shown_hint(list, cursor)?;

        let size = crate::widgets::hint_box_size(renderer, hint);
        let list_bounds = list.bounds();
        let left = list_bounds.x - HINT_GAP - size.width;
        let x = match left >= window.x {
            true => left,
            false => (list_bounds.x + list_bounds.width + HINT_GAP).min(window.width - size.width),
        };
        let y = row_top.min(window.height - size.height).max(window.y);

        Some(PlacedHint {
            hint,
            bounds: Rectangle::new(Point::new(x, y), size),
        })
    }
}

/// Between the list and a choice's hint
const HINT_GAP: f32 = 4.0;

impl<'b, Message: 'b> overlay::Overlay<Message, Theme, Renderer> for OpensBelow<'b, Message> {
    /// The window, with the list's layout as its one child. An overlay at
    /// the root is drawn in a layer clipped to its layout, and the hint
    /// shows outside the list
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        // iced puts the list below where more of the window is below than
        // above. A window this tall has more below
        let taller = bounds.height.max(self.top + self.bottom + 1.0);
        let list = self.list.as_overlay_mut();
        let below = list.layout(renderer, Size::new(bounds.width, taller));
        let list = match below.bounds().height <= bounds.height - self.bottom {
            true => below,
            false => list.layout(renderer, bounds),
        };

        layout::Node::with_children(bounds, vec![list])
    }

    /// The list, then the shown hint beside it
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

        (self.list.as_overlay()).draw(renderer, theme, style, list, cursor);
        let Some(hint) = self.placed_hint(layout, cursor, renderer) else {
            return;
        };

        // a layer of its own keeps the list's text from being drawn over the
        // box
        let room = crate::widgets::shadow_room();
        renderer.with_layer(hint.bounds.expand(room), |renderer| {
            crate::widgets::draw_hint_box(renderer, theme, style, hint.hint, hint.bounds);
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
        if let Some(list) = layout.children().next() {
            (self.list.as_overlay_mut()).update(event, list, cursor, renderer, clipboard, shell);
        }
    }

    /// The hint's box takes the pointer, so nothing under it lights up or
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

        let over_hint = (self.placed_hint(layout, cursor, renderer))
            .is_some_and(|hint| cursor.is_over(hint.bounds));
        if over_hint {
            return mouse::Interaction::Idle;
        }

        (self.list.as_overlay()).mouse_interaction(list, cursor, renderer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepping_passes_over_the_choices_that_open_a_dialog() {
        let dialog = [false, true, false, true];
        assert_eq!(stepped(&dialog, Some(0), true), Some(2));
        assert_eq!(stepped(&dialog, Some(2), true), None, "the end holds");
        assert_eq!(stepped(&dialog, Some(2), false), Some(0));
        assert_eq!(stepped(&dialog, None, true), Some(0));
        assert_eq!(stepped(&dialog, None, false), Some(2));
        assert_eq!(stepped(&[true], None, true), None);
    }

    #[test]
    fn a_closed_list_steps_and_opens_and_an_open_one_marks() {
        let key = |named| Key::Named(named);
        let none = Modifiers::empty();
        assert_eq!(
            picker_key(&key(Named::ArrowRight), none, false),
            Some(PickerKey::Step { forward: true })
        );
        assert_eq!(
            picker_key(&key(Named::ArrowDown), Modifiers::ALT, false),
            Some(PickerKey::Open)
        );
        assert_eq!(
            picker_key(&key(Named::ArrowDown), none, false),
            None,
            "↓ moves the focus while the list is closed"
        );
        assert_eq!(
            picker_key(&key(Named::ArrowDown), none, true),
            Some(PickerKey::Mark { forward: true })
        );
        assert_eq!(
            picker_key(&key(Named::Enter), none, true),
            Some(PickerKey::Pick)
        );
    }
}
