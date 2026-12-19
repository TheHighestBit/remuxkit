use std::iter;
use std::sync::Arc;

use iced::widget::scrollable::RelativeOffset;
use iced::widget::text::{Rich, Span, Wrapping};
use iced::widget::text_editor::{Action, Edit, Motion};
use iced::widget::{
    Column, Id, button, column, container, operation, rich_text, row, scrollable, space, span,
    text, text_editor,
};
use iced::{Center, Fill, Font, Task, padding};
use remuxkit_core::encoder_parameters::{
    Group, ParameterTable, TableEntry, ValueKind, parameter_problems, table_of, write_line,
    write_name,
};
use remuxkit_core::spec::{EncoderParameters, Parameter, TrackRef, VideoCodec, VideoEncoder};

use crate::files::{Edits, FileId, LineTrial};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::{self, LineField, SIDE, ShownLine, TITLE_PADDING};

/// The stop of the page's ×
const CLOSE: Id = Id::new("parameter_editor.close");
/// The stop of the field of the line
pub const LINE: Id = Id::new("parameter_editor.line");
/// The scrollable of the open group's parameters
const SCROLL: &str = "parameter_editor.scroll";

const GROUPS_WIDTH: f32 = 180.0;
/// Between a parameter's row and the line that parts it from the next
const ROW_GAP: f32 = 2.0;

/// Every parameter of the encoder of one track's encode, shown in the
/// workbench's place
#[derive(Debug)]
pub struct Page {
    file: FileId,
    track: TrackRef,
    /// The field of the encode's line. It holds the line that the pane's
    /// field held
    line: LineField,
    /// The group whose parameters show, by its place in the table
    group: usize,
}

#[derive(Debug, Clone)]
pub enum Message {
    Close,
    ShowGroup(usize),
    /// What the keys or the pointer did in the field of the line
    Line(text_editor::Action),
    /// Add the parameter of this name to the end of the line
    Add(&'static str),
}

impl Page {
    /// The page of the encode of `track` in `edits`, a track of `file`.
    /// `None` for an encode that is not in expert mode
    pub fn new(file: FileId, track: TrackRef, edits: &Edits) -> Option<Page> {
        let line = workbench::line_field(None, edits, track)?;
        let (codec, encoder) = encoder_of(&line);
        let group = first_group(table_of(codec, encoder)?);

        Some(Page {
            file,
            track,
            line,
            group,
        })
    }

    pub fn file(&self) -> FileId {
        self.file
    }

    pub fn track(&self) -> TrackRef {
        self.track
    }

    /// The page as it follows the encode of its track in `edits`. The
    /// field keeps its text and its cursor while the text stands for the
    /// encode. Another encoder's parameters show from their first group.
    /// `None` once the encode is in expert mode no longer
    pub fn following(self, edits: &Edits) -> Option<Page> {
        let before = encoder_of(&self.line);
        let line = workbench::line_field(Some(self.line), edits, self.track)?;
        let (codec, encoder) = encoder_of(&line);
        let table = table_of(codec, encoder)?;
        let group = match before == (codec, encoder) {
            true => self.group,
            false => first_group(table),
        };

        Some(Page {
            line,
            group,
            ..self
        })
    }

    /// Does what `message` says. Text typed in the field is read into
    /// `edits` as the line of the track's encode
    pub fn update(&mut self, message: Message, edits: &mut Edits) -> Task<Message> {
        match message {
            Message::ShowGroup(group) => {
                self.group = group;
                operation::snap_to(SCROLL, RelativeOffset::START)
            }
            Message::Line(action) => {
                workbench::edit_line(edits, self.track, &mut self.line, action);
                Task::none()
            }
            Message::Add(name) => self.add(name, edits),
            // the app closes the page
            Message::Close => Task::none(),
        }
    }

    /// Adds the parameter `name` to the end of the line, at the value
    /// `added_to_a_line` gives, and reads the line into `edits`. The value
    /// is selected, so typing replaces it, and the field takes the
    /// typing. Nothing is added to a line that does not read, nor a
    /// parameter the line gives or cannot set
    fn add(&mut self, name: &str, edits: &mut Edits) -> Task<Message> {
        let (codec, encoder) = encoder_of(&self.line);
        let Some(table) = table_of(codec, encoder) else {
            return Task::none();
        };
        let Some(entry) = table.entry(name) else {
            return Task::none();
        };
        let given = self.line.subject().parameters.value_of(&entry.name);
        if !self.line.reads() || given.is_some() || entry.closed_because().is_some() {
            return Task::none();
        }

        let (added, typed_over) = added_to_a_line(table, entry);
        let line = self.line.text();
        let gap = match line.is_empty() || line.ends_with(char::is_whitespace) {
            true => "",
            false => " ",
        };
        let pasted = Edit::Paste(Arc::new(format!("{gap}{added}")));
        let actions = [Action::Move(Motion::DocumentEnd), Action::Edit(pasted)]
            .into_iter()
            .chain(iter::repeat_n(Action::Select(Motion::Left), typed_over));
        for action in actions {
            workbench::edit_line(edits, self.track, &mut self.line, action);
        }

        operation::focus(LINE)
    }

