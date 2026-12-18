use remuxkit_core::encoder_parameters::{
    EntryState, Group, NamedValue, ParameterTable, TableEntry, ValueKind, read_line, table_of,
};
use remuxkit_core::spec::{NvencPreset, VideoCodec, VideoEncoder, X265Preset};

use crate::theme::{BOLD, DIM, Theme};

/// The most columns a listing's lines run to
const WIDEST: usize = 100;

/// The fewest columns a listing is wrapped to, however narrow the terminal
const NARROWEST: usize = 40;

/// Before a parameter's name
const NAME_INDENT: &str = "  ";

/// Before what a listing says under a parameter's name
const BODY_INDENT: &str = "      ";

/// A table with the parameters a listing keeps, as `--json` prints it
#[derive(serde::Serialize)]
struct ListedTable<'a> {
    codec: VideoCodec,
    encoder: VideoEncoder,
    library: &'a str,
    version: &'a str,
    groups: &'a [Group],
    parameters: Vec<&'a TableEntry>,
}

/// Print the parameters of the table of `encoder` for `codec`. `text`
/// keeps the ones that hold it (`kept_entries`). `json` prints them as
/// JSON
pub(crate) fn run(
    codec: VideoCodec,
    encoder: VideoEncoder,
    text: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let Some(table) = table_of(codec, encoder) else {
        anyhow::bail!("{} does not encode {codec} in remuxkit", encoder.label());
    };
    let kept = kept_entries(table, text);
    if json {
        let listed = ListedTable {
            codec,
            encoder,
            library: &table.library,
            version: &table.version,
            groups: &table.groups,
            parameters: kept,
        };
        let json = serde_json::to_string_pretty(&listed)?;
        crate::print_to_a_reader_that_may_stop(&format!("{json}\n"))?;

        return Ok(());
    }

    let (_, columns) = console::Term::stdout().size();
    let width = usize::from(columns).clamp(NARROWEST, WIDEST);
    anstream::print!("{}", render(table, &kept, text, width, &Theme::detect()));

    Ok(())
}

/// The parameters of `table` that hold `text`, in any case. A parameter
/// holds it in one of its names, in the option that turns it off, in its
/// description, or in a value it takes by name and what that value means.
/// The dashes a line writes ahead of a name do not count, so `--no-sao`
/// finds `sao`. Every parameter without a `text`
fn kept_entries<'a>(table: &'a ParameterTable, text: Option<&str>) -> Vec<&'a TableEntry> {
    let Some(text) = text else {
        return table.parameters.iter().collect();
    };
    let text = text.trim_start_matches('-').to_lowercase();
    let holds = |entry: &&TableEntry| {
        let off_option = off_option(table, entry).map(|(option, _)| option);
        let of_values = named_values(entry)
            .iter()
            .flat_map(|named| [Some(named.value.as_str()), named.says.as_deref()]);
        let mut held = (entry.names().map(Some))
            .chain([off_option.as_deref(), entry.description.as_deref()])
            .chain(of_values)
            .flatten();

        held.any(|held| held.to_lowercase().contains(&text))
    };

    table.parameters.iter().filter(holds).collect()
}

/// The option of the encoder's own program that turns the parameter
/// `entry` off, such as `--no-sao`, and the value it stands for. `None`
/// for a parameter that a line turns off by a value alone
fn off_option(table: &ParameterTable, entry: &TableEntry) -> Option<(String, String)> {
    let option = format!("--no-{}", entry.name);
    let read = read_line(table, &option).ok()?;
    let mut read = read.iter();
    let (Some(parameter), None) = (read.next(), read.next()) else {
        return None;
    };

    (parameter.name == entry.name).then(|| (option, parameter.value.clone()))
}

/// The listing of `kept`, parameters of `table`, under the table's
/// headings. `text` is what the parameters were kept by. Each line is
/// wrapped to `width` columns
fn render(
    table: &ParameterTable,
    kept: &[&TableEntry],
    text: Option<&str>,
    width: usize,
    th: &Theme,
) -> String {
    let made_by = table.made_by();
    let codec = table.codec;
    if let (true, Some(text)) = (kept.is_empty(), text) {
        return format!("No {codec} parameter of {made_by} holds \"{text}\".\n");
    }

    let all = table.parameters.len();
    let count = match kept.len() {
        shown if shown == all => format!("{all} parameters"),
        shown => format!("{shown} of {all} parameters"),
    };
    let mut out = format!("{made_by} · {codec} · {count}\n");
    for group in &table.groups {
        let of_group: Vec<&&TableEntry> = (kept.iter())
            .filter(|entry| entry.group.as_deref() == Some(group.id.as_str()))
            .collect();
        if of_group.is_empty() {
            continue;
        }

        out.push('\n');
        out.push_str(&super::remux::label(th, &group.title));
        for entry in of_group {
            out.push_str(&render_entry(table, entry, width, th));
        }
    }

    out
}

