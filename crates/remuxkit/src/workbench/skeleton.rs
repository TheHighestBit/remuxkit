use std::time::Duration;

use iced::widget::canvas::{self, Canvas, Frame, Geometry, Path, Program, gradient};
use iced::widget::{column, responsive};
use iced::{Color, Event, Fill, Point, Rectangle, Renderer, Size, Vector, mouse};
use remuxkit_core::probe::TrackKind;

use super::Message;
use super::rows::{
    EXTRACT, FLAGS, FORMAT_LEAST, GAP, GROUP_HEIGHT, HANDLE, LANG, NAME_X, OP, OUT,
    OptionalColumns, ROW_PAD, SIZE, SIZE_INSET,
};
use super::tracks::column_labels;
use crate::theme::{self, Element, Theme};
use crate::widgets::Clock;

/// A track row's height with its hairline, as the table lays it out
const ROW: f32 = 41.0;
/// A group row's
const GROUP: f32 = GROUP_HEIGHT + 1.0;
/// A block standing in for a line of text
const LINE: f32 = 10.0;

/// The rows before the subtitles fill the rest
const SECTIONS: [(TrackKind, usize); 3] = [
    (TrackKind::Video, 1),
    (TrackKind::Audio, 3),
    (TrackKind::Subtitle, usize::MAX),
];
/// How much of its column each row's text takes, so no two neighbours
/// look alike
const SHAPES: [f32; 7] = [0.92, 0.61, 0.78, 0.55, 1.0, 0.68, 0.84];

/// One pass of the shimmer and the rest before the next
const SWEEP: Duration = Duration::from_millis(2000);
/// The part of [`SWEEP`] the band spends crossing
const CROSSING: f32 = 0.7;
/// Half the band's width
const BAND: f32 = 180.0;
/// The band's lean off the vertical, in radians
const LEAN: f32 = 0.26;

/// The track table's outline while the probe is out: the column labels
/// over group and track rows of blocks, where the columns will be. While
/// `busy`, a band of light sweeps over the blocks; without, they wait at
/// half strength
pub(super) fn skeleton<'a>(busy: bool) -> Element<'a, Message> {
    responsive(move |size| {
        let columns = OptionalColumns::new(size.width, false, None);
        column![
            column_labels(columns),
            Canvas::new(Skeleton {
                busy,
                compact: columns.compact
            })
            .width(Fill)
            .height(Fill),
        ]
        .into()
    })
    .into()
}

struct Skeleton {
    busy: bool,
    compact: bool,
}

impl Program<Message, Theme> for Skeleton {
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
        let Size { width, height } = bounds.size();
        let columns = Columns::new(width, self.compact);
        let mut paint = Paint {
            frame: &mut frame,
            band: self.busy.then(|| band(clock.phase(SWEEP), bounds.size())),
            light: theme.text_dim,
            strength: if self.busy { 1.0 } else { 0.5 },
            fade: 1.0,
        };

        let mut y = 0.0;
        let mut n = 0;
        'sections: for (kind, rows) in SECTIONS {
            if y >= height {
                break;
            }
            paint.fade = fade(y, height);
            paint.ground(y, width, GROUP, theme.bg_rail, theme.border_subtle);
            let label = match kind {
                TrackKind::Video | TrackKind::Audio => 58.0,
                TrackKind::Subtitle => 92.0,
            };
            paint.block(
                NAME_X,
                y + GROUP / 2.0,
                label,
                theme.class_color(kind).scale_alpha(0.35),
            );
            y += GROUP;

            for _ in 0..rows {
                if y >= height {
                    break 'sections;
                }
                paint.fade = fade(y, height);
                paint.ground(y, width, ROW, theme.surface, theme.border_subtle);
                columns.row(&mut paint, y + ROW / 2.0, kind, n, theme.border);
                y += ROW;
                n += 1;
            }
        }

        vec![frame.into_geometry()]
    }
}

/// Where each column starts, laid out as the table lays out its rows
struct Columns {
    out: f32,
    name: f32,
    /// FORMAT and SIZE, unless the table is compact
    format: Option<(f32, f32)>,
    lang: f32,
    flags: f32,
    extract: f32,
    op: f32,
}

impl Columns {
    fn new(width: f32, compact: bool) -> Columns {
        // the columns right of NAME are fixed, from the right edge in
        let op = width - ROW_PAD.right - OP;
        let extract = op - GAP - EXTRACT;
        let flags = extract - GAP - FLAGS;
        let lang = flags - GAP - LANG;
        let format = (!compact).then(|| {
            let size = lang - GAP - SIZE;
            (size - GAP - FORMAT_LEAST, size)
        });
        let name_end = format.map_or(lang, |(format, _)| format) - GAP;

        Columns {
            out: ROW_PAD.left + HANDLE + GAP,
            name: (name_end - NAME_X).max(0.0),
            format,
            lang,
            flags,
            extract,
            op,
        }
    }