    #[cfg(test)]
    pub fn line_text(&self) -> String {
        self.line.text()
    }

    /// The title of the group whose parameters show
    #[cfg(test)]
    pub fn open_group(&self) -> Option<&'static str> {
        let (codec, encoder) = encoder_of(&self.line);
        let group = table_of(codec, encoder)?.groups.get(self.group)?;

        Some(group.title.as_str())
    }
}

/// The encoder that the line of `field` is for
fn encoder_of(field: &LineField) -> (VideoCodec, VideoEncoder) {
    let subject = field.subject();

    (subject.codec, subject.encoder)
}

/// The parameters of the group `id` that a line may set, in the table's
/// order
// TODO: the parameters a line cannot set, as dim rows with their reasons
fn settable<'a>(
    table: &'a ParameterTable,
    id: &'a str,
) -> impl Iterator<Item = &'a TableEntry> + 'a {
    let in_group = move |entry: &&TableEntry| entry.group.as_deref() == Some(id);

    (table.parameters.iter())
        .filter(in_group)
        .filter(|entry| entry.closed_because().is_none())
}

/// The value a line starts the parameter `entry` at when a press on its
/// row adds it. It is the default, where a line may give the default. A
/// switch starts turned the other way than its default: at its default it
/// changes nothing, and x265's line has no value to type over. `None`
/// where the table has no default, or one that only the encoder picks,
/// such as `auto`
fn starting_value(table: &ParameterTable, entry: &TableEntry) -> Option<String> {
    if matches!(entry.kind, Some(ValueKind::Switch)) {
        let on_by_default = matches!(entry.default.as_deref(), Some("1" | "true"));

        return Some(if on_by_default { "0" } else { "1" }.to_owned());
    }

    let default = entry.default.clone()?;
    let alone = EncoderParameters::new(vec![Parameter::new(&entry.name, &default)]);

    parameter_problems(table, &alone)
        .is_empty()
        .then_some(default)
}

/// What a press on the row of `entry` adds to a line of the encoder of
/// `table`, and how many of its last characters are a value to type over.
/// A parameter without a starting value is added by its name alone, for
/// its value to be typed after it
fn added_to_a_line(table: &ParameterTable, entry: &TableEntry) -> (String, usize) {
    let Some(value) = starting_value(table, entry) else {
        return (format!("{} ", write_name(table, &entry.name)), 0);
    };

    let alone = EncoderParameters::new(vec![Parameter::new(&entry.name, value)]);
    let added = write_line(table, &alone);
    // x265's line gives a switch without a value
    let typed_over = added.split_once(' ');
    let typed_over = typed_over.map_or(0, |(_, value)| value.chars().count());

    (added, typed_over)
}

/// The first group of `table` with a parameter a line may set
fn first_group(table: &ParameterTable) -> usize {
    let has_rows = |group: &Group| settable(table, &group.id).next().is_some();

    table.groups.iter().position(has_rows).unwrap_or(0)
}

/// `page` with the line's field on top, the groups on the left, and the
/// open group's parameters beside them. `trial` is the trial of the file's
/// lines
pub fn view<'a>(page: &'a Page, trial: Option<&LineTrial>, focus: &Focus) -> Element<'a, Message> {
    let subject = page.line.subject();
    let Some(table) = table_of(subject.codec, subject.encoder) else {
        return space().into();
    };

    let close = widgets::close().on_press(Message::Close).padding([1, 3]);
    let heading = column![
        widgets::pane_title(table.made_by()),
        text(format!("parameters of #{} video", page.track))
            .size(theme::text::SMALL)
            .style(theme::text::dim),
    ]
    .spacing(2);
    let title = row![
        container(heading).padding(TITLE_PADDING).width(Fill),
        focus.control(Area::Workbench, CLOSE, close),
    ]
    .spacing(8)
    .align_y(Center);

    let line = ShownLine {
        field: &page.line,
        standing: page.line.standing(page.track, trial),
    };
    let (line, strips) = workbench::line_view(
        line,
        subject.encoder.on_gpu(),
        (Area::Workbench, LINE),
        focus,
        Message::Line,
        None,
    );
    let line = column![line].extend(strips).spacing(6);
    let top = column![title, container(line).padding([0.0, TITLE_PADDING[1]])].spacing(9);

    let body = row![
        groups(table, page.group, focus),
        parameters(table, page.group, &subject.parameters, page.line.reads()),
    ]
    .spacing(14);

    column![top, widgets::hairline(|t| t.border_subtle), body]
        .spacing(14)
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

