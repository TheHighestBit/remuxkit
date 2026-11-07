use std::any::Any;
use std::time::{Duration, Instant};

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::operation::{self, Focusable, Outcome, focusable};
use iced::advanced::widget::{Id, Operation, Tree, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, overlay, renderer};
use iced::keyboard::key::Named;
use iced::keyboard::{self, Key, Modifiers};
use iced::widget::overlay::menu;
use iced::{Color, Event, Length, Rectangle, Renderer, Size, Vector, touch};

use super::press::press_at_middle;
use crate::focus::Area;
use crate::theme::{self, Element, Theme};

mod picker;

pub use picker::Choices;
use picker::{Choice, OpensBelow, Picker, picker_key};

/// How long a press counts as the last one. A press that a menu took
/// reaches no stop. An older press must not count in its place
const PRESS_FRESH: Duration = Duration::from_secs(1);

/// How a stop takes its keys
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// A button or a switch. Enter and Space press it
    Control,
    /// A text field. The field takes the typing while it has iced's own
    /// focus. Enter gives that focus back after Escape took it
    Field,
    /// A pick list. ←/→ step through the choices of a list that steps.
    /// Enter, Space and Alt+↓ open its list for ↑/↓
    Picker,
    /// A part of the window with keys of its own, which the app routes. It
    /// draws its ring only with `StopFlags::region_ring`, since its rows
    /// show the focus
    Region,
}

/// A stop as a walk of the window finds it
#[derive(Debug, Clone, PartialEq)]
pub struct DrawnStop {
    pub id: Id,
    pub area: Area,
    pub kind: StopKind,
    /// The stop's place among the stops of its area, in the order they are
    /// drawn
    pub place: usize,
}

/// The window's stops, as a walk finds them
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StopWalk {
    /// The stops in the order they are drawn
    pub stops: Vec<DrawnStop>,
    /// A text input has iced's focus, so it takes the typing
    pub typing: bool,
}

/// How a stop draws and takes keys
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopFlags {
    /// The stop holds the focus, and keys reach it
    pub takes_keys: bool,
    /// The stop holds the focus, and the focus shows
    pub ring: bool,
    /// The walks find the stop. A disabled control is left out
    pub listed: bool,
    /// A region draws the ring itself, as none of its rows shows the focus
    pub region_ring: bool,
}

/// A control, a field or a region that the keys can reach as stop `id`
pub fn stop<'a, Message: 'a>(
    id: Id,
    area: Area,
    kind: StopKind,
    flags: StopFlags,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Stop {
        id,
        area,
        kind,
        flags,
        content: content.into(),
        picker: None,
    })
}

/// A pick list that the keys can reach as stop `id`. `choices` are the
/// list's, in its order
pub fn picker_stop<'a, Message: 'a>(
    id: Id,
    area: Area,
    flags: StopFlags,
    list: impl Into<Element<'a, Message>>,
    choices: Choices<'a, Message>,
) -> Element<'a, Message> {
    let Choices {
        labels,
        chosen,
        opens_dialog,
        hints,
        steps,
        on_pick,
    } = choices;
    let options = (labels.into_iter().enumerate())
        .map(|(index, label)| Choice { index, label })
        .collect();

    Element::new(Stop {
        id,
        area,
        kind: StopKind::Picker,
        flags,
        content: list.into(),
        picker: Some(Picker {
            options,
            chosen,
            opens_dialog,
            hints,
            steps,
            on_pick,
            menu_class: <Theme as menu::Catalog>::default(),
        }),
    })
}

struct Stop<'a, Message> {
    id: Id,
    area: Area,
    kind: StopKind,
    flags: StopFlags,
    content: Element<'a, Message>,
    /// What a pick list's keys pick from
    picker: Option<Picker<'a, Message>>,
}

#[derive(Debug, Default)]
struct State {
    /// The stop the state belongs to. A tree diff can hand the state of one
    /// stop to another, and it then starts over
    id: Option<Id>,
    /// When the last press of the pointer landed on the stop
    pressed_at: Option<Instant>,
    /// A field's text input has iced's focus
    typing: bool,
    /// A pick list's own list is open
    open: bool,
    /// The choice its list marks
    marked: Option<usize>,
    /// Set when a key that moves the focus reached the stop. The stop takes
    /// no keys until the window is built again
    moving: bool,
    menu: menu::State,
}

/// What a stop hands a walk
struct StopMark {
    id: Id,
    area: Area,
    kind: StopKind,
    pressed_at: Option<Instant>,
}

