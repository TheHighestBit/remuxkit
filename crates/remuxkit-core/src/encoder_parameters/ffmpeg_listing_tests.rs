use std::collections::BTreeMap;

use super::table::tests::whole_tables;
use super::table::{NamedValue, OptionOf, ParameterTable, Reach, TableEntry, ValueKind};
use crate::backends::ffmpeg::platform_gpu_encoders;
use crate::spec::VideoEncoder;
use crate::testing::{ffmpeg, run_tool};

/// The ends ffmpeg prints for a range that runs to the limit of its type.
/// A table leaves such an end out
const LOWEST: [&str; 4] = ["INT_MIN", "I64_MIN", "-FLT_MAX", "-DBL_MAX"];
const HIGHEST: [&str; 5] = ["INT_MAX", "UINT32_MAX", "I64_MAX", "FLT_MAX", "DBL_MAX"];

/// An option as ffmpeg's help lists it
#[derive(Debug, Default)]
struct ListedOption {
    /// ffmpeg's name of the option's type, such as `int` or `flags`
    ffmpeg_type: String,
    /// Where the option applies, such as `E..V.......`
    applies: String,
    /// The ends of the range as printed, such as `0` and `INT_MAX`
    range: Option<(String, String)>,
    default: Option<String>,
    /// Each named value, with its number where ffmpeg prints one
    values: Vec<(String, Option<i64>)>,
}

/// The options under the line `heading` of `listing`, by name. They end
/// at the next heading. `None` when the listing has no such heading
fn listed_options(listing: &str, heading: &str) -> Option<BTreeMap<String, ListedOption>> {
    let mut lines = listing.lines().skip_while(|line| *line != heading);
    lines.next()?;

    let mut options = BTreeMap::new();
    let mut current: Option<&mut ListedOption> = None;
    for line in lines.take_while(|line| !line.ends_with(" AVOptions:")) {
        let mut words = line.split_whitespace();
        if let Some(name) = line.strip_prefix("  -") {
            let name = name.split_whitespace().next().unwrap();
            let ffmpeg_type = words.nth(1).unwrap();
            let between = |start: &str| {
                let from = line.rfind(start)? + start.len();
                let length = line[from..].rfind(')')?;

                Some(&line[from..from + length])
            };
            let option = ListedOption {
                ffmpeg_type: ffmpeg_type.trim_matches(['<', '>']).to_owned(),
                applies: words.next().unwrap().to_owned(),
                range: between("(from ").and_then(|range| {
                    let (low, rest) = range.split_once(" to ")?;
                    let high = rest.split(')').next()?;

                    Some((low.to_owned(), high.to_owned()))
                }),
                default: between("(default ").map(str::to_owned),
                values: Vec::new(),
            };
            current = Some(options.entry(name.to_owned()).or_insert(option));
        } else if line.starts_with("     ")
            && let Some(option) = current.as_mut()
        {
            let name = words.next().unwrap();
            let number = words.next().and_then(|word| word.parse().ok());
            option.values.push((name.to_owned(), number));
        }
    }

    Some(options)
}

fn named(values: &[NamedValue]) -> Vec<(String, Option<i64>)> {
    (values.iter())
        .map(|named| (named.value.clone(), named.number))
        .collect()
}

/// Whether a table's end of a range is the listed one. `limits` are the
/// words ffmpeg prints for the end the table leaves out. A table also
/// leaves out a large end that ffmpeg prints rounded, as `2.68435e+08`
fn is_listed_end(table: Option<f64>, listed: &str, limits: &[&str]) -> bool {
    match table {
        Some(end) => listed.parse() == Ok(end),
        None => limits.contains(&listed) || listed.contains("e+"),
    }
}

