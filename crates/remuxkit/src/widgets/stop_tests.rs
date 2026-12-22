use iced::advanced::clipboard;
use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Id, Tree};
use iced::advanced::{Shell, mouse};
use iced::keyboard::key::Named;
use iced::keyboard::{self, Key, Location, Modifiers, key};
use iced::widget::{button, pick_list, text, text_input, toggler};
use iced::{Event, Font, Pixels, Point, Rectangle, Renderer, Size, Vector};

use super::stop::{Choices, StopFlags, StopKind, picker_stop, stop};
use crate::focus::Area;
use crate::theme::Element;

/// A stop laid out on its own, which takes events as the window would
/// hand them to it
struct Lone<M: 'static> {
    element: Element<'static, M>,
    tree: Tree,
    node: layout::Node,
    renderer: Renderer,
}

impl<M: 'static> Lone<M> {
    fn new(element: Element<'static, M>) -> Lone<M> {
        let mut element = element;
        let renderer =
            Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::default(), Pixels(14.0)));
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);

        Lone {
            element,
            tree,
            node,
            renderer,
        }
    }

    /// The messages `named` sends, and whether the stop took it
    fn key(&mut self, named: Named, modifiers: Modifiers) -> (Vec<M>, bool) {
        self.send(Key::Named(named), modifiers, None)
    }

    /// The messages that typing `c` sends, and whether a widget took it
    fn type_char(&mut self, c: &str) -> (Vec<M>, bool) {
        self.send(Key::Character(c.into()), Modifiers::empty(), Some(c))
    }

    fn send(&mut self, key: Key, modifiers: Modifiers, text: Option<&str>) -> (Vec<M>, bool) {
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            location: Location::Standard,
            modifiers,
            text: text.map(Into::into),
            repeat: false,
        });

        self.update(&event, mouse::Cursor::Unavailable)
    }

    /// The messages Ctrl+wheel over the middle of the stop sends, and
    /// whether a widget took it
    fn command_wheel(&mut self) -> (Vec<M>, bool) {
        let command = keyboard::Event::ModifiersChanged(Modifiers::COMMAND);
        let _ = self.update(&Event::Keyboard(command), mouse::Cursor::Unavailable);
        let down = mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 };
        let wheel = Event::Mouse(mouse::Event::WheelScrolled { delta: down });
        let middle = self.node.bounds().center();

        self.update(&wheel, mouse::Cursor::Available(middle))
    }

    /// The messages `event` sends, and whether a widget took it
    fn update(&mut self, event: &Event, cursor: mouse::Cursor) -> (Vec<M>, bool) {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 100.0));
        self.element.as_widget_mut().update(
            &mut self.tree,
            event,
            Layout::new(&self.node),
            cursor,
            &self.renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        let captured = shell.is_event_captured();

        (messages, captured)
    }

    fn press(&mut self, named: Named) -> (Vec<M>, bool) {
        self.key(named, Modifiers::empty())
    }

    /// The messages `event` sends with the pointer at `at`, handed on as
    /// the window does. The stop's open list gets it first. The stop gets
    /// it unless the list took it, and without the pointer where the list
    /// has it
    fn window_event(&mut self, event: &Event, at: Point) -> Vec<M> {
        let cursor = mouse::Cursor::Available(at);
        let mut messages = Vec::new();
        let (took_it, has_pointer) = self.list_event(event, cursor, &mut messages);
        if took_it {
            return messages;
        }

        let cursor = match has_pointer {
            true => mouse::Cursor::Unavailable,
            false => cursor,
        };
        messages.extend(self.update(event, cursor).0);

        messages
    }

    /// Hands `event` to the stop's open list, which sends `messages`.
    /// Returns whether the list took the event, and whether it has the
    /// pointer. Both are false while the list is closed
    fn list_event(
        &mut self,
        event: &Event,
        cursor: mouse::Cursor,
        messages: &mut Vec<M>,
    ) -> (bool, bool) {
        let viewport = Rectangle::with_size(WINDOW);
        let list = self.element.as_widget_mut().overlay(
            &mut self.tree,
            Layout::new(&self.node),
            &self.renderer,
            &viewport,
            Vector::ZERO,
        );
        let Some(mut list) = list else {
            return (false, false);
        };

        let node = list.as_overlay_mut().layout(&self.renderer, WINDOW);
        let mut shell = Shell::new(messages);
        list.as_overlay_mut().update(
            event,
            Layout::new(&node),
            cursor,
            &self.renderer,
            &mut clipboard::Null,
            &mut shell,
        );
        let interaction =
            (list.as_overlay()).mouse_interaction(Layout::new(&node), cursor, &self.renderer);

        (
            shell.is_event_captured(),
            interaction != mouse::Interaction::None,
        )
    }

    /// The middle of row `row` of the stop's open list, which has `count`
    /// rows. `None` while the list is closed
    fn row_middle(&mut self, row: usize, count: usize) -> Option<Point> {
        let viewport = Rectangle::with_size(WINDOW);
        let mut list = self.element.as_widget_mut().overlay(
            &mut self.tree,
            Layout::new(&self.node),
            &self.renderer,
            &viewport,
            Vector::ZERO,
        )?;
        let node = list.as_overlay_mut().layout(&self.renderer, WINDOW);
        let rows = Layout::new(&node).children().next()?;
        let rows = rows.children().next()?.bounds();
        let height = rows.height / count as f32;

        Some(Point::new(
            rows.center_x(),
            rows.y + height * (row as f32 + 0.5),
        ))
    }

    /// Builds the stop again, as the window does after its messages
    fn redraw(&mut self) {
        self.element.as_widget().diff(&mut self.tree);
    }
}

