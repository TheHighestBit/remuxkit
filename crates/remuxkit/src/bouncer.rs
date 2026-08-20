//! Fully vibed, just a bit of fun :)

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget, mouse, renderer};
use iced::time::Instant;
use iced::{Color, Event, Length, Rectangle, Renderer, Size, Vector, window};

use crate::theme::{Element, Theme};

/// The idle-hands screen saver: a pixel MKV drifting around the pane while
/// the job runs, recolouring on every wall it hits. The corners are marked;
/// reaching one — by flight, or because the pane was resized onto the
/// sprite — fires a burst of pixels, as tradition demands
pub fn bouncer<'a, Message: 'a>() -> Element<'a, Message> {
    Element::new(Bouncer)
}

/// `MKV` in a 5-px pixel font
const SPRITE: [&str; 5] = [
    "#...#.#..#.#...#",
    "##.##.#.#..#...#",
    "#.#.#.##...#...#",
    "#...#.#.#...#.#.",
    "#...#.#..#...#..",
];

const PIXEL: f32 = 4.0;

/// Off-axis speeds, so the path takes a while to repeat
const VELOCITY: Vector = Vector::new(117.0, 89.0);

/// Corner bracket arms, thickness, and inset from the walls
const ARM: f32 = 14.0;
const THICK: f32 = 3.0;
const INSET: f32 = 2.0;

/// How long a hit corner glows
const FLASH: f32 = 0.6;

const BURST_PIXELS: usize = 26;
/// Air resistance per second, as a velocity fraction
const DRAG: f32 = 1.4;
/// Enough for two bursts in flight; older pixels make way
const MOST_PIXELS: usize = 160;

fn sprite_size() -> Size {
    Size {
        width: SPRITE[0].len() as f32 * PIXEL,
        height: SPRITE.len() as f32 * PIXEL,
    }
}

/// The wall-hit cycle, in the order the theme declares them
fn palette(theme: &Theme) -> [Color; 7] {
    [
        theme.accent,
        theme.video,
        theme.audio,
        theme.subtitle,
        theme.accent_alt,
        theme.running,
        theme.success,
    ]
}

/// The corner brackets' idle colours: TL, TR, BL, BR
fn corner_colors(theme: &Theme) -> [Color; 4] {
    [theme.video, theme.audio, theme.subtitle, theme.accent]
}

struct Bouncer;

#[derive(Debug)]
struct Particle {
    position: Vector,
    velocity: Vector,
    /// Index into [`palette`]
    color: usize,
    /// Seconds left; it fades over its last stretch
    ttl: f32,
}

#[derive(Debug, Default)]
struct State {
    /// Offset within the widget's bounds; `None` until the first frame
    position: Option<Vector>,
    velocity: Vector,
    /// Index into [`palette`], advanced on every bounce
    color: usize,
    last: Option<Instant>,
    /// Still touching a corner, so one squeeze is one burst
    cornered: bool,
    /// Seconds of glow left per corner: TL, TR, BL, BR
    flashes: [f32; 4],
    particles: Vec<Particle>,
    rng: u64,
}

/// A hash, not randomness: the throwaway kind of unpredictable
fn noise(seed: &mut u64) -> f32 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 33) as u32) as f32 / u32::MAX as f32
}

