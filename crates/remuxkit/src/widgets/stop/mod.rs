use std::any::Any;
use std::time::{Duration, Instant};

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::operation::{self, Focusable, Outcome, focusable};
use iced::advanced::widget::{Id, Operation, Tree, tree};
use iced::advanced::{self, Clipboard, Renderer as _, Shell, Widget, mouse, overlay, renderer};
use iced::keyboard::key::Named;
use iced::keyboard::{self, Key, Modifiers};
use iced::widget::text_input;
use iced::{Color, Event, Length, Rectangle, Renderer, Size, Vector, touch};

use super::press::press_at_middle;
use crate::focus::Area;
use crate::theme::{self, Element, Theme};

mod list;
mod picker;

use list::{ListTree, OpenList};
pub use picker::Choices;
use picker::{Choice, Picker};

/// How long a press counts as the last one. A press that a menu took
/// reaches no stop. An older press must not count in its place
const PRESS_FRESH: Duration = Duration::from_secs(1);

/// How a stop takes its keys
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// A button or a switch. Enter and Space press it
    Control,
    /// A text field. The field takes the typing while it has iced's own
    /// focus. Enter ends the typing, once the field saw the key. In a
    /// field without the typing, Enter gives it back
    Field,
    /// A box that searches a list for what is typed (`combo_box`). Enter and
    /// Space open it, and an open box takes the typing and every key, until
    /// one is picked or Escape closes it
    Search,
    /// A pick list. ←/→ step through the choices of a list that steps.
    /// Enter, Space, Alt+↓ and a press open its list for ↑/↓ and the
    /// pointer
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
    /// Tab passes it by
    pub passed: bool,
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
    /// Tab passes the stop by. Only a press of the pointer goes there
    pub passed: bool,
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
/// list's, in its order. The stop opens a list of its own for the pointer
/// and the keys alike. `list` shows the chosen one, and its own list never
/// opens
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
        steps_from,
        opens_dialog,
        hints,
        refused,
        steps,
        on_pick,
    } = choices;
    let options = (labels.into_iter()).map(|label| Choice { label }).collect();

    Element::new(Stop {
        id,
        area,
        kind: StopKind::Picker,
        flags,
        content: list.into(),
        picker: Some(Picker {
            options,
            chosen,
            steps_from,
            opens_dialog,
            hints,
            refused,
            steps,
            on_pick,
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
    /// The text input of a field or of a search box has iced's focus
    typing: bool,
    /// A pick list's own list is open
    open: bool,
    /// The choice its list marks
    marked: Option<usize>,
    /// A key moved the mark last, and not the pointer
    marked_by_keys: bool,
    /// A press opened the list, and has not given the stop the focus yet.
    /// A press hides the focus in the next build of the window, and places
    /// it on the stop in the one after
    awaits_focus: bool,
    /// A press opened the list, and the window is not built again yet
    opened_since_built: bool,
    /// How far the open list is scrolled, as it was last drawn
    scrolled: f32,
    list: ListTree,
    /// The modifier keys held
    modifiers: Modifiers,
    /// Set when a key that moves the focus reached the stop. The stop takes
    /// no keys until the window is built again
    moving: bool,
}

/// What a stop hands a walk
struct StopMark {
    id: Id,
    area: Area,
    kind: StopKind,
    passed: bool,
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

/// What a `combo_box` keeps of its text input
type SearchInput = text_input::State<<Renderer as advanced::text::Renderer>::Paragraph>;

impl<Message> Stop<'_, Message> {
    /// Walks what is inside the stop with `operation`. A `combo_box` hides
    /// its text input from a walk, so the stop shows it in its place
    fn operate_inside(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let child = &mut tree.children[0];
        let content = self.content.as_widget_mut();
        content.operate(child, layout, renderer, operation);

        if self.kind == StopKind::Search {
            let input = child.children[0].state.downcast_mut::<SearchInput>();
            operation.focusable(Some(&self.id), layout.bounds(), input);
        }
    }

    /// Whether a text input inside the stop has iced's focus
    fn typing(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let mut count = focusable::count();
        self.operate_inside(
            tree,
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
        state.opened_since_built = false;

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
                passed: self.flags.passed,
                pressed_at: tree.state.downcast_ref::<State>().pressed_at,
            };
            operation.custom(Some(&self.id), bounds, &mut mark);
            // so `widgets::reveal` scrolls the ring into view too
            operation.container(Some(&self.id), bounds.expand(theme::FOCUS_RING_GAP));
        }

        operation.traverse(&mut |operation| {
            self.operate_inside(tree, layout, renderer, operation);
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
        // the app gives and takes the typing between two events
        if matches!(self.kind, StopKind::Field) {
            let typing = self.typing(tree, layout, renderer);
            tree.state.downcast_mut::<State>().typing = typing;
        }
        let state = tree.state.downcast_mut::<State>();
        if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) = event {
            state.modifiers = *modifiers;
        }

        if let Event::Mouse(mouse::Event::ButtonPressed(_))
        | Event::Touch(touch::Event::FingerPressed { .. }) = event
        {
            let on_stop = cursor.is_over(layout.bounds());
            state.pressed_at = on_stop.then(Instant::now);
            // a press outside the stop's own list closes it
            let was_open = std::mem::take(&mut state.open);
            let opens = !matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Right | mouse::Button::Middle
                ))
            );
            if let Some(picker) = self.picker.as_ref().filter(|_| on_stop && opens) {
                // the pick list under the stop never sees the press, so its
                // own list stays shut
                state.open = !was_open && !picker.options.is_empty();
                state.marked = picker.chosen;
                state.marked_by_keys = false;
                state.awaits_focus = state.open;
                state.opened_since_built = state.open;
                shell.capture_event();
                shell.request_redraw();
                return;
            }
        }

        // an open list stays open only while the keys reach the stop, or
        // while it awaits the focus its press brings
        match self.flags.takes_keys {
            true if state.opened_since_built => {}
            true => state.awaits_focus = false,
            false if state.awaits_focus => {}
            false => state.open = false,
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
                // Enter gives the field the typing, or takes it back. A
                // field that submits on Enter sees the key before its
                // typing ends. Shift+Enter is the field's alone
                StopKind::Field if plain && enter && !modifiers.shift() => {
                    if !repeat {
                        let child = &mut tree.children[0];
                        let content = self.content.as_widget_mut();
                        match state.typing {
                            true => {
                                content.update(
                                    child, event, layout, cursor, renderer, clipboard, shell,
                                    viewport,
                                );
                                content.operate(
                                    child,
                                    layout,
                                    renderer,
                                    &mut focusable::unfocus::<()>(),
                                );
                            }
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
                // an open box takes the keys itself
                StopKind::Search if plain && (enter || space) && !state.typing => {
                    if !repeat {
                        let mut open = focusable::focus::<()>(self.id.clone());
                        self.operate_inside(tree, layout, renderer, &mut open);
                        tree.state.downcast_mut::<State>().typing = true;
                        // an open box shows what is typed
                        shell.invalidate_layout();
                    }

                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                StopKind::Picker => {
                    if self.pick_by_key(state, key, modifiers, repeat, shell) {
                        shell.capture_event();
                        return;
                    }
                }
                StopKind::Control | StopKind::Field | StopKind::Search | StopKind::Region => {}
            }
        }

        // a closed pick list steps through its choices on Ctrl+wheel. The
        // pick list under the stop never sees the wheel, since its own step
        // would reach a choice that cannot be picked
        if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event
            && let Some(picker) = &self.picker
        {
            let (mouse::ScrollDelta::Lines { y, .. } | mouse::ScrollDelta::Pixels { y, .. }) =
                *delta;
            let steps = picker.steps && !state.open && state.modifiers.command();
            if steps && cursor.is_over(layout.bounds()) && y != 0.0 {
                if let Some(to) = picker.stepped(y < 0.0) {
                    shell.publish((picker.on_pick)(to));
                }

                shell.capture_event();
            }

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

        if matches!(self.kind, StopKind::Field | StopKind::Search) {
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

    /// The ring stands just outside the control. A field or a search box has
    /// no ring while it takes the typing. Its own focus shows then. A pick
    /// list whose list is open has the border of an open one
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

        let state = tree.state.downcast_ref::<State>();
        if self.picker.is_some() && state.open {
            let quad = renderer::Quad {
                bounds: layout.bounds(),
                border: theme::pick_list::open_border(theme),
                ..renderer::Quad::default()
            };
            renderer.fill_quad(quad, Color::TRANSPARENT);
        }

        let typing = state.typing;
        let ringed = match self.kind {
            StopKind::Control | StopKind::Picker => self.flags.ring,
            StopKind::Field | StopKind::Search => self.flags.ring && !typing,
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

    /// A pick list's own list while it is open. Any other stop has its
    /// content's overlay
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
        let Some(picker) = &self.picker else {
            let content = self.content.as_widget_mut();

            return content.overlay(&mut children[0], layout, renderer, viewport, translation);
        };

        let state = state.downcast_mut::<State>();

        state
            .open
            .then(|| OpenList::of(picker, state, layout, translation))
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
            passed: self.passed,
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