/// The window a stop's list opens in
const WINDOW: Size = Size::new(400.0, 400.0);

fn flags(holds: bool) -> StopFlags {
    StopFlags {
        takes_keys: holds,
        ring: holds,
        listed: true,
        passed: false,
        region_ring: false,
    }
}

fn control<M: Clone + 'static>(holds: bool, content: Element<'static, M>) -> Lone<M> {
    let id = Id::new("control");
    Lone::new(stop(
        id,
        Area::Right,
        StopKind::Control,
        flags(holds),
        content,
    ))
}

#[test]
fn space_and_enter_press_a_control_that_holds_the_focus() {
    let switch = || toggler(false).on_toggle(|on| on).into();
    assert_eq!(
        control(true, switch()).press(Named::Space),
        (vec![true], true)
    );
    assert_eq!(
        control(false, switch()).press(Named::Space),
        (vec![], false)
    );

    // through the tooltip a hint puts around it
    let hinted = crate::widgets::hinted(button(text("go")).on_press(7), "go");
    assert_eq!(control(true, hinted).press(Named::Enter), (vec![7], true));
    let disabled = button(text("go")).into();
    assert_eq!(
        control::<i32>(true, disabled).press(Named::Enter),
        (vec![], true),
        "a disabled button takes the key and does nothing"
    );
    assert_eq!(
        control(true, switch()).key(Named::Enter, Modifiers::CTRL),
        (vec![], false),
        "Ctrl+Enter is the window's"
    );
}

#[test]
fn a_key_that_moves_the_focus_stops_the_keys_until_the_next_drawing() {
    let mut switch = control(true, toggler(false).on_toggle(|on| on).into());
    assert_eq!(switch.press(Named::Tab), (vec![], false));
    assert_eq!(
        switch.press(Named::Space),
        (vec![], false),
        "the focus is on its way elsewhere"
    );
    switch.redraw();
    assert_eq!(switch.press(Named::Space), (vec![true], true));
}

#[test]
fn enter_gives_a_field_its_typing_back() {
    let id = Id::new("field");
    let input = text_input("", "").id(id.clone()).on_input(|typed| typed);
    let mut field = Lone::new(stop(id, Area::Right, StopKind::Field, flags(true), input));
    assert_eq!(field.type_char("4"), (vec![], false), "not typing yet");
    assert_eq!(field.press(Named::Enter), (vec![], true));
    assert_eq!(field.type_char("4"), (vec!["4".to_owned()], true));
}