impl State {
    /// One frame of flight: drift, reflect off crossed walls, and burst
    /// when both axes hit at once — a corner, flown into or resized onto
    fn advance(&mut self, dt: f32, room: Size) {
        let sprite = sprite_size();
        let max = Vector::new(
            (room.width - sprite.width).max(0.0),
            (room.height - sprite.height).max(0.0),
        );
        let centre = Vector::new(max.x / 2.0, max.y / 2.0);
        let start = self.position.unwrap_or(centre);
        if self.velocity == Vector::ZERO {
            self.velocity = VELOCITY;
        }

        // a wall the pane dragged over the sprite pushes it along — no
        // bounce, but it counts towards a corner squeeze
        let pinned = [start.x > max.x, start.y > max.y];
        let mut position = Vector::new(start.x.clamp(0.0, max.x), start.y.clamp(0.0, max.y));

        position += self.velocity * dt;
        let mut bounced = [false, false];
        let reflect = |p: &mut f32, v: &mut f32, max: f32, hit: &mut bool| {
            if *p < 0.0 {
                *p = -*p;
                *v = v.abs();
                *hit = true;
            } else if *p > max {
                *p = (2.0 * max - *p).max(0.0);
                *v = -v.abs();
                *hit = true;
            }
        };
        reflect(
            &mut position.x,
            &mut self.velocity.x,
            max.x,
            &mut bounced[0],
        );
        reflect(
            &mut position.y,
            &mut self.velocity.y,
            max.y,
            &mut bounced[1],
        );
        // a reflection off one wall can overshoot the other in a tiny room
        position.x = position.x.clamp(0.0, max.x);
        position.y = position.y.clamp(0.0, max.y);

        self.position = Some(position);
        if bounced[0] || bounced[1] {
            self.color += 1;
        }

        let cornered = (bounced[0] || pinned[0]) && (bounced[1] || pinned[1]);
        if cornered && !self.cornered {
            let right = position.x * 2.0 >= max.x;
            let low = position.y * 2.0 >= max.y;
            self.burst(right, low, room);
        }
        self.cornered = cornered;

        for flash in &mut self.flashes {
            *flash = (*flash - dt).max(0.0);
        }

        for p in &mut self.particles {
            p.position += p.velocity * dt;
            p.velocity *= (1.0 - DRAG * dt).max(0.0);
            p.ttl -= dt;
        }
        self.particles.retain(|p| p.ttl > 0.0);
    }

