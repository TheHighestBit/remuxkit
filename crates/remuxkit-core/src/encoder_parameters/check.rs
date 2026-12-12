use std::collections::HashSet;

use super::table::{EntryState, NamedValue, ParameterTable, Reach, TableEntry, ValueKind};
use crate::backends::ffmpeg::Platform;
use crate::spec::{EncoderParameters, VideoCodec};

/// How alike a name must be to a name of the table to be offered in its
/// place, on Jaro-Winkler's scale of 0 to 1
const NEAR_ENOUGH: f64 = 0.8;

/// What stops a parameter of a line from reaching its encoder
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterProblem {
    /// The table has no parameter of the name. `nearest` is the table's
    /// name most like it
    Unknown { nearest: Option<String> },
    /// The line gives the parameter more than once
    Twice,
    /// A line cannot set the parameter. `reason` is the table's
    Closed { reason: String },
    /// The value is empty, or spaces alone
    NoValue,
    /// The parameter does not take the value. `takes` words what it takes
    Value { value: String, takes: String },
}

/// Each parameter of `parameters` that the encoder of `table` cannot be
/// given, by the name the line calls it, in the line's order. A parameter
/// the line gives several times is named once, at its second place. It
/// counts under any of its names
pub fn parameter_problems(
    table: &ParameterTable,
    parameters: &EncoderParameters,
) -> Vec<(String, ParameterProblem)> {
    let (mut seen, mut repeated) = (HashSet::new(), HashSet::new());
    let mut problems = Vec::new();
    for parameter in parameters.iter() {
        let name = parameter.name.as_str();
        let entry = table.entry(name);
        let own_name = entry.map_or(name, |entry| entry.name.as_str());
        let problem = if !seen.insert(own_name) {
            repeated.insert(own_name).then_some(ParameterProblem::Twice)
        } else if let Some(entry) = entry {
            entry_problem(table, entry, &parameter.value)
        } else {
            Some(ParameterProblem::Unknown {
                nearest: nearest_name(table, name),
            })
        };
        problems.extend(problem.map(|problem| (name.to_owned(), problem)));
    }

    problems
}

fn nearest_name(table: &ParameterTable, name: &str) -> Option<String> {
    let likeness = |entry: &&TableEntry| strsim::jaro_winkler(name, &entry.name);
    let nearest = (table.parameters.iter()).max_by(|a, b| likeness(a).total_cmp(&likeness(b)))?;

    (likeness(&nearest) >= NEAR_ENOUGH).then(|| nearest.name.clone())
}

fn entry_problem(
    table: &ParameterTable,
    entry: &TableEntry,
    value: &str,
) -> Option<ParameterProblem> {
    if !entry.is_on_this_platform() {
        let names = (entry.platforms.iter().flatten()).map(|platform| match platform {
            Platform::Windows => "Windows",
            Platform::Linux => "Linux",
            Platform::MacOs => "macOS",
        });
        let reason = format!(
            "ffmpeg has it on {} only",
            names.collect::<Vec<_>>().join(" and ")
        );
        return Some(ParameterProblem::Closed { reason });
    }

    let settable = matches!(entry.state, EntryState::Open | EntryState::FilledIn);
    if !settable {
        let reason = entry.reason.clone().unwrap_or_default();
        return Some(ParameterProblem::Closed { reason });
    }

    // ffmpeg trims the ends of a value inside a library's option, and
    // fails the whole option on what is left empty
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(ParameterProblem::NoValue);
    }

    let kind = entry.kind.as_ref()?;
    let taken = match (entry.reaches, table.codec) {
        (Reach::Ffmpeg, _) => ffmpeg_takes(kind, entry.default.as_deref() == Some("auto"), value),
        (Reach::Library, VideoCodec::Hevc) => library_takes(kind, trimmed, false),
        (Reach::Library, VideoCodec::Av1) => library_takes(kind, trimmed, true),
    };

    (!taken).then(|| ParameterProblem::Value {
        value: value.to_owned(),
        takes: kind.takes(),
    })
}