#[test]
fn a_picker_with_nothing_chosen_steps_from_the_choice_it_shows() {
    let choices = |steps_from| Choices {
        labels: vec!["a".into(), "b".into(), "c".into()],
        chosen: None,
        steps_from,
        opens_dialog: Vec::new(),
        hints: Vec::new(),
        refused: Vec::new(),
        steps: true,
        on_pick: Box::new(|index| index),
    };
    let picker = |steps_from| {
        let id = Id::new("picker");
        Lone::new(picker_stop(
            id,
            Area::Right,
            flags(true),
            text("b"),
            choices(steps_from),
        ))
    };

    assert_eq!(picker(Some(1)).press(Named::ArrowRight), (vec![2], true));
    assert_eq!(picker(Some(1)).press(Named::ArrowLeft), (vec![0], true));
    assert_eq!(
        picker(Some(2)).press(Named::ArrowRight),
        (vec![], true),
        "nothing past the last"
    );
    // a picker that shows no choice steps from either end
    assert_eq!(picker(None).press(Named::ArrowRight), (vec![0], true));
    assert_eq!(picker(None).press(Named::ArrowLeft), (vec![2], true));
}

#[test]
fn enter_in_a_field_that_submits_does_so_and_ends_the_typing() {
    let id = Id::new("field");
    let input = text_input("", "")
        .id(id.clone())
        .on_input(|typed| typed)
        .on_submit("submitted".to_owned());
    let mut field = Lone::new(stop(id, Area::Right, StopKind::Field, flags(true), input));
    assert_eq!(field.press(Named::Enter), (vec![], true), "the typing");

    let submitted = vec!["submitted".to_owned()];
    assert_eq!(field.press(Named::Enter), (submitted.clone(), true));
    assert_eq!(field.type_char("4"), (vec![], false), "the typing ended");

    // Shift+Enter is the field's alone, and the typing goes on
    assert_eq!(field.press(Named::Enter), (vec![], true));
    assert_eq!(field.key(Named::Enter, Modifiers::SHIFT), (submitted, true));
    assert_eq!(field.type_char("4"), (vec!["4".to_owned()], true));
}

#[test]
fn a_picker_steps_opens_marks_and_picks() {
    let choices = Choices {
        labels: vec!["a".into(), "file…".into(), "c".into()],
        chosen: Some(0),
        steps_from: None,
        opens_dialog: vec![false, true, false],
        hints: Vec::new(),
        refused: Vec::new(),
        steps: true,
        on_pick: Box::new(|index| index),
    };
    let id = Id::new("picker");
    let mut picker = Lone::new(picker_stop(
        id,
        Area::Right,
        flags(true),
        text("a"),
        choices,
    ));

    assert_eq!(
        picker.press(Named::ArrowRight),
        (vec![2], true),
        "past the dialog"
    );
    assert_eq!(
        picker.press(Named::ArrowDown),
        (vec![], false),
        "the focus moves"
    );
    picker.redraw();
    assert_eq!(picker.press(Named::Enter), (vec![], true), "opens");
    assert_eq!(picker.press(Named::ArrowDown), (vec![], true));
    assert_eq!(
        picker.press(Named::Enter),
        (vec![1], true),
        "the list reaches it"
    );
    assert_eq!(
        picker.press(Named::ArrowDown),
        (vec![], false),
        "closed again"
    );
    picker.redraw();
    assert_eq!(picker.press(Named::Space), (vec![], true));
    assert_eq!(picker.press(Named::Escape), (vec![], true), "closes");
}

#[test]
fn a_picker_without_steps_picks_from_its_open_list_alone() {
    let choices = Choices {
        labels: vec!["a".into(), "b".into()],
        chosen: Some(0),
        steps_from: None,
        opens_dialog: vec![false, false],
        hints: Vec::new(),
        refused: Vec::new(),
        steps: false,
        on_pick: Box::new(|index| index),
    };
    let id = Id::new("picker");
    let mut picker = Lone::new(picker_stop(
        id,
        Area::Right,
        flags(true),
        text("a"),
        choices,
    ));

    let nothing_picked = "taken, and nothing picked";
    assert_eq!(
        picker.press(Named::ArrowRight),
        (vec![], true),
        "{nothing_picked}"
    );
    assert_eq!(
        picker.press(Named::ArrowLeft),
        (vec![], true),
        "{nothing_picked}"
    );
    assert_eq!(picker.press(Named::Enter), (vec![], true), "opens");
    assert_eq!(picker.press(Named::ArrowDown), (vec![], true));
    assert_eq!(picker.press(Named::Enter), (vec![1], true));
}

