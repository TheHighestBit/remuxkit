use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::table::{
    EntryState, NamedValue, ParameterTable, Reach, TableEntry, ValueKind, table_of,
};
use crate::spec::{VideoCodec, VideoEncoder};
use crate::testing::{ffmpeg, ffmpeg_to_file};

const PINS: &str = include_str!("../../../../ci/ffmpeg/pins.txt");

/// The library of a CPU encoder
struct Library {
    /// Its name in `pins.txt`
    pinned_as: &'static str,
    codec: VideoCodec,
    /// Its parameters, as `ci/encoders/names.py` reads them out of the
    /// pinned source
    names: &'static str,
    ffmpeg_encoder: &'static str,
    /// The ffmpeg option whose value holds the library's own parameters
    parameters_option: &'static str,
    /// What ffmpeg prints for a parameter the library does not read. x265
    /// has one line for a name and one for a value, SVT-AV1 one for both
    refusals: &'static [&'static str],
}

const X265: Library = Library {
    pinned_as: "x265",
    codec: VideoCodec::Hevc,
    names: include_str!("tables/libx265.names.txt"),
    ffmpeg_encoder: "libx265",
    parameters_option: "-x265-params",
    refusals: &["Unknown option: ", "Invalid value for "],
};

const SVT_AV1: Library = Library {
    pinned_as: "svt-av1",
    codec: VideoCodec::Av1,
    names: include_str!("tables/libsvtav1.names.txt"),
    ffmpeg_encoder: "libsvtav1",
    parameters_option: "-svtav1-params",
    refusals: &["Error parsing option "],
};

impl Library {
    fn table(&self) -> &'static ParameterTable {
        table_of(self.codec, VideoEncoder::Cpu).unwrap()
    }
}

const X265_PRESETS: [&str; 10] = [
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

fn library_entries(table: &ParameterTable) -> impl Iterator<Item = &TableEntry> {
    let of_the_library = |entry: &&TableEntry| entry.reaches == Reach::Library;

    table.parameters.iter().filter(of_the_library)
}

/// The spellings of each parameter of a listing of names
fn listed_spellings(listing: &'static str) -> BTreeSet<BTreeSet<&'static str>> {
    let spellings = |line: &'static str| {
        let names = line.split(" [").next().unwrap();

        names.split(' ').collect()
    };

    listing.lines().skip(1).map(spellings).collect()
}

#[test]
fn a_listing_of_names_is_read_from_the_archive_that_is_pinned() {
    for library in [X265, SVT_AV1] {
        let name = library.pinned_as;
        let pinned = PINS.lines().find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let of_the_library = fields.first() == Some(&name);

            of_the_library.then(|| format!("{name} {} {}", fields[1], fields[fields.len() - 1]))
        });
        assert_eq!(library.names.lines().next(), pinned.as_deref());
    }
}

#[test]
fn a_cpu_encoders_table_holds_each_parameter_of_the_listing_by_all_its_spellings_and_no_other() {
    for library in [X265, SVT_AV1] {
        let table: BTreeSet<BTreeSet<&str>> = library_entries(library.table())
            .map(|entry| entry.names().collect())
            .collect();
        assert_eq!(
            table,
            listed_spellings(library.names),
            "{}",
            library.pinned_as
        );
    }
}

/// The settings that an x265 encode of one frame at `preset` records in
/// its stream, by name. A switch is recorded as `1` or `0`
fn recorded_settings(preset: &str, dir: &Path) -> BTreeMap<String, String> {
    let args = [
        &["-f", "lavfi", "-i", "testsrc2=s=1920x1080:r=24"][..],
        &["-frames:v", "1", "-pix_fmt", "yuv420p10le"],
        &["-c:v", "libx265", "-preset", preset, "-f", "hevc"],
    ];
    let stream = std::fs::read(ffmpeg_to_file(dir, "one.hevc", &args.concat())).unwrap();
    let marker = b"options: ";
    let start = (stream.windows(marker.len())).position(|window| window == marker);
    let settings = &stream[start.unwrap() + marker.len()..];
    let end = settings
        .iter()
        .position(|byte| !(b' '..=b'~').contains(byte));
    let settings = std::str::from_utf8(&settings[..end.unwrap()]).unwrap();
    // x265 4.3 writes no space before this name
    let settings = settings.replace("conformance-window-offsets", " conformance-window-offsets");

    let named = |setting: &str| match (setting.split_once('='), setting.strip_prefix("no-")) {
        (Some((name, value)), _) => (name.to_owned(), value.to_owned()),
        (None, Some(name)) => (name.to_owned(), "0".to_owned()),
        (None, None) => (setting.to_owned(), "1".to_owned()),
    };

    settings.split_whitespace().map(named).collect()
}