/// Whether ffmpeg reads `value` as a value of `kind`. `takes_auto` says
/// that a switch has an `auto` setting. ffmpeg drops the spaces around a
/// number or a name, and reads a switch's word with them
fn ffmpeg_takes(kind: &ValueKind, takes_auto: bool, value: &str) -> bool {
    let trimmed = value.trim();
    match kind {
        ValueKind::Switch => is_switch_value(value, takes_auto),
        ValueKind::Whole { min, max, values } => {
            let in_range = |number: f64| {
                let (min, max) = (min.map(|end| end as f64), max.map(|end| end as f64));

                number.fract() == 0.0 && is_within(number, min, max)
            };

            is_named(values, trimmed) || number(trimmed).is_some_and(in_range)
        }
        ValueKind::Decimal { min, max } => {
            let ratio = trimmed.split_once('/').and_then(|(above, below)| {
                let below = number(below).filter(|below| *below != 0.0)?;

                Some(number(above)? / below)
            });

            (ratio.or_else(|| number(trimmed))).is_some_and(|number| is_within(number, *min, *max))
        }
        ValueKind::Choice { values } => {
            let numbered = |number: f64| {
                (values.iter()).any(|named| named.number.map(|n| n as f64) == Some(number))
            };

            is_named(values, trimmed) || number(trimmed).is_some_and(numbered)
        }
        ValueKind::Flags { values } => is_flags_value(values, trimmed),
        ValueKind::Text => true,
    }
}

/// Whether x265 or SVT-AV1 reads `value` as a value of `kind`. ffmpeg
/// hands a library's parameter over unread, so the library's own reading
/// counts. Both have three words each way for a switch, and no size
/// letters after a number. `svt_av1` says which of the two reads.
/// SVT-AV1 takes a switch's words in any case, as `TRUE`. It compares
/// the number of a named value as text, so `01` is no `1`
fn library_takes(kind: &ValueKind, value: &str, svt_av1: bool) -> bool {
    let numbered = |values: &[NamedValue], number: f64| {
        (values.iter()).any(|named| named.number.map(|n| n as f64) == Some(number))
    };

    match kind {
        ValueKind::Switch => {
            let word = match svt_av1 {
                true => value.to_ascii_lowercase(),
                false => value.to_owned(),
            };

            ["1", "0"].contains(&value) || ["true", "yes", "false", "no"].contains(&word.as_str())
        }
        ValueKind::Whole { min, max, values } => {
            let (min, max) = (min.map(|end| end as f64), max.map(|end| end as f64));
            let in_range = |number: f64| is_within(number, min, max);

            is_named(values, value) || c_whole_number(value).is_some_and(in_range)
        }
        ValueKind::Decimal { min, max } => {
            let number = value.parse().ok().filter(|number: &f64| number.is_finite());

            number.is_some_and(|number| is_within(number, *min, *max))
        }
        ValueKind::Choice { values } => {
            let as_written = |number: f64| !svt_av1 || number.to_string() == value;
            let by_number = c_whole_number(value)
                .is_some_and(|number| numbered(values, number) && as_written(number));

            is_named(values, value) || by_number
        }
        ValueKind::Flags { .. } | ValueKind::Text => true,
    }
}

/// The whole number that C's `strtol` reads from all of `text` at base 0:
/// decimal digits, hexadecimal ones after `0x`, or octal ones after a `0`
fn c_whole_number(text: &str) -> Option<f64> {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(digits) => (-1.0, digits),
        None => (1.0, text.strip_prefix('+').unwrap_or(text)),
    };
    let hexadecimal = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"));
    let (radix, digits) = match hexadecimal {
        Some(digits) => (16, digits),
        None if digits.len() > 1 && digits.starts_with('0') => (8, &digits[1..]),
        None => (10, digits),
    };
    let all_digits = !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix));
    let number = u64::from_str_radix(digits, radix)
        .ok()
        .filter(|_| all_digits)?;

    Some(sign * number as f64)
}

fn is_named(values: &[NamedValue], value: &str) -> bool {
    values.iter().any(|named| named.value == value)
}

fn is_within(number: f64, min: Option<f64>, max: Option<f64>) -> bool {
    min.is_none_or(|min| number >= min) && max.is_none_or(|max| number <= max)
}

