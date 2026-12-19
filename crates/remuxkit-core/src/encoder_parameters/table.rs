use std::collections::BTreeMap;
use std::sync::LazyLock;

use crate::backends::ffmpeg::Platform;
use crate::spec::{EncoderParameters, VideoCodec, VideoEncoder, X265Preset};

/// The parameters of one encoder at the version remuxkit links
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParameterTable {
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    /// The library the table is made from, by its name in
    /// `remuxkit_ffmpeg::LIBRARY_VERSIONS`. A GPU encoder's is ffmpeg
    pub library: String,
    pub version: String,
    /// The headings the parameters are listed under, in their order
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<Group>,
    pub parameters: Vec<TableEntry>,
}

impl ParameterTable {
    /// The entry of the parameter that a line calls `name`. A line may
    /// call a parameter by any of its names
    pub fn entry(&self, name: &str) -> Option<&TableEntry> {
        let is_called = |entry: &&TableEntry| entry.names().any(|own| own == name);

        self.parameters.iter().find(is_called)
    }

    /// The encoder the table describes, with its version, as a message
    /// names it: `x265 4.3`, `hevc_nvenc of ffmpeg 9.1`
    pub fn made_by(&self) -> String {
        let ParameterTable {
            library, version, ..
        } = self;

        match self.encoder.ffmpeg_encoder(self.codec) {
            Some(ffmpeg_encoder) if self.encoder.on_gpu() => {
                format!("{ffmpeg_encoder} of {library} {version}")
            }
            _ => format!("{library} {version}"),
        }
    }

    /// The preset that `parameters`, a line of the table's encoder, give
    /// it, by the name the defaults of the table's entries go by. x265
    /// takes a preset by its number too, the fastest being 0
    pub fn preset_of<'a>(&self, parameters: &'a EncoderParameters) -> Option<&'a str> {
        let given = parameters.value_of("preset")?;
        let is_x265 = (self.codec, self.encoder) == (VideoCodec::Hevc, VideoEncoder::Cpu);
        let numbered = given.parse::<usize>().ok().filter(|_| is_x265);
        let named = numbered.and_then(|place| Some(X265Preset::ALL.get(place)?.name()));

        Some(named.unwrap_or(given))
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub id: String,
    pub title: String,
}

// TODO: the group and the kind of every entry, once each table is written
// whole
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableEntry {
    pub name: String,
    /// The other spellings the encoder reads the parameter by. x265 takes
    /// `level` for `level-idc`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_names: Vec<String>,
    /// The id of the group the parameter is listed under
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub reaches: Reach,
    #[serde(default, skip_serializing_if = "OptionOf::is_the_encoders")]
    pub option_of: OptionOf,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<ValueKind>,
    /// The value the encoder takes when a line gives none, as a line
    /// would give it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// What the default comes to, where the value alone does not say it.
    /// ffmpeg's `-1` often leaves the choice to the driver
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_says: Option<String>,
    /// The default under each of the encoder's presets that changes it,
    /// by the preset's name
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_by_preset: BTreeMap<String, String>,
    /// A value the parameter takes, for a text whose form the name does
    /// not give away
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
    /// The value that turns the parameter off, where the encoder's own
    /// program has a `--no-NAME` for a parameter that is no switch. x265
    /// has `--no-scenecut`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off: Option<String>,
    /// The platforms whose ffmpeg has the parameter. `None` where every
    /// platform that links the encoder has it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) platforms: Option<Vec<Platform>>,
    pub state: EntryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Why a line cannot set a refused or an absent parameter, or when
    /// remuxkit fills one in. An open entry has none. An owned entry has
    /// none either: every owned parameter gives `OWNED_BECAUSE`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl TableEntry {
    /// The name and the other names, the name first
    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.name)
            .chain(&self.other_names)
            .map(String::as_str)
    }

    /// The value the encoder takes when a line gives the parameter none,
    /// under the preset `preset` of the line. It is the default, or the
    /// one the preset changes it to
    pub fn default_under(&self, preset: Option<&str>) -> Option<&str> {
        let of_the_preset = preset.and_then(|preset| self.default_by_preset.get(preset));

        of_the_preset.or(self.default.as_ref()).map(String::as_str)
    }

    /// Whether the ffmpeg of the platform remuxkit runs on has the
    /// parameter
    pub fn is_on_this_platform(&self) -> bool {
        let platforms = self.platforms.as_deref();

        platforms.is_none_or(|platforms| platforms.contains(&Platform::current()))
    }

    /// Why a line cannot set the parameter. `None` for a parameter a line
    /// may set on the platform remuxkit runs on
    pub fn closed_because(&self) -> Option<String> {
        if !self.is_on_this_platform() {
            let names = (self.platforms.iter().flatten()).map(|platform| match platform {
                Platform::Windows => "Windows",
                Platform::Linux => "Linux",
                Platform::MacOs => "macOS",
            });
            let names: Vec<&str> = names.collect();

            return Some(format!("ffmpeg has it on {} only", names.join(" and ")));
        }

        match self.state {
            EntryState::Open | EntryState::FilledIn => None,
            EntryState::Owned => Some(OWNED_BECAUSE.to_owned()),
            EntryState::Refused | EntryState::Absent => {
                Some(self.reason.clone().unwrap_or_default())
            }
        }
    }
}

