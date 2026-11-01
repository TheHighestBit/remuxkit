use std::fmt;
use std::time::Instant;

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::Tree;
use iced::advanced::{Clipboard, Shell, mouse, overlay, renderer};
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::overlay::menu::{self, Menu};
use iced::{Event, Length, Rectangle, Renderer, Size, Vector};

use super::{State, Stop};
use crate::theme::{self, Theme};

/// The choices of a pick list, for its keys
pub struct Choices<'a, Message> {
    /// Each choice as the list shows it
    pub labels: Vec<String>,
    pub chosen: Option<usize>,
    /// The choices that open a file dialog. ←/→ pass over them
    pub opens_dialog: Vec<bool>,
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

/// A pick list's choices, and the look of the list its keys open
pub(super) struct Picker<'a, Message> {
    pub(super) options: Vec<Choice>,
    pub(super) chosen: Option<usize>,
    /// The choices that open a file dialog
    pub(super) opens_dialog: Vec<bool>,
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
/// there. iced's own list opens above whenever more of the window is above
pub(super) struct OpensBelow<'b, Message> {
    list: overlay::Element<'b, Message, Theme, Renderer>,
    /// The top of the pick list in the window
    top: f32,
    /// The bottom of the pick list in the window
    bottom: f32,
}

impl<'b, Message: 'b> OpensBelow<'b, Message> {
    /// `list`, opened on the pick list laid out at `layout`
    pub(super) fn wrap(
        list: overlay::Element<'b, Message, Theme, Renderer>,
        layout: Layout<'_>,
        translation: Vector,
    ) -> overlay::Element<'b, Message, Theme, Renderer> {
        let top = layout.position().y + translation.y;
        let bottom = top + layout.bounds().height;

        overlay::Element::new(Box::new(OpensBelow { list, top, bottom }))
    }
}

impl<Message> overlay::Overlay<Message, Theme, Renderer> for OpensBelow<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        // iced puts the list below where more of the window is below than
        // above. A window this tall has more below
        let taller = bounds.height.max(self.top + self.bottom + 1.0);
        let list = self.list.as_overlay_mut();
        let below = list.layout(renderer, Size::new(bounds.width, taller));
        if below.bounds().height <= bounds.height - self.bottom {
            return below;
        }

        list.layout(renderer, bounds)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        (self.list.as_overlay()).draw(renderer, theme, style, layout, cursor);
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
        (self.list.as_overlay_mut()).update(event, layout, cursor, renderer, clipboard, shell);
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        (self.list.as_overlay()).mouse_interaction(layout, cursor, renderer)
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
