use iced::advanced::layout::{self, Layout};
use iced::advanced::text::paragraph::Plain;
use iced::advanced::text::{Paragraph as _, Text};
use iced::advanced::widget::{Operation, Tree, text as text_widget, tree};
use iced::advanced::{Widget, mouse, renderer};
use iced::widget::text::{self, LineHeight, Shaping, Wrapping};
use iced::{Font, Length, Rectangle, Renderer, Shrink, Size, alignment};

use super::hint_box;
use super::tip::tip_while;
use crate::theme::{Element, Theme};

/// How iced lays out a line of text
type Paragraph = <Renderer as iced::advanced::text::Renderer>::Paragraph;

/// `content` on one line, cut with an ellipsis where its room ends. A cut
/// line shows whole while the pointer rests on it
pub fn cut_text<'a, Message: 'a>(
    content: String,
    font: Font,
    size: f32,
    style: impl Fn(&Theme) -> text::Style + 'a,
) -> Element<'a, Message> {
    let whole = hint_box(content.clone());
    let line = CutText {
        content,
        font,
        size,
        style: Box::new(style),
    };

    tip_while(is_cut, Element::new(line), whole)
}

/// Whether the [`CutText`] of `tree` shows less than its whole text
fn is_cut(tree: &Tree) -> bool {
    tree.state.downcast_ref::<State>().cut
}

struct CutText<'a> {
    content: String,
    font: Font,
    size: f32,
    style: text::StyleFn<'a, Theme>,
}

/// The line as it was last laid out
#[derive(Default)]
struct State {
    whole: Plain<Paragraph>,
    /// The line cut to its room, while `cut` holds
    shortened: Plain<Paragraph>,
    /// The room that `shortened` fits
    room: f32,
    cut: bool,
}

impl CutText<'_> {
    fn line<'t>(&self, content: &'t str) -> Text<&'t str> {
        Text {
            content,
            bounds: Size::INFINITE,
            size: self.size.into(),
            line_height: LineHeight::default(),
            font: self.font,
            align_x: text::Alignment::Default,
            align_y: alignment::Vertical::Top,
            shaping: Shaping::default(),
            wrapping: Wrapping::None,
        }
    }

    /// The most of the text that fits `room` with an ellipsis after it. It
    /// is the ellipsis alone where nothing else fits
    fn cut_to(&self, room: f32) -> String {
        let shortened = |chars: usize| {
            let kept: String = self.content.chars().take(chars).collect();

            format!("{}…", kept.trim_end())
        };
        let fits =
            |chars: usize| Paragraph::with_text(self.line(&shortened(chars))).min_width() <= room;

        // `kept` characters fit, and `over` do not
        let (mut kept, mut over) = (0, self.content.chars().count());
        while over - kept > 1 {
            let middle = kept + (over - kept) / 2;
            match fits(middle) {
                true => kept = middle,
                false => over = middle,
            }
        }

        shortened(kept)
    }
}

impl<Message> Widget<Message, Theme, Renderer> for CutText<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Shrink, Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State>();
        let room = limits.max().width;
        let changed = state.whole.update(self.line(&self.content));
        let whole = state.whole.min_bounds();
        let was_cut = std::mem::replace(&mut state.cut, whole.width > room);
        if !state.cut {
            return layout::Node::new(whole);
        }

        // a cut is searched for again only once its text or its room changes
        if changed || !was_cut || state.room != room {
            state.shortened.update(self.line(&self.cut_to(room)));
            state.room = room;
        }
        let shortened = state.shortened.min_bounds();

        layout::Node::new(Size::new(shortened.width.min(room), shortened.height))
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // the whole text, as iced's own text gives it
        operation.text(None, layout.bounds(), &self.content);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        let line = match state.cut {
            true => &state.shortened,
            false => &state.whole,
        };

        text_widget::draw(
            renderer,
            style,
            layout.bounds(),
            line.raw(),
            (self.style)(theme),
            viewport,
        );
    }
}

#[cfg(test)]
mod tests {
    use iced::Pixels;

    use super::*;
    use crate::theme;

    fn line(content: &str) -> CutText<'static> {
        CutText {
            content: content.to_owned(),
            font: theme::font::UI,
            size: theme::text::BODY,
            style: Box::new(theme::text::soft),
        }
    }

    /// Lays `line` out over `tree` in `room`, and gives how wide it is
    fn lay_out(line: &mut CutText<'_>, tree: &mut Tree, room: f32) -> f32 {
        let renderer =
            Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::default(), Pixels(14.0)));
        let limits = layout::Limits::new(Size::ZERO, Size::new(room, 40.0));
        let line: &mut dyn Widget<(), Theme, Renderer> = line;

        line.layout(tree, &renderer, &limits).size().width
    }

    fn tree_of(line: &CutText<'_>) -> Tree {
        let line: &dyn Widget<(), Theme, Renderer> = line;

        Tree::new(line)
    }

    #[test]
    fn a_line_with_the_room_shows_whole() {
        let mut name = line("BoxerShortsBB-Regular.otf");
        let mut tree = tree_of(&name);
        let whole = lay_out(&mut name, &mut tree, 1000.0);
        assert!(!is_cut(&tree));

        assert_eq!(lay_out(&mut name, &mut tree, whole), whole, "just enough");
        assert!(!is_cut(&tree));
    }

    #[test]
    fn a_line_without_the_room_ends_in_an_ellipsis_inside_it() {
        let mut name = line("BoxerShortsBB-Regular.otf");
        let mut tree = tree_of(&name);
        for room in [120.0, 60.0, 90.0] {
            assert!(lay_out(&mut name, &mut tree, room) <= room);
            assert!(is_cut(&tree));
            let state = tree.state.downcast_ref::<State>();
            let shown = state.shortened.content().strip_suffix('…');
            assert!(name.content.starts_with(shown.expect("an ellipsis")));
        }

        lay_out(&mut name, &mut tree, 1000.0);
        assert!(!is_cut(&tree), "the room came back");
    }

    #[test]
    fn a_line_is_cut_between_characters_and_not_after_a_space() {
        let cut = line("日本語 トラック").cut_to(60.0);
        assert!(cut.ends_with('…') && cut.starts_with('日'), "{cut}");

        let named = line("A name");
        let room = theme::text::BODY * 2.0;
        assert!(!named.cut_to(room).contains(" …"));
    }
}