/// Why a line cannot set a parameter remuxkit sets from the job. The rest
/// of the job relies on the value remuxkit gives
const OWNED_BECAUSE: &str = "managed by remuxkit";

/// What the value of a parameter may be
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ValueKind {
    /// On or off
    Switch,
    /// A whole number from `min` to `max`, or one of `values` by its
    /// name. The table sets no limit at an end it leaves out
    Whole {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        values: Vec<NamedValue>,
    },
    /// A number with a fraction, from `min` to `max`
    Decimal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
    },
    /// One of `values`, by its name or by its number
    Choice {
        values: Vec<NamedValue>,
    },
    /// Any of `values` together
    Flags {
        values: Vec<NamedValue>,
    },
    Text,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedValue {
    pub value: String,
    /// The number ffmpeg takes in place of the name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    /// What the value means, where its name does not say it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub says: Option<String>,
}

/// How a parameter reaches its encoder
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Inside the ffmpeg option that holds a library's own parameters,
    /// `-x265-params` or `-svtav1-params`
    Library,
    /// As an ffmpeg option of its own
    Ffmpeg,
}

/// Whose option a parameter is. It says which of ffmpeg's listings holds
/// the parameter
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionOf {
    /// The encoder's own, or its library's
    #[default]
    Encoder,
    /// One that ffmpeg has for every encoder, such as `-g`, and this
    /// encoder reads. The listing of the encoder's own options leaves it
    /// out
    EveryEncoder,
    /// One of the ffmpeg program itself, such as `-q`. The program reads
    /// it before any encoder does, and lists neither its kind nor its
    /// range
    Program,
}

impl OptionOf {
    fn is_the_encoders(&self) -> bool {
        *self == OptionOf::Encoder
    }
}

/// What a line may do with a parameter
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    /// A line may set it
    Open,
    /// remuxkit gives it a value when the line gives none
    FilledIn,
    /// remuxkit always sets it from the job
    Owned,
    /// It cannot work in a job of remuxkit
    Refused,
    /// The library's source names it and this build leaves it out
    Absent,
}

const TABLES: [&str; 11] = [
    include_str!("tables/libx265.json"),
    include_str!("tables/libsvtav1.json"),
    include_str!("tables/hevc_nvenc.json"),
    include_str!("tables/av1_nvenc.json"),
    include_str!("tables/hevc_amf.json"),
    include_str!("tables/hevc_vulkan.json"),
    include_str!("tables/hevc_vaapi.json"),
    include_str!("tables/av1_vaapi.json"),
    include_str!("tables/hevc_qsv.json"),
    include_str!("tables/av1_qsv.json"),
    include_str!("tables/hevc_videotoolbox.json"),
];

static READ_TABLES: LazyLock<Vec<ParameterTable>> = LazyLock::new(|| {
    let read = |json: &&str| serde_json::from_str(json).expect("a committed table reads");

    TABLES.iter().map(read).collect()
});

