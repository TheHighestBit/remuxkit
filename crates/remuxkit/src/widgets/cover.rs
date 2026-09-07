use iced::mouse;
use iced::widget::canvas::{Canvas, Frame, Geometry, Path, Program, Stroke};
use iced::widget::{container, stack, text};
use iced::{Fill, Point, Rectangle, Renderer};

use crate::theme::{self, Element, Theme};

/// The hatch is a 1px line at 135° repeated every `PITCH` pixels.
const PITCH: f32 = 8.0;

/// Laid over the editing area while its job runs
pub fn cover<'a, Message: 'a>(line: &'static str) -> Element<'a, Message> {
    let panel = container(
        text(line)
            .size(theme::text::HEADING)
            .font(theme::font::UI_SEMIBOLD),
    )
    .padding([20, 28])
    .style(theme::container::cover_panel_text);

    stack![
        Canvas::new(Hatch).width(Fill).height(Fill),
        container(panel).center(Fill),
    ]
    .into()
}

/// A repeating 1px line at 135°
struct Hatch;

impl<Message> Program<Message, Theme> for Hatch {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let (w, h) = (bounds.width, bounds.height);
        let stroke = Stroke::default().with_color(theme.surface).with_width(1.0);

        // every line is x + y = c, clipped to the frame
        let mut c = PITCH;
        while c < w + h {
            let from = Point::new(c.min(w), c - c.min(w));
            let to = Point::new((c - h).max(0.0), c - (c - h).max(0.0));
            frame.stroke(&Path::line(from, to), stroke);
            c += PITCH;
        }

        vec![frame.into_geometry()]
    }
}