    /// Confetti out of a corner, fanning into the room
    fn burst(&mut self, right: bool, low: bool, room: Size) {
        self.flashes[usize::from(low) * 2 + usize::from(right)] = FLASH;

        let origin = Vector::new(
            if right { room.width } else { 0.0 },
            if low { room.height } else { 0.0 },
        );
        for _ in 0..BURST_PIXELS {
            let angle = noise(&mut self.rng) * std::f32::consts::FRAC_PI_2;
            let speed = 70.0 + noise(&mut self.rng) * 260.0;
            let (sin, cos) = angle.sin_cos();
            let velocity = Vector::new(
                cos * speed * if right { -1.0 } else { 1.0 },
                sin * speed * if low { -1.0 } else { 1.0 },
            );

            self.particles.push(Particle {
                position: origin,
                velocity,
                color: (noise(&mut self.rng) * 7.0) as usize,
                ttl: 0.7 + noise(&mut self.rng) * 0.6,
            });
        }

        if self.particles.len() > MOST_PIXELS {
            let excess = self.particles.len() - MOST_PIXELS;
            self.particles.drain(..excess);
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Bouncer {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Fill,
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let state = tree.state.downcast_mut::<State>();
            // a frame after a long stall (the window was hidden) jumps no
            // further than a smooth one
            let dt = state
                .last
                .map(|last| (*now - last).as_secs_f32().min(0.05))
                .unwrap_or(0.0);
            state.last = Some(*now);
            state.advance(dt, layout.bounds().size());
            shell.request_redraw();
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        let Some(position) = state.position else {
            return;
        };

        let bounds = layout.bounds();
        let palette = palette(theme);
        let pixel = |renderer: &mut Renderer, x: f32, y: f32, size: f32, color: Color| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: x.round(),
                        y: y.round(),
                        width: size,
                        height: size,
                    },
                    ..renderer::Quad::default()
                },
                color,
            );
        };

        renderer.with_layer(bounds, |renderer| {
            for (i, color) in corner_colors(theme).into_iter().enumerate() {
                let (right, low) = (i % 2 == 1, i / 2 == 1);
                let glow = state.flashes[i] / FLASH;
                let color = color.scale_alpha(0.3 + 0.7 * glow);
                let x = if right {
                    bounds.x + bounds.width - INSET - ARM
                } else {
                    bounds.x + INSET
                };
                let y = if low {
                    bounds.y + bounds.height - INSET - ARM
                } else {
                    bounds.y + INSET
                };
                let along = Rectangle {
                    x,
                    y: if low { y + ARM - THICK } else { y },
                    width: ARM,
                    height: THICK,
                };
                let upright = Rectangle {
                    x: if right { x + ARM - THICK } else { x },
                    y,
                    width: THICK,
                    height: ARM,
                };
                for arm in [along, upright] {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: arm,
                            ..renderer::Quad::default()
                        },
                        color,
                    );
                }
            }

            for p in &state.particles {
                let color = palette[p.color % palette.len()].scale_alpha(p.ttl.min(0.5) * 2.0);
                pixel(
                    renderer,
                    bounds.x + p.position.x,
                    bounds.y + p.position.y,
                    PIXEL - 1.0,
                    color,
                );
            }

            let color = palette[state.color % palette.len()];
            let left = (bounds.x + position.x).round();
            let top = (bounds.y + position.y).round();
            for (r, row) in SPRITE.iter().enumerate() {
                for (c, cell) in row.bytes().enumerate() {
                    if cell == b'#' {
                        pixel(
                            renderer,
                            left + c as f32 * PIXEL,
                            top + r as f32 * PIXEL,
                            PIXEL,
                            color,
                        );
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: Size = Size::new(200.0, 100.0);

    #[test]
    fn flight_reflects_and_recolours_at_the_walls() {
        let mut state = State::default();
        state.advance(0.0, ROOM);
        let start = state.position.unwrap();

        let mut recolours = 0;
        let mut last = state.color;
        for _ in 0..100 {
            state.advance(0.05, ROOM);
            if state.color != last {
                recolours += 1;
                last = state.color;
            }
        }
        assert!(recolours > 0);
        let p = state.position.unwrap();
        let max = Vector::new(
            ROOM.width - sprite_size().width,
            ROOM.height - sprite_size().height,
        );
        assert!(p.x >= 0.0 && p.x <= max.x, "x {} within 0..{}", p.x, max.x);
        assert!(p.y >= 0.0 && p.y <= max.y, "y {} within 0..{}", p.y, max.y);
        assert_ne!(p, start);
    }

    #[test]
    fn a_corner_hit_bursts_once_and_lights_the_bracket() {
        // aimed just short of the top-left corner
        let mut state = State {
            position: Some(Vector::new(1.0, 1.0)),
            velocity: Vector::new(-100.0, -80.0),
            ..State::default()
        };

        state.advance(0.05, ROOM);
        assert_eq!(state.particles.len(), BURST_PIXELS);
        assert!(state.flashes[0] > 0.0, "top-left glows");
        assert_eq!(state.flashes[1..], [0.0; 3]);

        // pixels fan into the room, away from the corner
        assert!(
            state
                .particles
                .iter()
                .all(|p| p.velocity.x >= 0.0 && p.velocity.y >= 0.0)
        );
    }

    #[test]
    fn a_resize_that_squeezes_the_sprite_into_a_corner_bursts() {
        let max = Vector::new(
            ROOM.width - sprite_size().width,
            ROOM.height - sprite_size().height,
        );
        // resting near the bottom-right when the pane snaps smaller
        let mut state = State {
            position: Some(Vector::new(max.x, max.y)),
            velocity: Vector::new(60.0, 45.0),
            ..State::default()
        };

        state.advance(0.01, Size::new(120.0, 60.0));
        assert_eq!(state.particles.len(), BURST_PIXELS);
        assert!(state.flashes[3] > 0.0, "bottom-right glows");

        // held in the corner: one squeeze, one burst
        state.advance(0.01, Size::new(120.0, 60.0));
        assert_eq!(state.particles.len(), BURST_PIXELS);
    }

    #[test]
    fn burst_pixels_age_out() {
        let mut state = State::default();
        state.burst(false, false, ROOM);
        assert!(!state.particles.is_empty());

        for _ in 0..40 {
            state.advance(0.05, ROOM);
        }
        assert!(state.particles.is_empty(), "2 seconds outlive every ttl");
    }
}