/// Whether `key` moves the focus away from a stop of `kind`. ↑ and ↓ mark
/// the choices of an open list instead
fn moves_focus(key: &Key, modifiers: Modifiers, kind: StopKind, open: bool) -> bool {
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return false;
    }

    match key.as_ref() {
        Key::Named(Named::Tab | Named::Escape) => true,
        Key::Named(Named::ArrowUp | Named::ArrowDown) => kind != StopKind::Region && !open,
        _ => false,
    }
}

impl<Message> Stop<'_, Message> {
    /// Whether a text input inside the stop has iced's focus
    fn typing(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let mut count = focusable::count();
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut operation::black_box(&mut count),
        );

        matches!(
            count.finish(),
            Outcome::Some(focusable::Count {
                focused: Some(_),
                ..
            })
        )
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Stop<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State {
            id: Some(self.id.clone()),
            ..State::default()
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    /// A state that comes from another stop starts over. The stop takes
    /// keys again once it is drawn
    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        if state.id.as_ref() != Some(&self.id) {
            *state = State {
                id: Some(self.id.clone()),
                ..State::default()
            };
        }

        state.moving = false;

        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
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
        if self.flags.listed {
            let bounds = layout.bounds();
            let mut mark = StopMark {
                id: self.id.clone(),
                area: self.area,
                kind: self.kind,
                pressed_at: tree.state.downcast_ref::<State>().pressed_at,
            };
            operation.custom(Some(&self.id), bounds, &mut mark);
            // so `widgets::reveal` scrolls the ring into view too
            operation.container(Some(&self.id), bounds.expand(theme::FOCUS_RING_GAP));
        }

        operation.traverse(&mut |operation| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                operation,
            );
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
        let state = tree.state.downcast_mut::<State>();
        if let Event::Mouse(mouse::Event::ButtonPressed(_))
        | Event::Touch(touch::Event::FingerPressed { .. }) = event
        {
            state.pressed_at = cursor.is_over(layout.bounds()).then(Instant::now);
            // a press outside the stop's own list closes it
            state.open = false;
        }

        // a list opened by the keys stays open only while they reach it
        if !self.flags.takes_keys {
            state.open = false;
        }

        let key = match event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat,
                ..
            }) if self.flags.takes_keys && !state.moving => Some((key, *modifiers, *repeat)),
            _ => None,
        };
        if let Some((key, modifiers, repeat)) = key {
            let plain = !(modifiers.control() || modifiers.alt() || modifiers.logo());
            let enter = key.as_ref() == Key::Named(Named::Enter);
            let space = key.as_ref() == Key::Named(Named::Space);
            match self.kind {
                // a held key presses once
                StopKind::Control if plain && (enter || space) => {
                    if !repeat {
                        let (content, child) = (&mut self.content, &mut tree.children[0]);
                        press_at_middle(
                            content, child, layout, renderer, clipboard, shell, viewport,
                        );
                    }

                    shell.capture_event();
                    return;
                }
                // Enter gives the field the typing, or takes it back
                StopKind::Field if plain && enter => {
                    if !repeat {
                        let child = &mut tree.children[0];
                        let content = self.content.as_widget_mut();
                        match state.typing {
                            true => content.operate(
                                child,
                                layout,
                                renderer,
                                &mut focusable::unfocus::<()>(),
                            ),
                            false => content.operate(
                                child,
                                layout,
                                renderer,
                                &mut focusable::focus::<()>(self.id.clone()),
                            ),
                        }
                        state.typing = !state.typing;
                    }

                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                StopKind::Picker => {
                    let escape = key.as_ref() == Key::Named(Named::Escape);
                    if picker_key(key, modifiers, true).is_some()
                        && self.close_pointer_list(tree, layout, renderer, clipboard, viewport)
                    {
                        let state = tree.state.downcast_mut::<State>();
                        // Escape closes that list. Another key carries on in
                        // the keys' own list, which Enter and Space open
                        if !escape {
                            state.open = true;
                            state.marked = self.picker.as_ref().and_then(|p| p.chosen).or(Some(0));
                        }

                        if escape || enter || space {
                            shell.capture_event();
                            shell.request_redraw();
                            return;
                        }
                    }

                    let state = tree.state.downcast_mut::<State>();
                    if self.pick_by_key(state, key, modifiers, repeat, shell) {
                        shell.capture_event();
                        return;
                    }
                }
                StopKind::Control | StopKind::Field | StopKind::Region => {}
            }
        }

        // a closed pick list steps through its options on Ctrl+wheel
        let wheel = matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. }));
        if wheel && self.picker.as_ref().is_some_and(|picker| !picker.steps) {
            return;
        }

        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );

        let state = tree.state.downcast_mut::<State>();
        if let Some((key, modifiers, _)) = key
            && !shell.is_event_captured()
            && moves_focus(key, modifiers, self.kind, state.open)
        {
            state.moving = true;
        }

        if self.kind == StopKind::Field {
            let typing = self.typing(tree, layout, renderer);
            tree.state.downcast_mut::<State>().typing = typing;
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
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    /// The ring stands just outside the control. A field has no ring while
    /// it takes the typing. Its own focus shows then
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
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );

        let typing = tree.state.downcast_ref::<State>().typing;
        let ringed = match self.kind {
            StopKind::Control | StopKind::Picker => self.flags.ring,
            StopKind::Field => self.flags.ring && !typing,
            StopKind::Region => self.flags.ring && self.flags.region_ring,
        };
        if ringed {
            let quad = renderer::Quad {
                bounds: layout.bounds().expand(theme::FOCUS_RING_GAP),
                border: theme::container::focus_ring(theme),
                ..renderer::Quad::default()
            };
            renderer.fill_quad(quad, Color::TRANSPARENT);
        }
    }

    /// A pick list's own list while the keys opened it, else the content's
    /// overlay. A pick list's list opens below it wherever it fits there.
    /// The hints of its choices show beside it
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let Tree {
            state, children, ..
        } = tree;
        let state = state.downcast_mut::<State>();
        let (list, picker, marked) = match &self.picker {
            Some(picker) if state.open && self.flags.takes_keys => {
                let marked = state.marked;
                let list = Self::keys_list(picker, state, layout, viewport, translation);
                (list, picker, marked)
            }
            picker => {
                let content = self.content.as_widget_mut();
                let overlay =
                    content.overlay(&mut children[0], layout, renderer, viewport, translation);
                let Some(picker) = picker else {
                    return overlay;
                };

                (overlay?, picker, None)
            }
        };
        let choices = picker.options.len();

        Some(OpensBelow::wrap(
            list,
            layout,
            translation,
            choices,
            &picker.hints,
            marked,
        ))
    }
}