/// What differs between an entry's kind of value and a listed option, or
/// `None`. An entry of an option for every encoder may name fewer values
/// than ffmpeg lists
fn kind_difference(entry: &TableEntry, listed: &ListedOption) -> Option<String> {
    let ffmpeg_type = listed.ffmpeg_type.as_str();
    let whole = ["int", "int64", "uint64", "unsigned"].contains(&ffmpeg_type);
    let decimal = ["float", "double"].contains(&ffmpeg_type);
    let (low, high) = listed.range.clone().unwrap_or_default();
    let same_range = |min: Option<f64>, max: Option<f64>| {
        is_listed_end(min, &low, &LOWEST) && is_listed_end(max, &high, &HIGHEST)
    };
    let same_values = |values: &[NamedValue]| {
        let values = named(values);
        if entry.option_of == OptionOf::EveryEncoder {
            values.iter().all(|value| listed.values.contains(value))
        } else {
            values == listed.values
        }
    };
    let kind = entry.kind.as_ref().expect("an entry of a whole table");
    let same = match kind {
        ValueKind::Switch => ffmpeg_type == "boolean",
        ValueKind::Whole { min, max, values } => {
            let ends = (min.map(|end| end as f64), max.map(|end| end as f64));

            whole && same_range(ends.0, ends.1) && same_values(values)
        }
        ValueKind::Decimal { min, max } => decimal && same_range(*min, *max),
        ValueKind::Choice { values } => whole && same_values(values),
        ValueKind::Flags { values } => ffmpeg_type == "flags" && same_values(values),
        ValueKind::Text => !whole && !decimal && !["boolean", "flags"].contains(&ffmpeg_type),
    };

    (!same).then(|| format!("{kind:?} against {listed:?}"))
}

/// The whole tables of the encoders this platform's bundle links
fn linked_tables() -> Vec<&'static ParameterTable> {
    let linked =
        |encoder: VideoEncoder| !encoder.on_gpu() || platform_gpu_encoders().contains(&encoder);
    let mut tables = whole_tables();
    tables.retain(|table| linked(table.encoder));

    tables
}

fn ffmpeg_encoder(table: &ParameterTable) -> &'static str {
    table.encoder.ffmpeg_encoder(table.codec).unwrap()
}

/// ffmpeg lists the options of an encoder that are the encoder's own. A
/// whole table holds each of them as an ffmpeg option, and no other of the
/// encoder's own. Each has the listed kind, range, named values and
/// default. x265 and SVT-AV1 take some of the names as parameters of the
/// library too, and a line sets those. Their tables hold the parameter
/// alone
#[test]
fn a_table_holds_its_encoders_own_ffmpeg_options_as_ffmpeg_lists_them() {
    for table in linked_tables() {
        let encoder = ffmpeg_encoder(table);
        let (listing, _) = run_tool(
            &ffmpeg(),
            &["-hide_banner", "-h", &format!("encoder={encoder}")],
        );
        let linked = listing.starts_with(&format!("Encoder {encoder} ["));
        assert!(linked, "the bundle links {encoder}: {listing}");
        // the heading names the encoder's class, `hevc_qsv encoder` for one
        let heading = listing.lines().find(|line| line.ends_with(" AVOptions:"));
        let mut listed = listed_options(&listing, heading.unwrap()).unwrap();
        let of_the_library =
            |name: &str| (table.entry(name)).is_some_and(|entry| entry.reaches == Reach::Library);
        listed.retain(|name, _| !of_the_library(name));

        let own = (table.parameters.iter()).filter(|entry| {
            let of_ffmpeg = entry.reaches == Reach::Ffmpeg && entry.option_of == OptionOf::Encoder;

            of_ffmpeg && entry.is_on_this_platform()
        });
        let own: BTreeMap<&str, &TableEntry> =
            own.map(|entry| (entry.name.as_str(), entry)).collect();
        let listed_names: Vec<&str> = listed.keys().map(String::as_str).collect();
        let table_names: Vec<&str> = own.keys().copied().collect();
        assert_eq!(table_names, listed_names, "{encoder}");

        for (name, entry) in own {
            let option = &listed[name];
            assert_eq!(kind_difference(entry, option), None, "{encoder} {name}");
            assert_eq!(entry.default, option.default, "{encoder} {name}");
        }
    }
}

