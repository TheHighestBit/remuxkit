use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use hdr10plus::hevc::encode_hevc_from_json;
use hdr10plus::metadata_json::{Hdr10PlusJsonMetadata, JsonInfo, SceneInfoSummary};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::rpu::describe;
use super::{CHUNK, NalBuf};
use crate::probe::{HdrMetadataFile, HdrMetadataFileError};

/// The most bytes one RPU runs to. An RPU is a few kilobytes at most
const RPU_LIMIT: usize = 1 << 20;

/// The NAL header of an RPU, which an RPU file leaves out
const RPU_HEADER: [u8; 2] = [0x7C, 0x01];

/// Why an RPU file cannot be read
#[derive(Debug)]
pub(super) enum RpuFileError {
    Io(io::Error),
    Invalid(String),
}

impl From<io::Error> for RpuFileError {
    fn from(error: io::Error) -> RpuFileError {
        RpuFileError::Io(error)
    }
}

impl From<RpuFileError> for HdrMetadataFileError {
    fn from(error: RpuFileError) -> HdrMetadataFileError {
        match error {
            RpuFileError::Io(error) => error.into(),
            RpuFileError::Invalid(reason) => HdrMetadataFileError::Invalid(reason),
        }
    }
}

/// An RPU file: every RPU behind a four-byte start code. Every RPU is
/// parsed, and the first one is described
pub fn rpu_file(path: &Path) -> Result<HdrMetadataFile, HdrMetadataFileError> {
    let mut first = None;
    let count = read_rpu_file(File::open(path)?, |_, rpu| {
        first.get_or_insert_with(|| describe(rpu));
    })?;
    let first = first.ok_or_else(|| invalid("the file holds no RPU"))?;

    Ok(HdrMetadataFile::Rpu { count, first })
}

/// Reads the RPU file behind `reader` a chunk at a time. `rpu` receives
/// each RPU as a NAL unit, its header put back, and parsed. Returns how
/// many RPUs the file holds.
pub(super) fn read_rpu_file(
    reader: impl Read,
    mut rpu: impl FnMut(NalBuf, &DoviRpu),
) -> Result<u64, RpuFileError> {
    let mut reader = BufReader::with_capacity(CHUNK, reader);
    let mut chunk = vec![0; CHUNK];
    // `None` before the first start code
    let mut body: Option<Vec<u8>> = None;
    let mut count = 0;
    let mut zeros = 0;

    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }

        for &byte in &chunk[..n] {
            if byte == 1 && zeros >= 3 {
                if let Some(done) = body.take() {
                    end_rpu(done, zeros, count, &mut rpu)?;
                    count += 1;
                }
                body = Some(Vec::new());
            } else {
                match &mut body {
                    None if byte != 0 => {
                        return Err(invalid_rpu("the file does not start with a start code"));
                    }
                    None => {}
                    Some(body) if body.len() >= RPU_LIMIT => {
                        let reason = format!("{} is longer than any RPU", rpu_name(count));
                        return Err(RpuFileError::Invalid(reason));
                    }
                    Some(body) => body.push(byte),
                }
            }

            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
    }

    let Some(last) = body else {
        return Err(invalid_rpu("the file holds no RPU"));
    };
    end_rpu(last, zeros, count, &mut rpu)?;

    Ok(count + 1)
}

/// Hands `rpu` the RPU `body` ends, the one at `index`. The last `zeros`
/// bytes of `body` belong to the start code behind it
fn end_rpu(
    mut body: Vec<u8>,
    zeros: usize,
    index: u64,
    rpu: &mut impl FnMut(NalBuf, &DoviRpu),
) -> Result<(), RpuFileError> {
    body.truncate(body.len().saturating_sub(zeros));
    let name = rpu_name(index);
    if body.is_empty() {
        return Err(RpuFileError::Invalid(format!("{name} is empty")));
    }

    if body.starts_with(&RPU_HEADER) {
        let reason = format!("{name} carries its NAL header, which an RPU file leaves out");
        return Err(RpuFileError::Invalid(reason));
    }

    let nal: NalBuf = [&RPU_HEADER[..], &body].concat();
    let parsed = DoviRpu::parse_unspec62_nalu(&nal)
        .map_err(|e| RpuFileError::Invalid(format!("{name} cannot be read: {e}")))?;
    rpu(nal, &parsed);

    Ok(())
}