/// Whether two values are the same text or the same number. x265 records
/// a `crf` of 28 as `28.0`
fn is_same_value(one: &str, other: &str) -> bool {
    let same_number =
        matches!((one.parse::<f64>(), other.parse::<f64>()), (Ok(a), Ok(b)) if a == b);

    one == other || same_number
}

/// The parameters x265 records in another form than a line gives them.
/// Under `cll` it records the values of `max-cll`. `scenecut-bias` is
/// given in percent and recorded as a share of 1. `overscan` and
/// `refine-analysis-type` are given as words and recorded as numbers
const RECORDED_IN_ANOTHER_FORM: [&str; 4] =
    ["cll", "scenecut-bias", "overscan", "refine-analysis-type"];

/// x265 records most of its settings in the stream. With no parameter
/// given, each is the table's default for the preset. An `auto` default
/// follows the picture or the machine, and is not compared. SVT-AV1
/// records nothing, so no test holds its defaults
#[test]
fn x265s_table_gives_the_default_that_an_encode_records_at_each_preset() {
    let dir = tempfile::tempdir().unwrap();
    for preset in X265_PRESETS {
        let recorded = recorded_settings(preset, dir.path());
        let compared = library_entries(X265.table())
            .filter(|entry| !RECORDED_IN_ANOTHER_FORM.contains(&entry.name.as_str()));
        for entry in compared {
            let default = entry
                .default
                .as_deref()
                .filter(|default| *default != "auto");
            let found = entry.names().find_map(|name| recorded.get(name));
            let (Some(default), Some(found)) = (default, found) else {
                continue;
            };

            let of_the_preset = entry.default_by_preset.get(preset);
            let expected = of_the_preset.map_or(default, String::as_str);
            assert!(
                is_same_value(expected, found),
                "{} at {preset}: {expected} against {found}",
                entry.name
            );
        }
    }
}

#[test]
fn a_default_by_preset_is_of_one_of_x265s_presets_and_differs_from_the_default() {
    for entry in library_entries(X265.table()) {
        for (preset, value) in &entry.default_by_preset {
            assert!(
                X265_PRESETS.contains(&preset.as_str()),
                "{} {preset}",
                entry.name
            );
            assert_ne!(
                Some(value),
                entry.default.as_ref(),
                "{} {preset}",
                entry.name
            );
        }
    }
}

/// The instruction sets that SVT-AV1's `asm` names on an Arm processor
const ARM_SETS: [&str; 6] = ["neon", "crc32", "neon_dotprod", "neon_i8mm", "sve", "sve2"];

/// The instruction sets that SVT-AV1's `asm` names on an x86 processor,
/// and the numbers that only an x86 processor's sets reach
const X86_SETS: [&str; 16] = [
    "mmx",
    "sse",
    "sse2",
    "sse3",
    "ssse3",
    "sse4_1",
    "sse4_2",
    "avx",
    "avx2",
    "avx512",
    "avx512icl",
    "7",
    "8",
    "9",
    "10",
    "11",
];

/// Whether `value` names an instruction set of a processor this build is
/// not for. SVT-AV1 reads the names of its own processor only
fn is_a_set_of_another_processor(library: &Library, name: &str, value: &str) -> bool {
    let others = match cfg!(target_arch = "aarch64") {
        true => &X86_SETS[..],
        false => &ARM_SETS[..],
    };

    library.ffmpeg_encoder == "libsvtav1" && name == "asm" && others.contains(&value)
}