/// The lines of `entry`, a parameter of `table`: its names, what its
/// value may be and its default, then what it does. A switch that the
/// encoder's own program takes without a value is shown as that program
/// writes it. A named value the table explains follows, and each preset's
/// own default. A parameter a line cannot set ends with the reason
fn render_entry(table: &ParameterTable, entry: &TableEntry, width: usize, th: &Theme) -> String {
    let names: Vec<&str> = entry.names().collect();
    let mut facts = Vec::new();
    if let Some(kind) = &entry.kind {
        let example = entry.example.as_deref();
        let such_as = example.map_or_else(String::new, |example| format!(", such as {example}"));
        let written = match (off_option(table, entry), kind) {
            (Some((off, _)), ValueKind::Switch) => format!(", as --{} or {off}", entry.name),
            (Some((off, value)), _) => format!(", or {off} for {value}"),
            (None, _) => String::new(),
        };
        facts.push(format!("{}{such_as}{written}", kind.takes()));
    }
    if let Some(default) = &entry.default {
        let says = entry.default_says.as_deref();
        let says = says.map_or_else(String::new, |says| format!(" ({says})"));
        facts.push(format!("default {default}{says}"));
    }

    let head = [vec![names.join(", ")], facts].concat().join(" · ");
    let mut lines = wrapped(&head, NAME_INDENT, BODY_INDENT, width);
    // the names alone are bold
    if let Some(first) = lines.first_mut() {
        let name = format!("{NAME_INDENT}{}", names.join(", "));
        if let Some(rest) = first.strip_prefix(&name) {
            *first = format!("{}{rest}", th.paint(BOLD, name));
        }
    }

    if let Some(description) = &entry.description {
        lines.extend(wrapped(description, BODY_INDENT, BODY_INDENT, width));
    }
    for named in named_values(entry) {
        let Some(says) = &named.says else {
            continue;
        };
        let line = format!("{}: {says}", named.value);
        let under = format!("{BODY_INDENT}    ");
        lines.extend(wrapped(&line, &format!("{BODY_INDENT}  "), &under, width));
    }
    if !entry.default_by_preset.is_empty() {
        let mut by_preset: Vec<(&String, &String)> = entry.default_by_preset.iter().collect();
        by_preset.sort_by_key(|(preset, _)| preset_rank(preset));
        let by_preset: Vec<String> = (by_preset.iter())
            .map(|(preset, default)| format!("{preset} {default}"))
            .collect();
        let line = format!("default by preset: {}", by_preset.join(", "));
        lines.extend(wrapped(&line, BODY_INDENT, BODY_INDENT, width));
    }

    let closed = entry.closed_because();
    let closed = closed.map(|reason| format!("cannot be set: {reason}"));
    let filled_in = (entry.state == EntryState::FilledIn)
        .then(|| entry.reason.clone())
        .flatten();
    for note in closed.into_iter().chain(filled_in) {
        let noted = wrapped(&note, BODY_INDENT, BODY_INDENT, width);
        lines.extend(noted.into_iter().map(|line| th.paint(DIM, line)));
    }

    lines.join("\n") + "\n"
}

/// The values `entry` takes by name
fn named_values(entry: &TableEntry) -> &[NamedValue] {
    match &entry.kind {
        Some(ValueKind::Whole { values, .. }) => values,
        Some(ValueKind::Choice { values } | ValueKind::Flags { values }) => values,
        _ => &[],
    }
}

/// Where `preset` stands among its encoder's presets, the fastest of
/// x265's and of NVENC's first, and SVT-AV1's by their number
fn preset_rank(preset: &str) -> usize {
    let x265 = (X265Preset::ALL.iter()).position(|known| known.name() == preset);
    let nvenc = (NvencPreset::ALL.iter()).position(|known| known.name() == preset);

    (preset.parse().ok())
        .or(x265)
        .or(nvenc)
        .unwrap_or(usize::MAX)
}

