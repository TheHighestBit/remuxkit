use std::rc::Rc;

use iced::widget::{Id, pick_list, responsive, text};
use iced::{Fill, Shrink};

use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets::cut_mono;
use crate::widgets::stop::Choices;

/// The size of a picker's chevron
const HANDLE_SIZE: f32 = 9.0;
/// What a picker's label leaves clear on its right. iced draws the chevron
/// inside the label's room, so the room holds the chevron and a gap before
/// it
const HANDLE_ROOM: f32 = HANDLE_SIZE + 6.0;

/// A picker as wide as its line. The keys reach it as the stop `stop`, and
/// pick from `options` as the pointer does. A label wider than the picker
/// is cut with an ellipsis, in the picker and in its list. iced's pick list
/// would wrap it onto a second line
pub fn picker<'a, 'f, T, Message>(
    focus: &'f Focus,
    stop: (Area, Id),
    options: Vec<T>,
    chosen: Option<T>,
    on_pick: impl Fn(T) -> Message + 'a,
) -> Picker<'a, 'f, T, Message> {
    Picker {
        focus,
        stop,
        options,
        chosen,
        on_pick: Rc::new(on_pick),
        placeholder: None,
        steps_from: None,
        opens_dialog: |_| false,
        hint: None,
        refused: None,
        steps: true,
    }
}

/// What an option of a picker does. Empty for an option without a hint
type Hint<'a, T> = Rc<dyn Fn(&T) -> String + 'a>;

/// Why an option of a picker cannot be picked. `None` for an option that
/// can
type Refusal<'a, T> = Rc<dyn Fn(&T) -> Option<String> + 'a>;

/// A pick list's settings until `Element::from` builds the pick list and
/// its stop
pub struct Picker<'a, 'f, T, Message> {
    focus: &'f Focus,
    stop: (Area, Id),
    options: Vec<T>,
    chosen: Option<T>,
    on_pick: Rc<dyn Fn(T) -> Message + 'a>,
    /// What shows while no option is chosen
    placeholder: Option<&'a str>,
    /// The option that ←/→ and Ctrl+wheel step from while none is chosen
    steps_from: Option<T>,
    /// The options that open a file dialog. The arrows step over them
    opens_dialog: fn(&T) -> bool,
    /// What an option does. The open list shows it beside the option.
    /// `None` for a picker without hints
    hint: Option<Hint<'a, T>>,
    /// Why an option cannot be picked. The open list greys such an option
    /// out and shows the reason beside it. `None` for a picker whose every
    /// option can be picked
    refused: Option<Refusal<'a, T>>,
    /// Whether ←/→ step through the options
    steps: bool,
}

impl<'a, T, Message> Picker<'a, '_, T, Message> {
    pub fn placeholder(self, placeholder: &'a str) -> Self {
        Picker {
            placeholder: Some(placeholder),
            ..self
        }
    }

    /// While no option is chosen, ←/→ and Ctrl+wheel step from `option`,
    /// the one the picker shows in the chosen one's place
    pub fn steps_from(self, option: T) -> Self {
        Picker {
            steps_from: Some(option),
            ..self
        }
    }

    pub fn opens_dialog(self, opens_dialog: fn(&T) -> bool) -> Self {
        Picker {
            opens_dialog,
            ..self
        }
    }

    /// `hint` says what an option does. An option whose hint is empty
    /// shows none
    pub fn hint<S: Into<String>>(self, hint: impl Fn(&T) -> S + 'a) -> Self {
        Picker {
            hint: Some(Rc::new(move |option| hint(option).into())),
            ..self
        }
    }

    /// `refused` gives the reason an option cannot be picked, and `None`
    /// for an option that can
    pub fn refused(self, refused: impl Fn(&T) -> Option<String> + 'a) -> Self {
        Picker {
            refused: Some(Rc::new(refused)),
            ..self
        }
    }

    /// ←/→ and Ctrl+wheel leave the choice as it is. Only the picker's open
    /// list picks
    pub fn without_steps(self) -> Self {
        Picker {
            steps: false,
            ..self
        }
    }
}

impl<'a, T, Message> From<Picker<'a, '_, T, Message>> for Element<'a, Message>
where
    T: ToString + PartialEq + Clone + 'a,
    Message: Clone + 'a,
{
    fn from(picker: Picker<'a, '_, T, Message>) -> Self {
        let Picker {
            focus,
            stop: (area, id),
            options,
            chosen,
            on_pick,
            placeholder,
            steps_from,
            opens_dialog,
            hint,
            refused,
            steps,
        } = picker;
        let focus = focus.clone();

        // the labels are cut to the width the picker is laid out at
        responsive(move |size| {
            let room = size.width - theme::PICKER_PADDING.x() - HANDLE_ROOM;
            let fitted = |option: &T| {
                let label = option.to_string();
                Fitted {
                    label: cut_mono(&label, room, theme::text::MONO).unwrap_or(label),
                    option: option.clone(),
                }
            };
            let fitted_options: Vec<Fitted<T>> = options.iter().map(fitted).collect();
            let choices = Choices {
                labels: (fitted_options.iter()).map(|f| f.label.clone()).collect(),
                chosen: (chosen.as_ref())
                    .and_then(|chosen| options.iter().position(|o| o == chosen)),
                steps_from: (steps_from.as_ref())
                    .and_then(|from| options.iter().position(|o| o == from)),
                opens_dialog: options.iter().map(opens_dialog).collect(),
                hints: (hint.as_ref()).map_or_else(Vec::new, |hint| {
                    options.iter().map(|option| hint(option)).collect()
                }),
                refused: (refused.as_ref()).map_or_else(Vec::new, |refused| {
                    options.iter().map(|option| refused(option)).collect()
                }),
                steps,
                on_pick: {
                    let (options, on_pick) = (options.clone(), on_pick.clone());
                    Box::new(move |index| on_pick(options[index].clone()))
                },
            };

            let on_pick = on_pick.clone();
            let shown = chosen.as_ref().map(fitted);
            let mut list = pick_list(fitted_options, shown, move |f: Fitted<T>| on_pick(f.option))
                .width(Fill)
                .font(theme::font::MONO)
                .text_size(theme::text::MONO)
                .padding(theme::PICKER_PADDING)
                .handle(pick_list::Handle::Static(pick_list::Icon {
                    font: theme::font::ICON,
                    code_point: theme::icon::CHEVRON,
                    size: Some(HANDLE_SIZE.into()),
                    line_height: text::LineHeight::default(),
                    shaping: text::Shaping::Basic,
                }))
                .style(theme::pick_list::field);
            if let Some(placeholder) = placeholder {
                let cut = cut_mono(placeholder, room, theme::text::MONO);
                list = list.placeholder(cut.unwrap_or_else(|| placeholder.to_owned()));
            }

            focus.picker(area, id.clone(), list, choices)
        })
        .height(Shrink)
        .into()
    }
}

/// An option of a picker under its label as the picker shows it
#[derive(Debug, Clone)]
struct Fitted<T> {
    option: T,
    label: String,
}

impl<T: PartialEq> PartialEq for Fitted<T> {
    fn eq(&self, other: &Self) -> bool {
        self.option == other.option
    }
}

impl<T> std::fmt::Display for Fitted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}