    /// The `n`th track row's blocks, centred on `y`
    fn row(&self, paint: &mut Paint<'_>, y: f32, kind: TrackKind, n: usize, color: Color) {
        let shape = |offset: usize| SHAPES[(n + offset) % SHAPES.len()];

        paint.block(self.out + (OUT - 18.0) / 2.0, y, 18.0, color);
        paint.block(NAME_X, y, (220.0 * shape(0)).min(self.name), color);

        if let Some((format, size)) = self.format {
            // a subtitle's format is short, `PGS · 27 kb/s`
            let share = match kind {
                TrackKind::Video | TrackKind::Audio => 0.9,
                TrackKind::Subtitle => 0.48,
            };
            let format_width = FORMAT_LEAST * share * (0.8 + 0.2 * shape(3));
            paint.block(format, y, format_width, color);
            // sizes are right-aligned
            let size_width = 60.0 * (0.75 + 0.25 * shape(5));
            paint.block(size + SIZE - SIZE_INSET - size_width, y, size_width, color);
        }

        paint.block(self.lang + 8.0, y, 22.0, color);
        // the flags' squares, a step in from their buttons' edges
        for i in 0..3 {
            let slot = self.flags + (theme::CONTROL_HEIGHT + 3.0) * i as f32;
            paint.square(slot + 4.0, y, theme::CONTROL_HEIGHT - 8.0, color);
        }
        paint.pill(self.extract + (EXTRACT - 52.0) / 2.0, y, 52.0, 16.0, color);
        paint.dot(Point::new(self.op + OP / 2.0, y), 5.5, color);
    }
}

/// Fills on the skeleton's frame
struct Paint<'a> {
    frame: &'a mut Frame<Renderer>,
    /// Where the shimmer's gradient runs, while busy
    band: Option<(Point, Point)>,
    /// What the shimmer lifts a block's colour towards
    light: Color,
    /// How strongly the blocks show over their rows
    strength: f32,
    /// How much of the row is still there, towards the bottom
    fade: f32,
}

impl Paint<'_> {
    /// A row's own ground with its hairline, `height` tall from `y`
    fn ground(&mut self, y: f32, width: f32, height: f32, fill: Color, hairline: Color) {
        let fade = self.fade;
        self.frame.fill_rectangle(
            Point::new(0.0, y),
            Size::new(width, height - 1.0),
            fill.scale_alpha(fade),
        );
        self.frame.fill_rectangle(
            Point::new(0.0, y + height - 1.0),
            Size::new(width, 1.0),
            hairline.scale_alpha(fade),
        );
    }

    /// A line of text `width` wide, centred on `y`
    fn block(&mut self, x: f32, y: f32, width: f32, color: Color) {
        self.pill(x, y, width, LINE, color);
    }

    fn square(&mut self, x: f32, y: f32, side: f32, color: Color) {
        self.pill(x, y, side, side, color);
    }

    fn pill(&mut self, x: f32, y: f32, width: f32, height: f32, color: Color) {
        if width <= 0.0 {
            return;
        }
        let path = Path::rounded_rectangle(
            Point::new(x, y - height / 2.0),
            Size::new(width, height),
            theme::CONTROL_RADIUS.into(),
        );
        self.fill(&path, color);
    }

    fn dot(&mut self, center: Point, radius: f32, color: Color) {
        self.fill(&Path::circle(center, radius), color);
    }

    fn fill(&mut self, path: &Path, color: Color) {
        let color = color.scale_alpha(self.strength * self.fade);
        match self.band {
            Some((start, end)) => {
                let lit = Color {
                    a: color.a,
                    ..theme::mix(color, self.light, 0.45)
                };
                let shimmer = gradient::Linear::new(start, end)
                    .add_stop(0.0, color)
                    .add_stop(0.5, lit)
                    .add_stop(1.0, color);
                self.frame.fill(path, shimmer);
            }
            None => self.frame.fill(path, color),
        }
    }
}

/// The shimmer's gradient line at `phase` of a sweep over `size`: the
/// band crosses from off the left edge to off the right, then rests
fn band(phase: f32, size: Size) -> (Point, Point) {
    let lean = Vector::new(LEAN.cos(), LEAN.sin());
    // far enough out that no part of the leaning band shows
    let margin = (BAND + size.height / 2.0 * LEAN.sin()) / LEAN.cos();
    let progress = (phase / CROSSING).min(1.0);
    let center = Point::new(
        -margin + progress * (size.width + 2.0 * margin),
        size.height / 2.0,
    );

    (center - lean * BAND, center + lean * BAND)
}

/// Rows fade out down the pane, so the outline trails off rather than
/// ending on an edge
fn fade(y: f32, height: f32) -> f32 {
    let (from, to) = (0.3 * height, 0.85 * height);
    let t = ((y - from) / (to - from)).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}
