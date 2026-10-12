use iced::Task;
use iced::advanced::widget::operation::scrollable::AbsoluteOffset;
use iced::advanced::widget::operation::{Outcome, Scrollable};
use iced::advanced::widget::{Id, Operation, operate};
use iced::{Rectangle, Vector};

/// Scrolls the innermost scrollable around the container or stop `target`
/// by as little as brings it into view. A target taller than the view
/// shows its top. A target in no scrollable stays as it is
pub fn reveal<T: Send + 'static>(target: impl Into<Id>) -> Task<T> {
    operate(Reveal {
        target: target.into(),
        around: Vec::new(),
        next: None,
        scrollables_met: 0,
        found: None,
    })
}

/// A scrollable as the walk meets it
#[derive(Debug, Clone, Copy)]
struct Scrolled {
    /// How many scrollables the walk met before this one
    index: usize,
    /// The part of its content in view, in layout coordinates
    view: Rectangle,
}

struct Reveal {
    target: Id,
    /// One entry for each widget the walk is inside, outermost first. A
    /// scrollable's entry holds it
    around: Vec<Option<Scrolled>>,
    /// The scrollable whose content the walk enters next
    next: Option<Scrolled>,
    /// How many scrollables the walk has met
    scrollables_met: usize,
    /// The innermost scrollable around the target, and the target's bounds
    found: Option<(Scrolled, Rectangle)>,
}

impl<T: 'static> Operation<T> for Reveal {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        self.around.push(self.next.take());
        operate(self);
        self.around.pop();
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        self.next = Some(Scrolled {
            index: self.scrollables_met,
            view: Rectangle {
                y: bounds.y + translation.y,
                ..bounds
            },
        });
        self.scrollables_met += 1;
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.next = None;
        if id == Some(&self.target)
            && let Some(scrolled) = self.around.iter().rev().find_map(|s| *s)
        {
            self.found = Some((scrolled, bounds));
        }
    }

    fn finish(&self) -> Outcome<T> {
        let Some((scrolled, target)) = self.found else {
            return Outcome::None;
        };
        let dy = scroll_needed(scrolled.view, target);
        if dy == 0.0 {
            return Outcome::None;
        }

        Outcome::Chain(Box::new(ScrollBy {
            index: scrolled.index,
            scrollables_met: 0,
            offset: AbsoluteOffset { x: 0.0, y: dy },
        }))
    }
}

/// Scrolls the scrollable that the walk meets after `index` others
struct ScrollBy {
    index: usize,
    /// How many scrollables the walk has met
    scrollables_met: usize,
    offset: AbsoluteOffset,
}

impl<T> Operation<T> for ScrollBy {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        _translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        if self.scrollables_met == self.index {
            state.scroll_by(self.offset, bounds, content_bounds);
        }

        self.scrollables_met += 1;
    }
}

/// How far the view must move down to hold `target`; negative moves it up
fn scroll_needed(view: Rectangle, target: Rectangle) -> f32 {
    let above = target.y - view.y;
    let below = (target.y + target.height) - (view.y + view.height);

    if above < 0.0 {
        above
    } else if below > 0.0 {
        below.min(above)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use iced::advanced::widget::operation::scrollable::RelativeOffset;

    use super::*;

    fn rect(y: f32, height: f32) -> Rectangle {
        Rectangle {
            x: 0.0,
            y,
            width: 100.0,
            height,
        }
    }

    struct Unscrolled;

    impl Scrollable for Unscrolled {
        fn snap_to(&mut self, _offset: RelativeOffset<Option<f32>>) {}
        fn scroll_to(&mut self, _offset: AbsoluteOffset<Option<f32>>) {}
        fn scroll_by(&mut self, _offset: AbsoluteOffset, _bounds: Rectangle, _content: Rectangle) {}
    }

    #[test]
    fn the_innermost_scrollable_around_the_target_is_the_one_found() {
        let target = Id::new("target");
        let walk = |inside_inner: bool| {
            let mut reveal = Reveal {
                target: target.clone(),
                around: Vec::new(),
                next: None,
                scrollables_met: 0,
                found: None,
            };
            let operation: &mut dyn Operation<()> = &mut reveal;
            operation.scrollable(
                None,
                rect(0.0, 100.0),
                rect(0.0, 900.0),
                Vector::ZERO,
                &mut Unscrolled,
            );
            operation.traverse(&mut |operation| {
                operation.scrollable(
                    None,
                    rect(0.0, 50.0),
                    rect(0.0, 300.0),
                    Vector::ZERO,
                    &mut Unscrolled,
                );
                operation.traverse(&mut |operation| {
                    if inside_inner {
                        operation.container(Some(&target), rect(80.0, 10.0));
                    }
                });
                if !inside_inner {
                    operation.container(Some(&target), rect(500.0, 10.0));
                }
            });
            reveal.found.map(|(scrolled, _)| scrolled.index)
        };

        assert_eq!(walk(true), Some(1), "the inner list");
        assert_eq!(walk(false), Some(0), "beside the inner list, the outer one");
    }

    #[test]
    fn the_view_moves_as_little_as_it_can() {
        let view = rect(100.0, 400.0);
        assert_eq!(scroll_needed(view, rect(200.0, 50.0)), 0.0, "in view");
        assert_eq!(scroll_needed(view, rect(80.0, 50.0)), -20.0, "above");
        assert_eq!(scroll_needed(view, rect(480.0, 50.0)), 30.0, "below");
        assert_eq!(
            scroll_needed(view, rect(450.0, 900.0)),
            350.0,
            "taller than the view: its top"
        );
    }
}
