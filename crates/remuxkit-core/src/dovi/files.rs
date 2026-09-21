use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use hdr10plus::metadata_json::{Hdr10PlusJsonMetadata, JsonInfo};
use serde::Deserialize;
use serde::de::{self, IgnoredAny, SeqAccess, Visitor};

use super::CHUNK;
use super::rpu::describe;
use crate::probe::{HdrMetadataFile, HdrMetadataFileError};

/// The most bytes kept of the first RPU. An RPU is a few kilobytes at most
const FIRST_LIMIT: usize = 1 << 20;

/// An RPU file as `extract-rpu` writes it: every RPU behind a four-byte
/// start code. The RPUs are counted by their start codes. Only the first
/// is parsed
pub fn rpu_file(path: &Path) -> Result<HdrMetadataFile, HdrMetadataFileError> {
    let mut reader = BufReader::with_capacity(CHUNK, File::open(path)?);
    let mut chunk = vec![0; CHUNK];
    let mut count = 0;
    let mut zeros = 0;
    let mut first = Vec::new();

    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }

        for &byte in &chunk[..n] {
            if byte == 1 && zeros >= 3 {
                count += 1;
            } else if count == 0 && byte != 0 {
                return Err(invalid("the file does not start with a start code"));
            } else if count == 1 && first.len() < FIRST_LIMIT {
                // the zeros of the next start code are kept too.
                // `DoviRpu::parse_unspec62_nalu` ignores trailing zeros
                first.push(byte);
            }

            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
    }

    if count == 0 {
        return Err(invalid("the file holds no RPU"));
    }
    let rpu = DoviRpu::parse_unspec62_nalu(&first)
        .map_err(|e| invalid(&format!("the first RPU cannot be read: {e}")))?;

    Ok(HdrMetadataFile::Rpu {
        count,
        first: describe(&rpu),
    })
}

/// A JSON file as hdr10plus_tool writes it. The file is read to the end
/// without being kept in memory. `Count` checks the first frame and counts
/// the rest
pub fn hdr10plus_file(path: &Path) -> Result<HdrMetadataFile, HdrMetadataFileError> {
    let reader = BufReader::with_capacity(CHUNK, File::open(path)?);
    let json: Json<Count> = serde_json::from_reader(reader).map_err(|e| invalid(&e.to_string()))?;

    match json.frames.0 {
        0 => Err(invalid("the file holds no frames")),
        count => Ok(HdrMetadataFile::Hdr10Plus { count }),
    }
}

fn invalid(reason: &str) -> HdrMetadataFileError {
    HdrMetadataFileError::Invalid(reason.to_owned())
}

/// The top level of hdr10plus_tool's JSON, its frame list read as `F`.
/// Every key must be there, since the crate's own reader wants them all
#[derive(serde::Deserialize)]
pub(super) struct Json<F> {
    #[serde(rename = "JSONInfo")]
    _info: JsonInfo,
    #[serde(rename = "SceneInfo")]
    pub(super) frames: F,
    #[serde(rename = "SceneInfoSummary")]
    _summary: IgnoredAny,
    #[serde(rename = "ToolInfo")]
    _tool: IgnoredAny,
}

/// The length of the frame list. The first frame is read into the crate's
/// frame type, so a list of something else fails. The rest are skipped
/// without being checked
struct Count(u64);

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Count, D::Error> {
        struct Frames;

        impl<'de> Visitor<'de> for Frames {
            type Value = Count;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a list of frames")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Count, A::Error> {
                if seq.next_element::<Hdr10PlusJsonMetadata>()?.is_none() {
                    return Ok(Count(0));
                }
                let mut count = 1;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    count += 1;
                }

                Ok(Count(count))
            }
        }

        deserializer.deserialize_seq(Frames)
    }
}

#[cfg(test)]
mod tests {
    use hdr10plus::metadata_json::MetadataJsonRoot;

    use super::*;
    use crate::dovi::rpu_info;
    use crate::testing::{annex_b, rpu_nal};

    #[test]
    fn an_rpu_file_is_counted_and_its_first_rpu_read() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let fel = rpu_nal("transformers");
        let p8 = rpu_nal("pianist");

        // the tool's format: each RPU without its NAL header
        let file = write("in.bin", &annex_b(&[&fel[2..], &p8[2..], &fel[2..]]));
        assert_eq!(
            rpu_file(&file).unwrap(),
            HdrMetadataFile::Rpu {
                count: 3,
                first: rpu_info(&fel).unwrap(),
            }
        );

        let reason = |bytes: &[u8]| rpu_file(&write("bad.bin", bytes)).unwrap_err().to_string();
        assert!(reason(b"").contains("no RPU"));
        assert!(reason(b"not an rpu file").contains("start code"));
        assert!(reason(&annex_b(&[&[0x19; 40][..]])).contains("first RPU"));
        assert!(matches!(
            rpu_file(&dir.path().join("none.bin")),
            Err(HdrMetadataFileError::Io(_))
        ));
    }

    const FRAME: &str = r#"{
        "LuminanceParameters": {
            "AverageRGB": 1200,
            "LuminanceDistributions": {
                "DistributionIndex": [1, 5, 10, 25, 50, 75, 90, 95, 99],
                "DistributionValues": [10, 20, 30, 40, 50, 60, 70, 80, 90]
            },
            "MaxScl": [4000, 3900, 3800]
        },
        "NumberOfWindows": 1,
        "TargetedSystemDisplayMaximumLuminance": 400,
        "SceneFrameIndex": 0,
        "SceneId": 0,
        "SequenceFrameIndex": 0
    }"#;

    const SUMMARY: &str = r#",
        "SceneInfoSummary": {"SceneFirstFrameIndex": [0], "SceneFrameNumbers": [3]},
        "ToolInfo": {"Tool": "test", "Version": "0"}"#;

    /// The JSON with `frames` in its list and `rest` after it
    fn json(frames: &[&str], rest: &str) -> String {
        format!(
            r#"{{"JSONInfo": {{"HDR10plusProfile": "A", "Version": "1.0"}},
                "SceneInfo": [{}]{rest}}}"#,
            frames.join(", ")
        )
    }

    #[test]
    fn a_json_file_is_counted_as_hdr10plus_tool_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let write = |text: String| {
            let path = dir.path().join("in.json");
            std::fs::write(&path, text).unwrap();
            path
        };

        let three = json(&[FRAME, FRAME, FRAME], SUMMARY);
        assert_eq!(
            MetadataJsonRoot::parse(&three).unwrap().scene_info.len(),
            3,
            "the crate's reader takes the same file"
        );
        assert_eq!(
            hdr10plus_file(&write(three)).unwrap(),
            HdrMetadataFile::Hdr10Plus { count: 3 }
        );

        let reason = |text: String| hdr10plus_file(&write(text)).unwrap_err().to_string();
        assert!(reason(json(&[], SUMMARY)).contains("no frames"));
        assert!(reason(json(&[FRAME], "")).contains("SceneInfoSummary"));
        assert!(reason(json(&[r#"{"SceneId": 0}"#], SUMMARY)).contains("missing field"));
        assert!(reason("[]".to_owned()).contains("expected"));
    }
}