/// `text` in lines of `width` columns at most, the first after `first`
/// and each other after `rest`. A word stays whole, so a name with a
/// hyphen is not cut in two
fn wrapped(text: &str, first: &str, rest: &str, width: usize) -> Vec<String> {
    let options = textwrap::Options::new(width)
        .initial_indent(first)
        .subsequent_indent(rest)
        .word_splitter(textwrap::WordSplitter::NoHyphenation)
        .break_words(false);

    (textwrap::wrap(text, options).into_iter())
        .map(|line| line.into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> ParameterTable {
        let json = r#"{
            "codec": "hevc",
            "encoder": "cpu",
            "library": "made-up",
            "version": "1.2",
            "groups": [
                {"id": "rate", "title": "Rate control"},
                {"id": "frames", "title": "Frame types"},
                {"id": "stream", "title": "Stream"}
            ],
            "parameters": [
                {"name": "depth", "other_names": ["deep"], "group": "frames",
                 "reaches": "library", "state": "open", "default": "4",
                 "default_by_preset": {"slow": "8", "ultrafast": "1", "medium": "4"},
                 "type": {"kind": "whole", "min": 1, "max": 64},
                 "description": "How many frames the encoder looks ahead. More frames take more memory and find more scene changes before they come."},
                {"name": "mode", "group": "rate", "reaches": "library", "state": "open",
                 "default": "steady", "default_says": "what most encodes want",
                 "type": {"kind": "choice", "values": [
                     {"value": "steady", "says": "the same quality in every frame"},
                     {"value": "capped"}]},
                 "description": "How the bits are shared out."},
                {"name": "zones", "group": "rate", "reaches": "library", "state": "open",
                 "example": "0,99,q=30", "type": {"kind": "text"},
                 "description": "Ranges of frames with a quality of their own."},
                {"name": "smooth", "group": "frames", "reaches": "library", "state": "open",
                 "default": "1", "type": {"kind": "switch"},
                 "description": "Evens out the edges of blocks."},
                {"name": "cut", "group": "frames", "reaches": "library", "state": "open",
                 "default": "40", "off": "0", "type": {"kind": "whole", "min": 0},
                 "description": "How eagerly a new scene starts."},
                {"name": "size", "group": "stream", "reaches": "library", "state": "owned",
                 "type": {"kind": "text"}, "reason": "remuxkit keeps the picture's size",
                 "description": "The picture's width and height."}
            ]
        }"#;

        serde_json::from_str(json).unwrap()
    }

    fn listed(text: Option<&str>, width: usize) -> String {
        let table = table();
        let kept = kept_entries(&table, text);

        render(&table, &kept, text, width, &Theme::plain())
    }

    #[test]
    fn a_listing_has_each_parameter_under_its_heading_in_the_tables_order() {
        let expected = "\
made-up 1.2 · HEVC · 6 parameters

Rate control:
  mode · one of steady, capped · default steady (what most encodes want)
      How the bits are shared out.
        steady: the same quality in every frame
  zones · a text, such as 0,99,q=30
      Ranges of frames with a quality of their own.

Frame types:
  depth, deep · a whole number from 1 to 64 · default 4
      How many frames the encoder looks ahead. More frames take more
      memory and find more scene changes before they come.
      default by preset: ultrafast 1, medium 4, slow 8
  smooth · 1 or 0, as --smooth or --no-smooth · default 1
      Evens out the edges of blocks.
  cut · a whole number of 0 or more, or --no-cut for 0 · default 40
      How eagerly a new scene starts.

Stream:
  size · a text
      The picture's width and height.
      cannot be set: remuxkit keeps the picture's size
";
        assert_eq!(listed(None, 72), expected);
    }

    /// The names of the parameters that the made-up table keeps by `text`
    fn kept_by(text: &str) -> Vec<String> {
        let table = table();
        let kept = kept_entries(&table, Some(text));

        kept.iter().map(|entry| entry.name.clone()).collect()
    }

    #[test]
    fn a_text_keeps_the_parameters_that_hold_it() {
        let by_another_name = listed(Some("DEEP"), 100);
        assert!(by_another_name.starts_with("made-up 1.2 · HEVC · 1 of 6 parameters\n"));
        assert!(by_another_name.contains("\nFrame types:\n  depth, deep · "));
        assert!(!by_another_name.contains("Rate control"));

        assert_eq!(kept_by("picture's width"), ["size"], "a description");
        assert_eq!(kept_by("--zones"), ["zones"], "a name as a line writes it");
        assert_eq!(kept_by("--no-smooth"), ["smooth"], "a switch turned off");
        assert_eq!(kept_by("no-cut"), ["cut"], "the option that turns it off");
        assert_eq!(kept_by("capped"), ["mode"], "a value it takes by name");
        assert_eq!(kept_by("same quality"), ["mode"], "what a value means");
        assert_eq!(kept_by("no-depth"), [""; 0], "no option turns it off");

        assert_eq!(
            listed(Some("grain"), 100),
            "No HEVC parameter of made-up 1.2 holds \"grain\".\n"
        );
    }

    #[test]
    fn a_gpu_encoders_listing_names_its_ffmpeg_encoder_and_takes_a_switch_by_value() {
        let table = table_of(VideoCodec::Hevc, VideoEncoder::Nvenc).unwrap();
        let kept = kept_entries(table, Some("aud"));
        let listed = render(table, &kept, Some("aud"), 100, &Theme::plain());

        let heading = format!("hevc_nvenc of ffmpeg {} · HEVC · ", table.version);
        assert!(listed.starts_with(&heading), "{listed}");
        assert!(listed.contains("\n  aud · 1 or 0 · default "), "{listed}");
    }

    #[test]
    fn the_json_of_a_listing_holds_the_kept_parameters_as_the_table_has_them() {
        let table = table();
        let listed = ListedTable {
            codec: table.codec,
            encoder: table.encoder,
            library: &table.library,
            version: &table.version,
            groups: &table.groups,
            parameters: kept_entries(&table, Some("zones")),
        };
        let json = serde_json::to_value(&listed).unwrap();
        assert_eq!(json["library"], "made-up");
        assert_eq!(
            json["parameters"],
            serde_json::json!([{
                "name": "zones",
                "group": "rate",
                "reaches": "library",
                "type": {"kind": "text"},
                "example": "0,99,q=30",
                "state": "open",
                "description": "Ranges of frames with a quality of their own."
            }])
        );
    }
}