/// The number ffmpeg reads from `text`: digits, with a fraction or not,
/// then one of the size letters `k`, `K`, `M`, `G` and `T` or none. An
/// `i` after the letter counts in 1024s, and a `B` at the end multiplies
/// by 8. ffmpeg reads whole expressions too, which this does not
fn number(text: &str) -> Option<f64> {
    let digits_end = text
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+')))
        .unwrap_or(text.len());
    let (digits, letters) = text.split_at(digits_end);
    let number: f64 = digits.parse().ok()?;

    let (letters, bits) = match letters.strip_suffix('B') {
        Some(letters) => (letters, 8.0),
        None => (letters, 1.0),
    };
    let (letter, binary) = match letters.strip_suffix('i') {
        Some(letter) => (letter, true),
        None => (letters, false),
    };
    let thousands = match letter {
        "" if !binary => 0,
        "k" | "K" => 1,
        "M" => 2,
        "G" => 3,
        "T" => 4,
        _ => return None,
    };
    let step: f64 = if binary { 1024.0 } else { 1000.0 };

    Some(number * step.powi(thousands) * bits)
}

/// Whether ffmpeg reads `value` as a switch's. `auto` leaves the choice to
/// the encoder, where the switch has such a setting. ffmpeg reads the
/// other words in any case, and `auto` as written
fn is_switch_value(value: &str, takes_auto: bool) -> bool {
    const WORDS: [&str; 14] = [
        "1", "true", "y", "yes", "enable", "enabled", "on", "0", "false", "n", "no", "disable",
        "disabled", "off",
    ];
    let word = value.to_ascii_lowercase();

    WORDS.contains(&word.as_str()) || (takes_auto && value == "auto")
}

/// Whether `value` joins names of `values` as ffmpeg reads flags: each
/// after a `+` or a `-`, which the first may lack. ffmpeg takes a whole
/// number too, which sets the flags by their bits. That is refused, since
/// it sets a flag the table leaves out as well
fn is_flags_value(values: &[NamedValue], value: &str) -> bool {
    let names = value.strip_prefix(['+', '-']).unwrap_or(value);

    names.split(['+', '-']).all(|name| is_named(values, name))
}