/// The groups of `table` with how many parameters each lists. A group
/// with none is left out
fn groups<'a>(table: &'static ParameterTable, open: usize, focus: &Focus) -> Element<'a, Message> {
    let mut entries = column![].spacing(2);
    for (i, group) in table.groups.iter().enumerate() {
        let count = settable(table, &group.id).count();
        if count == 0 {
            continue;
        }

        let is_open = i == open;
        let title = text(group.title.as_str())
            .font(theme::font::row_title(is_open))
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::name(is_open));
        let count = text(count.to_string())
            .size(theme::text::SMALL)
            .style(theme::text::dim);
        let entry = row![container(title).width(Fill), count]
            .spacing(8)
            .align_y(Center);
        let entry = button(entry)
            .on_press(Message::ShowGroup(i))
            .width(Fill)
            .padding([6, 10])
            .style(theme::button::rail_row(is_open, false));
        let id = Id::from(format!("parameter_editor.group.{i}"));
        entries = entries.push(focus.control(Area::Workbench, id, entry));
    }

    scrollable(entries)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(GROUPS_WIDTH)
        .height(Fill)
        .into()
}

/// The parameters of the group at `group` in `table`, a row each, with a
/// line between two rows. `given` holds the parameters of the line.
/// `reads` says whether the line's text reads
fn parameters<'a>(
    table: &'static ParameterTable,
    group: usize,
    given: &'a EncoderParameters,
    reads: bool,
) -> Element<'a, Message> {
    let id = table
        .groups
        .get(group)
        .map_or("", |group| group.id.as_str());
    let mut rows = Column::new().spacing(ROW_GAP);
    for (i, entry) in settable(table, id).enumerate() {
        if i > 0 {
            rows = rows.push(widgets::hairline(|t| t.border_subtle));
        }
        rows = rows.push(parameter(entry, given.value_of(&entry.name), reads));
    }

    scrollable(rows.padding(padding::right(12)))
        .id(SCROLL)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(Fill)
        .height(Fill)
        .into()
}

/// One parameter: its name, the value the line gives it, what it does,
/// and its default. `given` is `None` for a parameter the line leaves out.
/// A press on the row of such a parameter adds it to the line, which a
/// `+` in the value's place says. `reads` says whether the line's text
/// reads. A line that does not read takes no parameter, and its rows are
/// dim
// TODO: a control for the parameter's kind in the value's place
// TODO: the rows as stops of the keys
fn parameter<'a>(
    entry: &'static TableEntry,
    given: Option<&'a str>,
    reads: bool,
) -> Element<'a, Message> {
    let addable = reads && given.is_none();
    let ink = |ink: fn(&theme::Theme) -> text::Style| match reads {
        true => ink,
        false => theme::text::dim,
    };
    let name = text(entry.name.as_str())
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .style(ink(theme::text::name(given.is_some())));
    let value: Option<Element<'a, Message>> = match given {
        Some(value) => Some(
            text(shown_value(entry, value))
                .font(theme::font::MONO)
                .size(theme::text::MONO)
                .wrapping(Wrapping::WordOrGlyph)
                .style(ink(theme::text::name(true)))
                .into(),
        ),
        None => addable.then(|| {
            theme::icon::glyph(theme::icon::PLUS)
                .size(theme::text::SMALL)
                .style(theme::text::dim)
                .into()
        }),
    };
    let head = row![container(name).width(Fill)]
        .extend(value)
        .align_y(Center);
    let description = entry.description.as_deref().map(|description| {
        prose(description, theme::text::SMALL)
            .style(ink(theme::text::soft))
            .into()
    });
    let default = entry.default.as_deref().map(|default| {
        let default = format!("default `{}`", shown_value(entry, default));
        let default = match &entry.default_says {
            Some(says) => format!("{default} · {says}"),
            None => default,
        };

        prose(&default, theme::text::MICRO)
            .style(theme::text::dim)
            .into()
    });

    let row = column![head].extend(description).extend(default).spacing(3);

    button(row)
        .on_press_maybe(addable.then_some(Message::Add(&entry.name)))
        .width(Fill)
        .padding([7, 8])
        .style(theme::button::rail_row(false, false))
        .into()
}

/// `value` of the parameter `entry` as a row shows it. A switch is `on`
/// or `off`
fn shown_value<'a>(entry: &TableEntry, value: &'a str) -> &'a str {
    match (&entry.kind, value) {
        (Some(ValueKind::Switch), "1" | "true") => "on",
        (Some(ValueKind::Switch), "0" | "false") => "off",
        _ => value,
    }
}

/// `words` at `size`, with each part between two backticks in the mono
/// font and without them. The tables write a parameter's name and a value
/// that way
fn prose<'a>(words: &str, size: f32) -> Rich<'a, (), Message, theme::Theme> {
    // the mono font is as tall at its own size as the words at theirs
    let mono_size = size * theme::text::MONO / theme::text::SMALL;
    let spans = words.split('`').enumerate().map(|(i, part)| {
        let part: Span<'a, (), Font> = span(part.to_owned());
        match i % 2 {
            1 => part.font(theme::font::MONO).size(mono_size),
            _ => part,
        }
    });

    rich_text(spans.collect::<Vec<_>>())
        .size(size)
        .wrapping(Wrapping::WordOrGlyph)
}