/// Counts the stops of each area as a walk meets them
#[derive(Default)]
struct AreaPlaces(Vec<(Area, usize)>);

impl AreaPlaces {
    /// The next place in `area`
    fn next(&mut self, area: Area) -> usize {
        match self.0.iter_mut().find(|(a, _)| *a == area) {
            Some((_, n)) => {
                *n += 1;
                *n - 1
            }
            None => {
                self.0.push((area, 1));
                0
            }
        }
    }
}

impl StopMark {
    fn drawn(&self, place: usize) -> DrawnStop {
        DrawnStop {
            id: self.id.clone(),
            area: self.area,
            kind: self.kind,
            place,
        }
    }
}

/// Lists the window's stops in the order they are drawn, and whether a text
/// input takes the typing
pub fn stops() -> impl Operation<StopWalk> {
    #[derive(Default)]
    struct Walk {
        found: StopWalk,
        places: AreaPlaces,
    }

    impl Operation<StopWalk> for Walk {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<StopWalk>)) {
            operate(self);
        }

        fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
            if let Some(mark) = state.downcast_ref::<StopMark>() {
                let place = self.places.next(mark.area);
                self.found.stops.push(mark.drawn(place));
            }
        }

        fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
            self.found.typing |= state.is_focused();
        }

        fn finish(&self) -> Outcome<StopWalk> {
            Outcome::Some(self.found.clone())
        }
    }

    Walk::default()
}

/// Finds the stop that the pointer's last press landed on, if it was
/// pressed just now. The innermost one wins, so a control in a region is
/// found over its region
pub fn pressed() -> impl Operation<Option<DrawnStop>> {
    struct Pressed {
        found: Option<(DrawnStop, Instant)>,
        places: AreaPlaces,
        now: Instant,
    }

    impl Operation<Option<DrawnStop>> for Pressed {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Option<DrawnStop>>)) {
            operate(self);
        }

        fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
            let Some(mark) = state.downcast_ref::<StopMark>() else {
                return;
            };
            let place = self.places.next(mark.area);
            let fresh = |at: &Instant| self.now.duration_since(*at) < PRESS_FRESH;
            let Some(at) = mark.pressed_at.filter(fresh) else {
                return;
            };

            // a later press, or an inner stop pressed with its region
            if self.found.as_ref().is_none_or(|(_, found)| at >= *found) {
                self.found = Some((mark.drawn(place), at));
            }
        }

        fn finish(&self) -> Outcome<Option<DrawnStop>> {
            Outcome::Some(self.found.as_ref().map(|(drawn, _)| drawn.clone()))
        }
    }

    Pressed {
        found: None,
        places: AreaPlaces::default(),
        now: Instant::now(),
    }
}
