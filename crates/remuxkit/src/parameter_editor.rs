use std::sync::Arc;
use std::{fmt, iter};

use iced::widget::scrollable::RelativeOffset;
use iced::widget::text::{Rich, Span, Wrapping};
use iced::widget::text_editor::{Action, Edit, Motion};
use iced::widget::{
    Column, Id, button, column, container, operation, rich_text, row, scrollable, space, span,
    stack, text, text_editor, text_input, toggler,
};
use iced::{Center, Fill, Font, Right, Task, padding};
use remuxkit_core::encoder_parameters::{
    Group, NamedValue, ParameterTable, TableEntry, ValueKind, parameter_problems, table_of,
    write_line, write_name,
};
use remuxkit_core::spec::{
    EncoderParameters, Parameter, TrackRef, VideoCodec, VideoEncoder, worded_parameter_problems,
};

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
/// Around what a parameter's row holds
const ROW_PADDING: [f32; 2] = [7.0, 8.0];
/// The width of a row's control, the same on every row, so the controls
/// stand in a column
const CONTROL_WIDTH: f32 = 130.0;
/// The height of a row's first line, as tall as a field
const CONTROL_HEIGHT: f32 = 26.0;
/// The width of the button after a row's control, which takes the
/// parameter out of the line. A row without the button keeps the room, so
/// the controls stand in a column
const AFTER_CONTROL_WIDTH: f32 = 22.0;
/// Between a row's control and what stands after it
const AFTER_CONTROL_GAP: f32 = 4.0;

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
    /// Give the parameter of this name this value in the line. An empty
    /// value takes the parameter out of the line
    Set(&'static str, String),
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
            Message::Set(name, value) => {
                self.set(name, &value, edits);
                Task::none()
            }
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
        let given = given_to(entry, &self.line.subject().parameters);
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

    /// Gives the parameter `name` the value `value` in the line, and reads
    /// the line into `edits`. An empty value takes the parameter out. The
    /// parameter keeps its place in the line, and one the line left out
    /// goes to its end. The whole line is written anew, in the form of
    /// the encoder's own program. Nothing changes in a line that does not
    /// read, nor for a parameter a line cannot set
    fn set(&mut self, name: &str, value: &str, edits: &mut Edits) {
        let (codec, encoder) = encoder_of(&self.line);
        let Some(table) = table_of(codec, encoder) else {
            return;
        };
        let Some(entry) = table.entry(name) else {
            return;
        };
        if !self.line.reads() || entry.closed_because().is_some() {
            return;
        }

        let given = &self.line.subject().parameters;
        let value = Some(value).filter(|value| !value.is_empty());
        let parameters = with_value(entry, given, value);
        if parameters == *given {
            return;
        }

        let line = Edit::Paste(Arc::new(write_line(table, &parameters)));
        for action in [Action::SelectAll, Action::Edit(line)] {
            workbench::edit_line(edits, self.track, &mut self.line, action);
        }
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

/// Whether a line may call the parameter `entry` `name`
fn is_called(entry: &TableEntry, name: &str) -> bool {
    entry.names().any(|own| own == name)
}

/// The value that `given`, the parameters of a line, hold for the
/// parameter `entry`, under any of its names
fn given_to<'a>(entry: &TableEntry, given: &'a EncoderParameters) -> Option<&'a str> {
    let held = (given.iter()).find(|parameter| is_called(entry, &parameter.name));

    held.map(|parameter| parameter.value.as_str())
}