/// An entry of an option for every encoder is among the ones ffmpeg lists
/// for video encoding. No listing says which of them an encoder reads. An
/// entry of the program's own is among the options the program lists for
/// one stream, ahead of every codec's
#[test]
fn an_entry_that_is_not_the_encoders_own_is_an_option_ffmpeg_lists_elsewhere() {
    let tables = linked_tables();
    if tables.is_empty() {
        return;
    }

    let (listing, _) = run_tool(&ffmpeg(), &["-hide_banner", "-h", "full"]);
    let listed = listed_options(&listing, "AVCodecContext AVOptions:").unwrap();
    for table in tables {
        let encoder = ffmpeg_encoder(table);
        for entry in &table.parameters {
            let name = entry.name.as_str();
            if entry.option_of == OptionOf::Program {
                let per_stream = format!("-{name}[:<stream_spec>] ");
                let of_the_program = (listing.lines())
                    .take_while(|line| !line.ends_with(" AVOptions:"))
                    .any(|line| line.starts_with(&per_stream));
                assert!(of_the_program, "{encoder} {name}");
            }
            if entry.option_of != OptionOf::EveryEncoder {
                continue;
            }

            let option = (listed.get(name))
                .unwrap_or_else(|| panic!("{encoder} {name}: ffmpeg lists it for every encoder"));
            let encodes_video = option.applies.starts_with('E') && option.applies.contains('V');
            assert!(encodes_video, "{encoder} {name}: {}", option.applies);
            assert_eq!(kind_difference(entry, option), None, "{encoder} {name}");
        }
    }
}

#[test]
fn a_listing_reads_into_each_options_type_range_default_and_named_values() {
    let listing = "\
Encoder made_up [A made-up encoder]:
    Threading capabilities: none
made_up AVOptions:
  -depth             <int>        E..V....... How deep (it goes) (from 1 to INT_MAX) (default 1)
  -mode              <int>        E..V....... Pick a mode (from 0 to UINT32_MAX) (default auto)
     auto            4294967295   E..V....... Pick by the rest
     2.1             63           E..V.......
  -parts             <flags>      E..V....... Parts to write (default one+two)
     one                          E..V....... The first
     two                          E..V....... The second
  -name              <string>     E..V....... A name
  -scale             <float>      E..V....... A factor (from -FLT_MAX to 1.5) (default -0.8)

other AVOptions:
  -depth             <boolean>    E..V....... Another (default false)
";
    let listed = listed_options(listing, "made_up AVOptions:").unwrap();
    let names: Vec<&str> = listed.keys().map(String::as_str).collect();
    assert_eq!(names, ["depth", "mode", "name", "parts", "scale"]);

    let range = |low: &str, high: &str| Some((low.to_owned(), high.to_owned()));
    let depth = &listed["depth"];
    assert_eq!(
        (depth.ffmpeg_type.as_str(), depth.applies.as_str()),
        ("int", "E..V.......")
    );
    assert_eq!(depth.range, range("1", "INT_MAX"));
    assert_eq!(depth.default.as_deref(), Some("1"));
    assert!(depth.values.is_empty());

    let mode = &listed["mode"];
    assert_eq!(mode.default.as_deref(), Some("auto"));
    let values = [
        ("auto".to_owned(), Some(4294967295)),
        ("2.1".to_owned(), Some(63)),
    ];
    assert_eq!(mode.values, values);

    let parts = &listed["parts"];
    assert_eq!((parts.ffmpeg_type.as_str(), &parts.range), ("flags", &None));
    assert_eq!(parts.default.as_deref(), Some("one+two"));
    assert_eq!(
        parts.values,
        [("one".to_owned(), None), ("two".to_owned(), None)]
    );

    assert_eq!(listed["name"].default, None);
    assert_eq!(listed["scale"].range, range("-FLT_MAX", "1.5"));
    assert_eq!(listed["scale"].default.as_deref(), Some("-0.8"));

    assert!(listed_options(listing, "absent AVOptions:").is_none());
}