/// `the first RPU`, `RPU 3`
fn rpu_name(index: u64) -> String {
    match index {
        0 => "the first RPU".to_owned(),
        n => format!("RPU {n}"),
    }
}

fn invalid_rpu(reason: &str) -> RpuFileError {
    RpuFileError::Invalid(reason.to_owned())
}

/// An HDR10+ JSON file. Every frame is read and checked as the pass
/// encodes it. The scene summary is checked against the frames and the
/// result kept, for generating alone needs it.
pub fn hdr10plus_file(path: &Path) -> Result<HdrMetadataFile, HdrMetadataFileError> {
    let mut count = 0;
    let summary = read_hdr10plus_json(File::open(path)?, |index, frame| {
        encode_hevc_from_json(&frame, true).map_err(|e| format!("frame {index}: {e}"))?;
        count += 1;
        Ok(())
    })
    .map_err(|e| invalid(&e.to_string()))?;
    if count == 0 {
        return Err(invalid("the file holds no frames"));
    }

    Ok(HdrMetadataFile::Hdr10Plus {
        count: count as u64,
        scenes_cover_frames: scenes(&summary, count).is_some(),
    })
}

fn invalid(reason: &str) -> HdrMetadataFileError {
    HdrMetadataFileError::Invalid(reason.to_owned())
}

/// Reads hdr10plus_tool's JSON behind `reader` without holding it whole.
/// `frame` receives each frame with its index. An error it returns stops
/// the read. Every top-level key must be there, since the crate's own
/// reader wants them all. Returns the scene summary
pub(super) fn read_hdr10plus_json(
    reader: impl Read,
    mut frame: impl FnMut(usize, Hdr10PlusJsonMetadata) -> Result<(), String>,
) -> Result<SceneInfoSummary, serde_json::Error> {
    let reader = BufReader::with_capacity(CHUNK, reader);
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let summary = JsonSeed { frame: &mut frame }.deserialize(&mut deserializer)?;
    deserializer.end()?;

    Ok(summary)
}

/// Reads the top level of hdr10plus_tool's JSON. Its frames go through
/// `frame`
struct JsonSeed<'a, F> {
    frame: &'a mut F,
}

impl<'de, F> DeserializeSeed<'de> for JsonSeed<'_, F>
where
    F: FnMut(usize, Hdr10PlusJsonMetadata) -> Result<(), String>,
{
    type Value = SceneInfoSummary;

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<SceneInfoSummary, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de, F> Visitor<'de> for JsonSeed<'_, F>
where
    F: FnMut(usize, Hdr10PlusJsonMetadata) -> Result<(), String>,
{
    type Value = SceneInfoSummary;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("hdr10plus_tool's JSON")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<SceneInfoSummary, A::Error> {
        let frame = self.frame;
        let (mut info, mut frames, mut summary, mut tool) = (false, false, None, false);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "JSONInfo" => info = map.next_value::<JsonInfo>().map(|_| true)?,
                "SceneInfo" => {
                    let seed = FramesSeed { frame: &mut *frame };
                    frames = map.next_value_seed(seed).map(|()| true)?;
                }
                "SceneInfoSummary" => summary = Some(map.next_value::<SceneInfoSummary>()?),
                "ToolInfo" => tool = map.next_value::<IgnoredAny>().map(|_| true)?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let keys = [
            (info, "JSONInfo"),
            (frames, "SceneInfo"),
            (tool, "ToolInfo"),
        ];
        if let Some((_, key)) = keys.into_iter().find(|(seen, _)| !seen) {
            return Err(de::Error::missing_field(key));
        }
        summary.ok_or_else(|| de::Error::missing_field("SceneInfoSummary"))
    }
}

/// Reads the frame list. Each frame goes through `frame`
struct FramesSeed<'a, F> {
    frame: &'a mut F,
}