#[test]
fn ctrl_wheel_steps_only_a_picker_that_steps() {
    let wheeled = |steps: bool| {
        let choices = Choices {
            labels: vec!["a".into(), "b".into()],
            chosen: Some(0),
            steps_from: None,
            opens_dialog: vec![false, false],
            hints: Vec::new(),
            refused: Vec::new(),
            steps,
            on_pick: Box::new(|index| index),
        };
        let list = pick_list(["a", "b"], Some("a"), |picked| usize::from(picked == "b"));
        let id = Id::new("picker");
        let mut picker = Lone::new(picker_stop(id, Area::Right, flags(true), list, choices));
        picker.command_wheel()
    };

    assert_eq!(wheeled(true), (vec![1], true));
    // the pane under the list scrolls instead
    assert_eq!(wheeled(false), (vec![], false));
}

/// A picker of `a`, `b` and `c` that shows `a`, where `b` cannot be
/// picked. It sends the place of a picked choice
fn picker_that_refuses_b(holds: bool) -> Lone<usize> {
    let choices = Choices {
        labels: vec!["a".into(), "b".into(), "c".into()],
        chosen: Some(0),
        steps_from: None,
        opens_dialog: vec![false; 3],
        hints: Vec::new(),
        refused: vec![None, Some("an old driver".to_owned()), None],
        steps: true,
        on_pick: Box::new(|index| index),
    };
    let id = Id::new("picker");

    Lone::new(picker_stop(
        id,
        Area::Right,
        flags(holds),
        text("a"),
        choices,
    ))
}

#[test]
fn the_keys_pass_over_a_choice_that_cannot_be_picked_and_never_pick_it() {
    let mut picker = picker_that_refuses_b(true);
    assert_eq!(picker.press(Named::ArrowRight), (vec![2], true));
    assert_eq!(picker.command_wheel(), (vec![2], true));

    assert_eq!(picker.press(Named::Enter), (vec![], true), "opens");
    assert_eq!(picker.press(Named::ArrowDown), (vec![], true), "marks b");
    assert_eq!(picker.press(Named::Enter), (vec![], true), "picks nothing");
    assert_eq!(
        picker.press(Named::ArrowDown),
        (vec![], true),
        "the list is still open, and the mark moves on"
    );
    assert_eq!(picker.press(Named::Enter), (vec![2], true));
}

#[test]
fn a_press_opens_a_pickers_list_and_a_press_on_a_choice_picks_it() {
    let mut picker = picker_that_refuses_b(false);
    let on_picker = picker.node.bounds().center();
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let nothing: [usize; 0] = [];
    assert_eq!(picker.window_event(&press, on_picker), nothing, "opens");

    // the focus reaches the stop two builds of the window after the press
    let moved = Event::Mouse(mouse::Event::CursorMoved {
        position: on_picker,
    });
    picker.redraw();
    picker.window_event(&moved, on_picker);
    let on_c = picker.row_middle(2, 3).expect("the list stays open");
    assert_eq!(picker.window_event(&press, on_c), [2]);
    assert_eq!(picker.row_middle(0, 3), None, "the pick closes the list");

    picker.window_event(&press, on_picker);
    let on_b = picker.row_middle(1, 3).expect("the list is open again");
    assert_eq!(
        picker.window_event(&press, on_b),
        nothing,
        "b is not picked"
    );
    assert!(picker.row_middle(1, 3).is_some(), "and the list stays open");

    picker.window_event(&press, on_picker);
    assert_eq!(
        picker.row_middle(0, 3),
        None,
        "a press on the picker closes it"
    );
}
