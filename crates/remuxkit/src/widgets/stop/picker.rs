use iced::advanced::Shell;
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};

use super::{State, Stop};

/// The choices of a pick list. The keys step through them, and its open
/// list shows their hints
pub struct Choices<'a, Message> {
    /// Each choice as the list shows it
    pub labels: Vec<String>,
    pub chosen: Option<usize>,
    /// The choice the list shows in the chosen one's place while none is
    /// chosen. ←/→ and Ctrl+wheel step from it then
    pub steps_from: Option<usize>,
    /// The choices that open a file dialog. ←/→ pass over them
    pub opens_dialog: Vec<bool>,
    /// What each choice does, one hint per choice, in the list's order.
    /// An empty hint shows nothing. Empty for a list without hints
    pub hints: Vec<String>,
    /// Why a choice cannot be picked, one entry per choice, in the list's
    /// order. `None` for a choice that can. Empty for a list whose every
    /// choice can. The open list greys such a choice out and says why
    /// beside it. ←/→ and Ctrl+wheel pass over it
    pub refused: Vec<Option<String>>,
    /// Whether ←/→ and Ctrl+wheel step through the choices. A step picks
    /// each choice it reaches. A list whose pick changes more than its own
    /// value does not step
    pub steps: bool,
    /// What picking the choice at an index sends
    pub on_pick: Box<dyn Fn(usize) -> Message + 'a>,
}

/// A choice in the stop's own list
#[derive(Debug, Clone)]
pub(super) struct Choice {
    pub(super) label: String,
}

/// A pick list's choices, with their hints and the reasons of those that
/// cannot be picked
pub(super) struct Picker<'a, Message> {
    pub(super) options: Vec<Choice>,
    pub(super) chosen: Option<usize>,
    /// The choice a step starts from while none is chosen
    pub(super) steps_from: Option<usize>,
    /// The choices that open a file dialog
    pub(super) opens_dialog: Vec<bool>,
    /// What each choice does, in the list's order. An empty hint shows
    /// nothing. Empty for a list without hints
    pub(super) hints: Vec<String>,
    /// Why each choice cannot be picked, in the list's order. Empty for a
    /// list whose every choice can
    pub(super) refused: Vec<Option<String>>,
    /// Whether ←/→ and Ctrl+wheel step through the choices
    pub(super) steps: bool,
    pub(super) on_pick: Box<dyn Fn(usize) -> Message + 'a>,
}

impl<Message> Picker<'_, Message> {
    /// Why the choice at `index` cannot be picked. `None` for a choice
    /// that can
    pub(super) fn refusal(&self, index: usize) -> Option<&str> {
        self.refused.get(index)?.as_deref()
    }

    /// What the open list says beside the choice at `index`: why it cannot
    /// be picked, else what it does
    pub(super) fn note(&self, index: usize) -> Option<&str> {
        let hint = || {
            let hint = self.hints.get(index)?;

            (!hint.is_empty()).then_some(hint.as_str())
        };

        self.refusal(index).or_else(hint)
    }

    /// The choice `forward` steps to from the chosen one, or from
    /// `steps_from` while none is chosen. A step passes over a choice that
    /// opens a dialog, and over one that cannot be picked
    pub(super) fn stepped(&self, forward: bool) -> Option<usize> {
        let passed_over: Vec<bool> = (0..self.options.len())
            .map(|index| {
                let opens_dialog = self.opens_dialog.get(index).copied().unwrap_or(false);

                opens_dialog || self.refusal(index).is_some()
            })
            .collect();

        stepped(&passed_over, self.chosen.or(self.steps_from), forward)
    }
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

/// The choice `forward` steps to from `chosen`, passing over each choice
/// that `passed_over` marks. Nothing is chosen past either end
fn stepped(passed_over: &[bool], chosen: Option<usize>, forward: bool) -> Option<usize> {
    let picks = (0..passed_over.len()).filter(|&i| !passed_over[i]);
    match (chosen, forward) {
        (None, true) => picks.min(),
        (None, false) => picks.max(),
        (Some(at), true) => picks.filter(|&i| i > at).min(),
        (Some(at), false) => picks.filter(|&i| i < at).max(),
    }
}

impl<Message> Stop<'_, Message> {
    /// Acts on a pick list's key. A held key marks, but steps, opens and
    /// picks only once. Enter and Space on a marked choice that cannot be
    /// picked leave the list open. Returns whether the key was taken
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
                if let Some(to) = picker.stepped(forward) {
                    shell.publish((picker.on_pick)(to));
                }
            }
            PickerKey::Open if count > 0 => {
                state.open = true;
                state.marked = Some(picker.chosen.unwrap_or(0));
                state.marked_by_keys = true;
            }
            PickerKey::Open => {}
            PickerKey::Mark { forward } => {
                let at = state.marked.unwrap_or(0);
                state.marked = Some(match forward {
                    true => (at + 1).min(count.saturating_sub(1)),
                    false => at.saturating_sub(1),
                });
                state.marked_by_keys = true;
            }
            PickerKey::Pick => match state.marked.filter(|&at| at < count) {
                Some(at) if picker.refusal(at).is_some() => state.marked_by_keys = true,
                Some(at) => {
                    state.open = false;
                    shell.publish((picker.on_pick)(at));
                }
                None => state.open = false,
            },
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