/// `given` with the parameter `entry` at `value`, and without it for no
/// `value`. The parameter keeps the place and the name that `given` has it
/// at first, and is dropped where `given` holds it again. A parameter that
/// `given` does not hold goes to the end, under the table's name
fn with_value(
    entry: &TableEntry,
    given: &EncoderParameters,
    value: Option<&str>,
) -> EncoderParameters {
    let first = (given.iter()).position(|parameter| is_called(entry, &parameter.name));
    let mut parameters = Vec::new();
    for (place, parameter) in given.iter().enumerate() {
        match (is_called(entry, &parameter.name), value) {
            (false, _) => parameters.push(parameter.clone()),
            (true, Some(value)) if Some(place) == first => {
                parameters.push(Parameter::new(&parameter.name, value));
            }
            (true, _) => {}
        }
    }
    if let (None, Some(value)) = (first, value) {
        parameters.push(Parameter::new(&entry.name, value));
    }

    EncoderParameters::new(parameters)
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
    let (line, strips) =
        workbench::line_view(line, (Area::Workbench, LINE), focus, Message::Line, None);
    let line = column![line].extend(strips).spacing(6);
    let top = column![title, container(line).padding([0.0, TITLE_PADDING[1]])].spacing(9);

    let given = Given {
        parameters: &subject.parameters,
        reads: page.line.reads(),
        problems: worded_parameter_problems(subject.codec, subject.encoder, &subject.parameters),
    };
    let body = row![
        groups(table, page.group, focus),
        parameters(table, page.group, &given, focus),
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

/// What the rows show of the line
struct Given<'a> {
    /// The parameters of the line's text while it reads, else of the text
    /// that read last
    parameters: &'a EncoderParameters,
    /// Whether the line's text reads
    reads: bool,
    /// Each parameter that the encoder's table refuses, by the name the
    /// line calls it, with the reason
    problems: Vec<(String, String)>,
}

impl Given<'_> {
    /// What the table has against the parameter `entry` as the line gives
    /// it
    fn problems_of(&self, entry: &TableEntry) -> Vec<String> {
        let of_entry = (self.problems.iter()).filter(|(name, _)| is_called(entry, name));

        of_entry.map(|(_, problem)| problem.clone()).collect()
    }
}

/// The parameters of the group at `group` in `table`, a row each, with a
/// line between two rows. `given` is what the rows show of the line
fn parameters<'a>(
    table: &'static ParameterTable,
    group: usize,
    given: &Given<'a>,
    focus: &Focus,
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
        rows = rows.push(parameter(entry, given, focus));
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

/// One parameter: its name, a control that holds its value, what it does,
/// and its default. `line` is what the rows show of the line. The control
/// sets the parameter in the line. After the control stands a button that
/// takes the parameter out of the line. A press on the row of a parameter
/// the line leaves out adds it to the line. A line that does not read
/// takes no parameter. Its rows are dim, without a control, and show the
/// values of the text that read last
// TODO: the rows as stops of the keys
fn parameter<'a>(
    entry: &'static TableEntry,
    line: &Given<'a>,
    focus: &Focus,
) -> Element<'a, Message> {
    let given = given_to(entry, line.parameters);
    let reads = line.reads;
    let addable = reads && given.is_none();
    let ink = |ink: fn(&theme::Theme) -> text::Style| match reads {
        true => ink,
        false => theme::text::dim,
    };
    let name = text(entry.name.as_str())
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .style(ink(theme::text::name(given.is_some())));
    // the controls lie over the row, in the room its first line leaves them
    let value: Option<Element<'a, Message>> = match (reads, given) {
        (true, _) => {
            let controls_width = CONTROL_WIDTH + AFTER_CONTROL_GAP + AFTER_CONTROL_WIDTH;

            Some(space().width(controls_width).into())
        }
        (false, Some(value)) => Some(
            text(shown_value(entry, value))
                .font(theme::font::MONO)
                .size(theme::text::MONO)
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::dim)
                .into(),
        ),
        (false, None) => None,
    };
    let head = row![container(name).width(Fill)]
        .extend(value)
        .spacing(8)
        .height(CONTROL_HEIGHT)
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
    let row = button(row)
        .on_press_maybe(addable.then_some(Message::Add(&entry.name)))
        .width(Fill)
        .padding(ROW_PADDING)
        .style(theme::button::rail_row(false, false));
    if !reads {
        return row.into();
    }

    let control = control(entry, given, &line.problems_of(entry), focus);
    let take_out: Element<'a, Message> = match given {
        Some(_) => {
            let take_out = widgets::glyph_button(theme::icon::RESET)
                .on_press(Message::Set(&entry.name, String::new()));
            let id = Id::from(format!("parameter_editor.take_out.{}", entry.name));

            focus.control(Area::Workbench, id, take_out)
        }
        None => space().into(),
    };
    let controls = row![
        container(control).width(CONTROL_WIDTH).align_x(Right),
        container(take_out).center_x(AFTER_CONTROL_WIDTH),
    ]
    .spacing(AFTER_CONTROL_GAP)
    .height(CONTROL_HEIGHT)
    .align_y(Center);
    let controls = container(controls)
        .width(Fill)
        .align_x(Right)
        .padding(ROW_PADDING);

    stack![row, controls].into()
}

/// The stop of the control of the parameter `entry`
fn control_stop(entry: &TableEntry) -> Id {
    Id::from(format!("parameter_editor.value.{}", entry.name))
}

