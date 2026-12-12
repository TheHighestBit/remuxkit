use std::sync::LazyLock;

use crate::spec::{VideoCodec, VideoEncoder};

/// The parameters of one encoder at the version remuxkit links
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParameterTable {
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    /// The library the table is made from, by its name in
    /// `remuxkit_ffmpeg::LIBRARY_VERSIONS`. A GPU encoder's is ffmpeg
    pub library: String,
    pub version: String,
    pub parameters: Vec<TableEntry>,
}

impl ParameterTable {
    pub fn entry(&self, name: &str) -> Option<&TableEntry> {
        self.parameters.iter().find(|entry| entry.name == name)
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableEntry {
    pub name: String,
    pub reaches: Reach,
    pub state: EntryState,
    /// Why a line cannot set the parameter, or when remuxkit sets it. An
    /// open entry has none
    #[serde(default)]
    pub reason: Option<String>,
}

/// How a parameter reaches its encoder
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Inside the ffmpeg option that holds a library's own parameters,
    /// `-x265-params` or `-svtav1-params`
    Library,
    /// As an ffmpeg option of its own
    Ffmpeg,
}

/// What a line may do with a parameter
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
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
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::spec::starting_parameters;

    fn every_table() -> Vec<&'static ParameterTable> {
        let pairs = (VideoCodec::ALL.into_iter())
            .flat_map(|codec| VideoEncoder::ALL.map(|encoder| (codec, encoder)));

        pairs
            .filter_map(|(codec, encoder)| table_of(codec, encoder))
            .collect()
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
    fn a_table_lists_a_name_once() {
        for table in every_table() {
            let mut seen = HashSet::new();
            for entry in &table.parameters {
                assert!(
                    seen.insert(&entry.name),
                    "{:?} {:?}: {}",
                    table.codec,
                    table.encoder,
                    entry.name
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

    /// Only an entry a line cannot freely set says why
    #[test]
    fn an_entry_gives_a_reason_unless_it_is_open() {
        for table in every_table() {
            for entry in &table.parameters {
                assert_eq!(
                    entry.reason.is_some(),
                    entry.state != EntryState::Open,
                    "{:?} {:?}: {}",
                    table.codec,
                    table.encoder,
                    entry.name
                );
            }
        }
    }
}
