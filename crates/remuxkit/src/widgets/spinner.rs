use std::f32::consts::TAU;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use iced::widget::canvas::{self, Canvas, Frame, Geometry, LineCap, Path, Program, Stroke};
use iced::{Event, Radians, Rectangle, Renderer, mouse, window};

use crate::theme::{Element, Theme};

/// Every animation takes its phase from this one instant, so whatever
/// moves on screen moves in step, and a rebuilt widget picks up where
/// the old one was
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The pace of an animation, about 60 frames a second
const FRAME: Duration = Duration::from_millis(16);

/// One turn of the spinner
const TURN: Duration = Duration::from_millis(1100);
/// The arc growing and shrinking back
const BREATH: Duration = Duration::from_millis(1700);

/// A canvas program's state while it animates
#[derive(Debug, Default)]
pub struct Clock(Option<Instant>);

impl Clock {
    /// Take each redraw's time and ask for the next frame
    pub fn tick<Message>(&mut self, event: &Event) -> Option<canvas::Action<Message>> {
        match event {
            Event::Window(window::Event::RedrawRequested(now)) => {
                self.0 = Some(*now);
                Some(canvas::Action::request_redraw_at(*now + FRAME))
            }
            _ => None,
        }
    }

    /// How far into a cycle of `period` the frame is, from 0 up to 1
    pub fn phase(&self, period: Duration) -> f32 {
        let elapsed = self
            .0
            .map_or(Duration::ZERO, |now| now.saturating_duration_since(*EPOCH));
        (elapsed.as_secs_f32() / period.as_secs_f32()).fract()
    }
}

/// A ring `size` wide. `busy` sets an arc turning on it; without, the
/// ring stands still: the work has not started
pub fn spinner<'a, Message: 'a>(size: f32, busy: bool) -> Element<'a, Message> {
    Canvas::new(Spinner { busy })
        .width(size)
        .height(size)
        .into()
}

struct Spinner {
    busy: bool,
}

impl<Message> Program<Message, Theme> for Spinner {
    type State = Clock;

    fn update(
        &self,
        clock: &mut Clock,
        event: &Event,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        self.busy.then(|| clock.tick(event)).flatten()
    }

    fn draw(
        &self,
        clock: &Clock,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let width = (bounds.width / 7.0).max(1.5);
        let center = frame.center();
        let radius = (bounds.width.min(bounds.height) - width) / 2.0;

        let ring = Stroke::default().with_color(theme.border).with_width(width);
        frame.stroke(&Path::circle(center, radius), ring);

        if self.busy {
            let start = clock.phase(TURN) * TAU;
            // between a sixth and a half of the ring
            let sweep = (1.0 / 3.0 + (clock.phase(BREATH) * TAU).sin() / 6.0) * TAU;
            let arc = Path::new(|p| {
                p.arc(canvas::path::Arc {
                    center,
                    radius,
                    start_angle: Radians(start),
                    end_angle: Radians(start + sweep),
                });
            });
            let stroke = Stroke::default()
                .with_color(theme.accent)
                .with_width(width)
                .with_line_cap(LineCap::Round);
            frame.stroke(&arc, stroke);
        }

        vec![frame.into_geometry()]
    }
}