/// The control that holds the value of the parameter `entry` on its row:
/// a switch, a picker for one of several values, a field for a number or
/// for text. `given` is the value the line gives the parameter. A value
/// that the table refuses, with its reasons in `problems`, gets a field in
/// the danger colour. So does a value that the switch or the picker
/// cannot show
fn control<'a>(
    entry: &'static TableEntry,
    given: Option<&'a str>,
    problems: &[String],
    focus: &Focus,
) -> Element<'a, Message> {
    let of_kind = match &entry.kind {
        _ if !problems.is_empty() => None,
        Some(ValueKind::Switch) => switch(entry, given, focus),
        Some(ValueKind::Choice { values }) => choice(entry, values, given, focus),
        _ => None,
    };

    of_kind.unwrap_or_else(|| field(entry, given, problems, focus))
}

/// Whether the value of a switch turns it on. `None` for a value that is
/// neither on nor off
fn turns_on(value: &str) -> Option<bool> {
    match value {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

/// The switch of the parameter `entry`. It shows the value the line
/// gives, else the default, faint. A parameter without a default shows
/// off. `None` for a value that is neither on nor off
fn switch<'a>(
    entry: &'static TableEntry,
    given: Option<&str>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let on = match given {
        Some(given) => turns_on(given)?,
        None => (entry.default.as_deref().and_then(turns_on)).unwrap_or(false),
    };
    let name: &'static str = &entry.name;
    let value = |on| if on { "1" } else { "0" };
    let switch = toggler(on)
        .on_toggle(move |on| Message::Set(name, value(on).to_owned()))
        .size(14)
        .style(theme::toggler::parameter(given.is_some()));

    Some(focus.control(Area::Workbench, control_stop(entry), switch))
}

/// A value that a picker offers for a parameter
#[derive(Debug, Clone, Copy)]
struct Offered(&'static NamedValue);

impl PartialEq for Offered {
    fn eq(&self, other: &Offered) -> bool {
        self.0.value == other.0.value
    }
}

impl fmt::Display for Offered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.value)
    }
}

/// The picker of the parameter `entry`, which takes one of `values`. Its
/// open list says beside a value what the value means. It shows the value
/// the line gives. While the line leaves the parameter out it shows the
/// default, dim. `None` for a value that is none of `values`
fn choice<'a>(
    entry: &'static TableEntry,
    values: &'static [NamedValue],
    given: Option<&str>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    // a line may give a value by the number ffmpeg takes in the name's place
    let named = |value: &str| {
        let is_value = |offered: &&NamedValue| {
            let number = offered.number.map(|number| number.to_string());

            offered.value == value || number.as_deref() == Some(value)
        };

        values.iter().find(is_value).map(Offered)
    };
    let chosen = match given {
        Some(given) => Some(named(given)?),
        None => None,
    };
    let name: &'static str = &entry.name;
    let stop = (Area::Workbench, control_stop(entry));
    let options = values.iter().map(Offered).collect();
    let picker = widgets::picker(focus, stop, options, chosen, move |Offered(picked)| {
        Message::Set(name, picked.value.clone())
    })
    .hint(|Offered(offered)| offered.says.as_deref().map(plain).unwrap_or_default());
    let default = entry.default.as_deref().map(|default| {
        let named: Option<&'static str> = named(default).map(|Offered(named)| named.value.as_str());

        named.unwrap_or(default)
    });

    Some(match default {
        Some(default) => picker.placeholder(default).into(),
        None => picker.into(),
    })
}

/// The field of the parameter `entry`, for a number or for text. It holds
/// the value the line gives. While the line leaves the parameter out it
/// is empty over the default, dim. What is typed goes into the line, and
/// a cleared field takes the parameter out. The field is in the danger
/// colour for a value the table refuses. The reasons, in `problems`, show
/// in a box under it while the pointer rests on it, and while the keys
/// have the focus on it
fn field<'a>(
    entry: &'static TableEntry,
    given: Option<&str>,
    problems: &[String],
    focus: &Focus,
) -> Element<'a, Message> {
    let name: &'static str = &entry.name;
    let id = control_stop(entry);
    let default = entry.default.as_deref().unwrap_or("");
    let input = text_input(default, given.unwrap_or(""))
        .on_input(move |typed| Message::Set(name, typed))
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::parameter(!problems.is_empty()));
    let pinned = focus.rings(&id);
    let field = focus.field(Area::Workbench, id, input);

    widgets::problems_under(field, problems, pinned)
}

/// `words` of a table without the backticks around each name and value
fn plain(words: &str) -> String {
    words.replace('`', "")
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
