use iced::Fill;
use iced::widget::{container, space, stack, text};

use crate::theme::{self, Element};

/// Laid over `under`, the editing area, while a job holds its file: `under`
/// dimmed, and `line` in a panel in the middle
pub fn cover<'a, Message: 'a>(
    line: &'static str,
    under: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let panel = container(
        text(line)
            .size(theme::text::HEADING)
            .font(theme::font::UI_SEMIBOLD),
    )
    .padding([20, 28])
    .style(theme::container::cover_panel_text);

    stack![
        under.into(),
        container(space())
            .width(Fill)
            .height(Fill)
            .style(theme::container::dim),
        container(panel).center(Fill),
    ]
    .into()
}