impl<'de, F> DeserializeSeed<'de> for FramesSeed<'_, F>
where
    F: FnMut(usize, Hdr10PlusJsonMetadata) -> Result<(), String>,
{
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, F> Visitor<'de> for FramesSeed<'_, F>
where
    F: FnMut(usize, Hdr10PlusJsonMetadata) -> Result<(), String>,
{
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a list of frames")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut index = 0;
        while let Some(frame) = seq.next_element::<Hdr10PlusJsonMetadata>()? {
            (self.frame)(index, frame).map_err(de::Error::custom)?;
            index += 1;
        }

        Ok(())
    }
}

/// The scenes `summary` names in a list of `frames`: each one's first frame
/// and length.
pub(super) fn scenes(summary: &SceneInfoSummary, frames: usize) -> Option<Vec<(usize, usize)>> {
    let firsts = &summary.scene_first_frame_index;
    let lengths = &summary.scene_frame_numbers;
    let start = *firsts.first()?;
    if firsts.len() != lengths.len() {
        return None;
    }

    let mut next = 0;
    let mut scenes = Vec::with_capacity(firsts.len());
    for (&first, &length) in firsts.iter().zip(lengths) {
        if first.checked_sub(start)? != next || length == 0 {
            return None;
        }

        scenes.push((next, length));
        next = next.checked_add(length)?;
    }

    (next == frames).then_some(scenes)
}

#[cfg(test)]
mod tests {
    use hdr10plus::metadata_json::MetadataJsonRoot;

    use super::*;
    use crate::dovi::rpu_info;
    use crate::testing::{annex_b, hdr10plus_frame, hdr10plus_json, rpu_nal};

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
        assert!(
            reason(&annex_b(&[&fel, &p8])).contains("NAL header"),
            "the RPUs keep their NAL header, which the tools refuse"
        );
        let mut broken = p8[2..].to_vec();
        broken[20] ^= 0xFF;
        let bad = reason(&annex_b(&[&fel[2..], &broken]));
        assert!(
            bad.contains("RPU 1 cannot be read"),
            "every RPU is read: {bad}"
        );
        assert!(matches!(
            rpu_file(&dir.path().join("none.bin")),
            Err(HdrMetadataFileError::Io(_))
        ));
    }

    #[test]
    fn a_json_file_is_read_whole_as_the_passes_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let write = |text: String| {
            let path = dir.path().join("in.json");
            std::fs::write(&path, text).unwrap();
            path
        };
        let frames = Vec::from([100, 200, 300].map(hdr10plus_frame));

        let three = hdr10plus_json(&frames);
        assert_eq!(
            MetadataJsonRoot::parse(&three).unwrap().scene_info.len(),
            3,
            "the crate's reader takes the same file"
        );
        assert_eq!(
            hdr10plus_file(&write(three)).unwrap(),
            HdrMetadataFile::Hdr10Plus {
                count: 3,
                scenes_cover_frames: true,
            }
        );

        let reason = |text: String| hdr10plus_file(&write(text)).unwrap_err().to_string();
        assert!(reason(hdr10plus_json(&[])).contains("no frames"));
        // every frame is checked as the pass encodes it: profile A wants no
        // target display
        let targeted = frames[0].replace("Luminance\": 0", "Luminance\": 400");
        let checked = reason(hdr10plus_json(&[frames[0].clone(), targeted]));
        assert!(checked.contains("frame 1"), "got: {checked}");
        // a summary short of the frames is noted, not refused
        let short = hdr10plus_json(&frames).replace("[3]", "[2]");
        assert_eq!(
            hdr10plus_file(&write(short)).unwrap(),
            HdrMetadataFile::Hdr10Plus {
                count: 3,
                scenes_cover_frames: false,
            }
        );

        let unsummed = format!(
            r#"{{"JSONInfo": {{"HDR10plusProfile": "A", "Version": "1.0"}},
                "SceneInfo": [{}], "ToolInfo": {{"Tool": "test", "Version": "0"}}}}"#,
            frames[0]
        );
        assert!(reason(unsummed).contains("SceneInfoSummary"));
        let unframed = hdr10plus_json(&[r#"{"SceneId": 0}"#.to_owned()]);
        assert!(reason(unframed).contains("missing field"));
        assert!(reason("[]".to_owned()).contains("expected"));
    }
}