impl ValueKind {
    /// What a parameter of the kind takes, in the words of a refusal:
    /// `a whole number from 0 to 51`
    pub fn takes(&self) -> String {
        let names = |values: &[NamedValue]| {
            let names: Vec<&str> = values.iter().map(|named| named.value.as_str()).collect();

            names.join(", ")
        };
        let range = |min: Option<String>, max: Option<String>| match (min, max) {
            (Some(min), Some(max)) => format!(" from {min} to {max}"),
            (Some(min), None) => format!(" of {min} or more"),
            (None, Some(max)) => format!(" of {max} or less"),
            (None, None) => String::new(),
        };
        let text = |end: &Option<_>| end.as_ref().map(ToString::to_string);

        match self {
            ValueKind::Switch => "1 or 0".to_owned(),
            ValueKind::Whole { min, max, values } => {
                let ends = range(
                    min.map(|end| end.to_string()),
                    max.map(|end| end.to_string()),
                );
                let named = if values.is_empty() {
                    String::new()
                } else {
                    format!(", or one of {}", names(values))
                };

                format!("a whole number{ends}{named}")
            }
            ValueKind::Decimal { min, max } => format!("a number{}", range(text(min), text(max))),
            ValueKind::Choice { values } => format!("one of {}", names(values)),
            ValueKind::Flags { values } => format!("any of {}, joined by +", names(values)),
            ValueKind::Text => "a text".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::Parameter;

    fn table() -> ParameterTable {
        let json = r#"{
            "codec": "hevc",
            "encoder": "vulkan",
            "library": "made-up",
            "version": "1",
            "parameters": [
                {"name": "depth", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "whole", "min": 1, "max": 64}},
                {"name": "rate", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "whole", "min": 0}},
                {"name": "step", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "whole", "min": -1, "max": 51,
                          "values": [{"value": "auto", "number": -1}]}},
                {"name": "mode", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "choice", "values": [
                     {"value": "auto", "number": 4294967295},
                     {"value": "cqp", "number": 1},
                     {"value": "2.1", "number": 63}]}},
                {"name": "factor", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "decimal", "max": 1.5}},
                {"name": "parts", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "flags", "values": [{"value": "one"}, {"value": "two"}]}},
                {"name": "fast", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "switch"}},
                {"name": "smart", "reaches": "ffmpeg", "state": "open", "default": "auto",
                 "type": {"kind": "switch"}},
                {"name": "note", "other_names": ["remark"], "reaches": "ffmpeg",
                 "state": "open", "type": {"kind": "text"}},
                {"name": "level", "reaches": "ffmpeg", "state": "filled_in",
                 "type": {"kind": "whole", "min": 0, "max": 9}, "reason": "filled"},
                {"name": "profile", "reaches": "ffmpeg", "state": "owned",
                 "type": {"kind": "whole"}, "reason": "the depth decides it"},
                {"name": "stats", "reaches": "ffmpeg", "state": "refused",
                 "type": {"kind": "text"}, "reason": "it writes a file"},
                {"name": "views", "reaches": "ffmpeg", "state": "absent",
                 "type": {"kind": "whole"}, "reason": "this build has none"},
                {"name": "pair", "reaches": "ffmpeg", "state": "open", "platforms": ["windows"]},
                {"name": "lone", "reaches": "ffmpeg", "state": "open",
                 "platforms": ["linux", "macos"]},
                {"name": "bare", "reaches": "ffmpeg", "state": "open"}
            ]
        }"#;

        serde_json::from_str(json).unwrap()
    }

    fn problems(line: &[(&str, &str)]) -> Vec<(String, ParameterProblem)> {
        let parameters = (line.iter()).map(|(name, value)| Parameter::new(*name, *value));

        parameter_problems(&table(), &EncoderParameters::new(parameters.collect()))
    }

    /// Whether the made-up table's parameter `name` takes `value`
    fn takes(name: &str, value: &str) -> bool {
        match problems(&[(name, value)])[..] {
            [] => true,
            [(_, ParameterProblem::Value { .. })] => false,
            ref other => panic!("{name}={value}: {other:?}"),
        }
    }

    /// Whether the CPU encoder of `codec` is given `value` for the
    /// parameter `name` of a made-up table of its own. `through` reaches
    /// it as an ffmpeg option
    fn library_takes(codec: &str, name: &str, value: &str) -> bool {
        let json = r#"{
            "codec": "CODEC",
            "encoder": "cpu",
            "library": "made-up",
            "version": "1",
            "parameters": [
                {"name": "smooth", "reaches": "library", "state": "open",
                 "type": {"kind": "switch"}},
                {"name": "depth", "reaches": "library", "state": "open",
                 "type": {"kind": "whole", "min": 1, "max": 16}},
                {"name": "factor", "reaches": "library", "state": "open",
                 "type": {"kind": "decimal", "min": 0, "max": 51}},
                {"name": "search", "reaches": "library", "state": "open",
                 "type": {"kind": "choice", "values": [
                     {"value": "dia", "number": 0}, {"value": "hex", "number": 1}]}},
                {"name": "through", "reaches": "ffmpeg", "state": "open",
                 "type": {"kind": "whole", "min": 0}}
            ]
        }"#;
        let table: ParameterTable = serde_json::from_str(&json.replace("CODEC", codec)).unwrap();
        let line = EncoderParameters::new(vec![Parameter::new(name, value)]);

        match parameter_problems(&table, &line)[..] {
            [] => true,
            [(_, ParameterProblem::Value { .. })] => false,
            ref other => panic!("{name}={value}: {other:?}"),
        }
    }

    #[test]
    fn a_library_reads_its_own_parameters_values_in_its_own_way() {
        let x265_takes = |name: &str, value: &str| library_takes("hevc", name, value);
        let svt_av1_takes = |name: &str, value: &str| library_takes("av1", name, value);

        for word in ["1", "true", "yes", "0", "false", "no"] {
            assert!(x265_takes("smooth", word), "{word}");
            assert!(svt_av1_takes("smooth", word), "{word}");
        }
        for word in ["on", "off", "auto", "y"] {
            assert!(!x265_takes("smooth", word), "{word}");
            assert!(!svt_av1_takes("smooth", word), "{word}");
        }
        assert!(!x265_takes("smooth", "TRUE") && svt_av1_takes("smooth", "TRUE"));
        assert!(svt_av1_takes("depth", "0x10") && !svt_av1_takes("depth", "3k"));

        for number in ["3", "+3", "0x10", "010", " 3 "] {
            assert!(x265_takes("depth", number), "{number}");
        }
        for number in ["0", "17", "0x11", "3.0", "3k", "three", "0x", "-"] {
            assert!(!x265_takes("depth", number), "{number}");
        }

        for number in ["18", "18.5", "1e1", ".5"] {
            assert!(x265_takes("factor", number), "{number}");
        }
        for number in ["18,5", "5M", "52", "-1", "inf", "6/5"] {
            assert!(!x265_takes("factor", number), "{number}");
        }

        assert!(x265_takes("search", "hex") && x265_takes("search", "1"));
        assert!(!x265_takes("search", "star") && !x265_takes("search", "2"));
        assert!(x265_takes("search", "01") && x265_takes("search", "0x1"));
        assert!(svt_av1_takes("search", "1") && !svt_av1_takes("search", "01"));

        // ffmpeg reads an option of its own, whatever the library is
        assert!(x265_takes("through", "5M"));
    }

    #[test]
    fn a_line_of_values_its_parameters_take_has_no_problem() {
        let line = [
            ("depth", "64"),
            ("rate", "2.5M"),
            ("step", "auto"),
            ("mode", "cqp"),
            ("factor", "6/5"),
            ("parts", "+one-two"),
            ("fast", "1"),
            ("note", "a b"),
            ("level", "3"),
            ("bare", "anything"),
        ];
        assert_eq!(problems(&line), []);
    }

    #[test]
    fn a_name_the_table_lacks_is_unknown_and_the_nearest_name_is_offered() {
        let unknown = |nearest: Option<&str>| ParameterProblem::Unknown {
            nearest: nearest.map(str::to_owned),
        };
        let found = problems(&[("dept", "2"), ("leve", "1"), ("zzz", "1"), ("mode", "cqp")]);
        let expected = [
            ("dept".to_owned(), unknown(Some("depth"))),
            ("leve".to_owned(), unknown(Some("level"))),
            ("zzz".to_owned(), unknown(None)),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn a_name_given_several_times_is_named_once() {
        let line = [
            ("depth", "2"),
            ("fast", "1"),
            ("depth", "x"),
            ("depth", "3"),
        ];
        assert_eq!(
            problems(&line),
            [("depth".to_owned(), ParameterProblem::Twice)]
        );
    }

    #[test]
    fn a_parameter_goes_by_its_other_names_too_and_counts_once_under_all_of_them() {
        assert_eq!(problems(&[("remark", "a b")]), []);

        let line = [("remark", "a"), ("fast", "1"), ("note", "b")];
        assert_eq!(
            problems(&line),
            [("note".to_owned(), ParameterProblem::Twice)]
        );
    }

    #[test]
    fn an_owned_a_refused_and_an_absent_parameter_give_the_tables_reason() {
        let closed = |name: &str, reason: &str| {
            let reason = reason.to_owned();

            (name.to_owned(), ParameterProblem::Closed { reason })
        };
        let found = problems(&[("profile", "1"), ("stats", "a.log"), ("views", "")]);
        let expected = [
            closed("profile", "the depth decides it"),
            closed("stats", "it writes a file"),
            closed("views", "this build has none"),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn a_parameter_of_another_platforms_ffmpeg_is_closed_here() {
        let closed = |name: &str, reason: &str| {
            let reason = reason.to_owned();

            (name.to_owned(), ParameterProblem::Closed { reason })
        };
        let elsewhere = match Platform::current() {
            Platform::Windows => closed("lone", "ffmpeg has it on Linux and macOS only"),
            Platform::Linux | Platform::MacOs => closed("pair", "ffmpeg has it on Windows only"),
        };
        assert_eq!(problems(&[("pair", "1"), ("lone", "1")]), [elsewhere]);
    }

    #[test]
    fn a_value_that_is_empty_or_spaces_alone_is_no_value() {
        for (name, value) in [("depth", ""), ("note", "  "), ("bare", "\t"), ("mode", " ")] {
            let found = problems(&[(name, value)]);
            assert_eq!(found, [(name.to_owned(), ParameterProblem::NoValue)]);
        }
    }

    #[test]
    fn a_whole_number_is_held_to_its_range_and_reads_ffmpegs_size_letters() {
        for value in ["1", "64", " 8 ", "+8"] {
            assert!(takes("depth", value), "{value}");
        }
        for value in ["0", "65", "8.5", "8x", "2*4", "k", "1e1", "auto"] {
            assert!(!takes("depth", value), "{value}");
        }

        for value in [
            "0", "5000", "5k", "5K", "5M", "2.5M", "1G", "1T", "8Mi", "1kB", "1KiB",
        ] {
            assert!(takes("rate", value), "{value}");
        }
        for value in ["-1", "5m", "5i", "5MM", "2.5", "0.0015k", "M5"] {
            assert!(!takes("rate", value), "{value}");
        }

        assert!(takes("step", "auto") && takes("step", "-1") && takes("step", "51"));
        assert!(!takes("step", "52") && !takes("step", "Auto") && !takes("step", "-2"));
    }

    #[test]
    fn a_choice_is_taken_by_a_name_or_by_the_number_of_one() {
        for value in ["auto", "cqp", "2.1", "1", "63", "4294967295"] {
            assert!(takes("mode", value), "{value}");
        }
        for value in ["vbr", "2", "0", "CQP", "cqp+auto"] {
            assert!(!takes("mode", value), "{value}");
        }
    }

    #[test]
    fn a_number_with_a_fraction_is_held_to_its_range_and_may_be_a_ratio() {
        for value in ["1.5", "-800", "0", "6/5", "3/2", "1k/1000"] {
            assert!(takes("factor", value), "{value}");
        }
        for value in ["1.6", "8/5", "1/0", "a/b", "/", "one"] {
            assert!(!takes("factor", value), "{value}");
        }
    }

    #[test]
    fn flags_join_the_tables_names_with_a_sign_before_each() {
        for value in ["one", "+one", "-one", "one+two", "+one-two"] {
            assert!(takes("parts", value), "{value}");
        }
        for value in ["three", "one+three", "one,two", "+", "one+", "one two"] {
            assert!(!takes("parts", value), "{value}");
        }
        // a number sets by their bits the flags the table leaves out too
        assert!(!takes("parts", "0") && !takes("parts", "3"));
    }

    #[test]
    fn a_switch_takes_ffmpegs_words_and_auto_where_it_starts_there() {
        for value in [
            "1", "0", "true", "False", "yes", "n", "on", "off", "enabled", "disable",
        ] {
            assert!(takes("fast", value), "{value}");
        }
        for value in ["2", "auto", "-1", "maybe", "1 ", " on"] {
            assert!(!takes("fast", value), "{value}");
        }
        assert!(takes("smart", "auto") && takes("smart", "1"));
        assert!(!takes("smart", "AUTO") && !takes("smart", "Auto"));
    }

    #[test]
    fn a_refusal_words_what_the_parameter_takes() {
        let words = |name: &str| match &problems(&[(name, "?")])[..] {
            [(_, ParameterProblem::Value { value, takes })] if value == "?" => takes.clone(),
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(words("depth"), "a whole number from 1 to 64");
        assert_eq!(words("rate"), "a whole number of 0 or more");
        assert_eq!(
            words("step"),
            "a whole number from -1 to 51, or one of auto"
        );
        assert_eq!(words("mode"), "one of auto, cqp, 2.1");
        assert_eq!(words("factor"), "a number of 1.5 or less");
        assert_eq!(words("parts"), "any of one, two, joined by +");
        assert_eq!(words("fast"), "1 or 0");
    }
}