/// The values of `entry` that its table names: each word of a switch, the
/// ends of a range and its default, each named value and its number, a
/// text's example, and the value that turns the parameter off. A whole
/// number stands in where the table names none
fn values_of_its_kind(entry: &TableEntry) -> Vec<String> {
    let default = entry.default.clone().filter(|default| default != "auto");
    let named = |values: &[NamedValue]| {
        let names = values.iter().map(|value| value.value.clone());
        let numbers = (values.iter()).filter_map(|value| Some(value.number?.to_string()));

        names.chain(numbers).collect::<Vec<String>>()
    };
    let kind = (entry.kind.as_ref()).expect("each entry of a table has its kind");
    let mut values = match kind {
        ValueKind::Switch => ["1", "true", "yes", "0", "false", "no"]
            .map(str::to_owned)
            .to_vec(),
        ValueKind::Whole { min, max, values } => {
            let ends = [*min, *max].into_iter().flatten();
            let in_range = |number: &i64| {
                min.is_none_or(|min| *number >= min) && max.is_none_or(|max| *number <= max)
            };
            let default = default.and_then(|default| default.parse::<i64>().ok());
            let numbers = ends.chain(default.filter(in_range));

            (numbers.map(|number| number.to_string()))
                .chain(named(values))
                .collect()
        }
        ValueKind::Decimal { min, max } => {
            let ends = [*min, *max].into_iter().flatten();
            let in_range = |number: &f64| {
                min.is_none_or(|min| *number >= min) && max.is_none_or(|max| *number <= max)
            };
            let default = default.and_then(|default| default.parse::<f64>().ok());
            let numbers = ends.chain(default.filter(in_range));

            numbers.map(|number| number.to_string()).collect()
        }
        ValueKind::Choice { values } | ValueKind::Flags { values } => named(values),
        ValueKind::Text => entry.example.clone().or(default).into_iter().collect(),
    };
    values.extend(entry.off.clone());
    if values.is_empty() {
        values.push("1".to_owned());
    }

    values
}

/// What ffmpeg prints when it gives `library` the `parameters` for one
/// small frame, from a working folder of its own. The encoder may fail to
/// open
fn answer(library: &Library, parameters: &[(&str, String)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    // ffmpeg reads these three characters of a value as its own
    let escaped = |value: &str| {
        let value = value.replace('\\', "\\\\");

        value.replace(':', "\\:").replace('\'', "\\'")
    };
    let pairs: Vec<String> = (parameters.iter())
        .map(|(name, value)| format!("{name}={}", escaped(value)))
        .collect();
    let args = [
        &["-hide_banner", "-v", "warning", "-f", "lavfi"][..],
        &["-i", "testsrc2=s=128x72:r=24", "-frames:v", "1"],
        &["-c:v", library.ffmpeg_encoder],
        &[library.parameters_option, &pairs.join(":")],
        &["-f", "null", "-"],
    ];
    let mut command = ffmpeg().blocking_command();
    let output = command.args(args.concat()).current_dir(dir.path()).output();

    String::from_utf8_lossy(&output.unwrap().stderr).into_owned()
}

/// ffmpeg warns of a name a library does not have and of a value it does
/// not read, and encodes without the parameter. So the table check is the
/// one gate for a value. The linked library must read every value the
/// table names for a parameter that is not absent: a switch the parser
/// reads as a number takes no `true`. Each run gives every parameter the
/// next of its values, and leaves out one that has no more
#[test]
fn a_linked_library_reads_each_value_its_table_names_for_a_parameter() {
    for library in [X265, SVT_AV1] {
        let present =
            library_entries(library.table()).filter(|entry| entry.state != EntryState::Absent);
        let named: Vec<(&str, Vec<String>)> = present
            .map(|entry| {
                let name = entry.name.as_str();
                let mut values = values_of_its_kind(entry);
                values.retain(|value| !is_a_set_of_another_processor(&library, name, value));

                (name, values)
            })
            .collect();
        let most = named.iter().map(|(_, values)| values.len()).max().unwrap();

        for run in 0..most {
            let parameters: Vec<(&str, String)> = (named.iter())
                .filter_map(|(name, values)| Some((*name, values.get(run)?.clone())))
                .collect();
            let answer = answer(&library, &parameters);

            let refused = |line: &&str| {
                library
                    .refusals
                    .iter()
                    .any(|refusal| line.contains(refusal))
            };
            let refusals: Vec<&str> = answer.lines().filter(refused).collect();
            assert_eq!(refusals, [""; 0], "run {run}: {answer}");
        }
    }
}

/// An x265 name with `alpha` in front makes ffmpeg refuse to open the
/// encoder, and read no parameter after it. So each absent name gets a
/// run of its own
#[test]
fn a_linked_library_lacks_each_parameter_its_table_calls_absent() {
    for library in [X265, SVT_AV1] {
        let absent =
            library_entries(library.table()).filter(|entry| entry.state == EntryState::Absent);
        for entry in absent {
            let answer = answer(&library, &[(&entry.name, "1".to_owned())]);
            let named = |refusal: &&str| answer.contains(&format!("{refusal}{}", entry.name));
            let unread = library.refusals.iter().any(named);
            let refused =
                answer.contains("Alpha encoding was requested through an unsupported option");
            assert!(unread || refused, "{}: {answer}", entry.name);
        }
    }
}