/// The table of the encoder of `codec`. `None` where remuxkit has no such
/// encoder
pub fn table_of(codec: VideoCodec, encoder: VideoEncoder) -> Option<&'static ParameterTable> {
    (READ_TABLES.iter()).find(|table| (table.codec, table.encoder) == (codec, encoder))
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::encoder_parameters::{ParameterProblem, parameter_problems};
    use crate::spec::{EncoderParameters, Parameter, starting_parameters};

    pub(crate) fn every_table() -> Vec<&'static ParameterTable> {
        let pairs = (VideoCodec::ALL.into_iter())
            .flat_map(|codec| VideoEncoder::ALL.map(|encoder| (codec, encoder)));

        pairs
            .filter_map(|(codec, encoder)| table_of(codec, encoder))
            .collect()
    }

    /// The table's codec and encoder and the entry's name, for a failure
    fn place(table: &ParameterTable, entry: &TableEntry) -> String {
        format!("{:?} {:?}: {}", table.codec, table.encoder, entry.name)
    }

    #[test]
    fn each_encoder_that_ffmpeg_has_for_a_codec_has_one_table() {
        for codec in VideoCodec::ALL {
            for encoder in VideoEncoder::ALL {
                let runs = encoder.ffmpeg_encoder(codec).is_some();
                assert_eq!(
                    table_of(codec, encoder).is_some(),
                    runs,
                    "{codec:?} {encoder:?}"
                );
            }
        }
        assert_eq!(every_table().len(), TABLES.len());
    }

    /// A table describes the library its encoder comes from, at the version
    /// the binary links. A GPU encoder comes from ffmpeg. A bump of a
    /// pinned version fails here until the table is gone over
    #[test]
    fn a_table_is_made_for_the_linked_version_of_its_encoders_library() {
        for table in every_table() {
            let library = match (table.encoder, table.codec) {
                (VideoEncoder::Cpu, VideoCodec::Hevc) => "x265",
                (VideoEncoder::Cpu, VideoCodec::Av1) => "SVT-AV1-HDR",
                _ => "ffmpeg",
            };
            let linked = (remuxkit_ffmpeg::LIBRARY_VERSIONS.iter())
                .find(|(name, _)| *name == library)
                .copied();
            let made_for = (table.library.as_str(), table.version.as_str());
            assert_eq!(
                Some(made_for),
                linked,
                "{:?} {:?}",
                table.codec,
                table.encoder
            );
        }
    }

    /// A GPU encoder has no option that holds a library's own parameters.
    /// An entry that reached one would leave its parameter out of the
    /// arguments
    #[test]
    fn every_parameter_of_a_gpu_encoder_is_an_ffmpeg_option() {
        for table in every_table() {
            if !table.encoder.on_gpu() {
                continue;
            }

            for entry in &table.parameters {
                assert_eq!(
                    entry.reaches,
                    Reach::Ffmpeg,
                    "{:?} {:?}: {}",
                    table.codec,
                    table.encoder,
                    entry.name
                );
            }
        }
    }

    #[test]
    fn a_table_lists_a_name_once_other_names_too() {
        for table in every_table() {
            let mut seen = HashSet::new();
            for name in table.parameters.iter().flat_map(TableEntry::names) {
                assert!(
                    seen.insert(name),
                    "{:?} {:?}: {name}",
                    table.codec,
                    table.encoder
                );
            }
        }
    }

    /// The simple controls' own parameters are ones a line may set
    #[test]
    fn a_line_may_set_each_parameter_an_encode_starts_with() {
        for table in every_table() {
            let (codec, encoder) = (table.codec, table.encoder);
            let quality = encoder.quality_scale(codec).start;
            let preset = encoder.default_preset(codec);
            let parallelism = encoder.takes_parallelism(codec).then_some(3);
            let starting = starting_parameters(codec, encoder, quality, preset, parallelism);
            for parameter in starting.iter() {
                let state = table.entry(&parameter.name).map(|entry| entry.state);
                assert_eq!(
                    state,
                    Some(EntryState::Open),
                    "{codec:?} {encoder:?}: {}",
                    parameter.name
                );
            }
        }
    }

    #[test]
    fn a_table_lists_each_entry_under_one_of_its_groups_with_its_kind_of_value() {
        for table in every_table() {
            assert!(
                !table.groups.is_empty(),
                "{:?} {:?}",
                table.codec,
                table.encoder
            );
            let mut ids = HashSet::new();
            for group in &table.groups {
                assert!(ids.insert(group.id.as_str()), "{}", group.id);
                assert!(!group.title.is_empty(), "{}", group.id);
            }

            let mut used = HashSet::new();
            for entry in &table.parameters {
                let group = entry.group.as_deref().unwrap_or_default();
                assert!(ids.contains(group), "{}", place(table, entry));
                used.insert(group);
                assert!(entry.kind.is_some(), "{}", place(table, entry));
            }
            assert_eq!(used, ids, "{:?} {:?}", table.codec, table.encoder);
        }
    }

    /// `--no-NAME` gives a parameter that is no switch the value its entry
    /// has for it. The parameter has to take that value
    #[test]
    fn a_value_that_turns_a_parameter_off_is_one_the_parameter_takes() {
        for table in every_table() {
            for entry in &table.parameters {
                let Some(off) = &entry.off else {
                    continue;
                };

                let is_switch = matches!(entry.kind, Some(ValueKind::Switch));
                assert!(!is_switch, "{}", place(table, entry));
                let line = EncoderParameters::new(vec![Parameter::new(&entry.name, off)]);
                let refused = (parameter_problems(table, &line).iter())
                    .any(|(_, problem)| matches!(problem, ParameterProblem::Value { .. }));
                assert!(!refused, "{}", place(table, entry));
            }
        }
    }

    #[test]
    fn a_table_says_what_each_parameter_a_line_may_set_does() {
        for table in every_table() {
            for entry in &table.parameters {
                let settable = matches!(entry.state, EntryState::Open | EntryState::FilledIn);
                let described = (entry.description.as_deref()).is_some_and(|text| !text.is_empty());
                assert!(described || !settable, "{}", place(table, entry));
            }
        }
    }

    #[test]
    fn a_range_runs_from_its_lower_end_to_its_higher_and_a_named_value_is_named_once() {
        for table in every_table() {
            for entry in &table.parameters {
                let in_order = match entry.kind.as_ref().unwrap() {
                    ValueKind::Whole { min, max, .. } => min.zip(*max).is_none_or(|(a, b)| a <= b),
                    ValueKind::Decimal { min, max } => min.zip(*max).is_none_or(|(a, b)| a <= b),
                    _ => true,
                };
                assert!(in_order, "{}", place(table, entry));

                let values = match entry.kind.as_ref().unwrap() {
                    ValueKind::Whole { values, .. } => &values[..],
                    ValueKind::Choice { values } | ValueKind::Flags { values } => {
                        assert!(!values.is_empty(), "{}", place(table, entry));
                        &values[..]
                    }
                    _ => &[],
                };
                let mut names = HashSet::new();
                for named in values {
                    let once = names.insert(named.value.as_str());
                    assert!(once, "{} {}", place(table, entry), named.value);
                }
            }
        }
    }

    /// An open entry has nothing to say, and every owned entry says the
    /// same
    #[test]
    fn an_entry_gives_a_reason_unless_it_is_open_or_owned() {
        for table in every_table() {
            for entry in &table.parameters {
                let says_why = !matches!(entry.state, EntryState::Open | EntryState::Owned);
                assert_eq!(
                    entry.reason.is_some(),
                    says_why,
                    "{:?} {:?}: {}",
                    table.codec,
                    table.encoder,
                    entry.name
                );
            }
        }
    }

    #[test]
    fn a_default_of_x265_follows_the_preset_a_line_gives() {
        let table = table_of(VideoCodec::Hevc, VideoEncoder::Cpu).unwrap();
        let bframes = table.entry("bframes").unwrap();
        let line = |preset: &str| EncoderParameters::new(vec![Parameter::new("preset", preset)]);
        let under = |preset: &str| bframes.default_under(table.preset_of(&line(preset)));

        assert_eq!(bframes.default_under(None), Some("4"));
        assert_eq!(under("slower"), Some("8"));
        assert_eq!(under("7"), Some("8"), "x265 takes 7 for `slower`");
        assert_eq!(under("medium"), Some("4"), "a preset that leaves it alone");
        assert_eq!(under("quick"), Some("4"), "none of x265's presets");
        assert_eq!(table.preset_of(&EncoderParameters::default()), None);

        let crf = table.entry("crf").unwrap();
        assert_eq!(crf.default_under(Some("slower")), Some("28"));
        let without_a_default = table.entry("preset").unwrap();
        assert_eq!(without_a_default.default_under(Some("slower")), None);
    }

    #[test]
    fn the_preset_of_another_encoder_is_the_value_its_line_gives() {
        let table = table_of(VideoCodec::Av1, VideoEncoder::Cpu).unwrap();
        let line = EncoderParameters::new(vec![Parameter::new("preset", "7")]);

        assert_eq!(table.preset_of(&line), Some("7"));
    }
}
