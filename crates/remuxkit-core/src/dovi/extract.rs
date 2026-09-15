use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use hdr10plus::metadata::Hdr10PlusMetadata;
use hdr10plus::metadata_json::generate_json;

use super::convert::START_CODE;
use super::display_order::Placed;
use super::sei;
use super::{CHUNK, Failure, Nal};

/// The metadata a pass keeps for its files, and where each access unit is
/// shown
pub(crate) struct Extracts {
    rpus: Option<Kept>,
    hdr10plus: Option<Kept>,
    placed: Vec<Placed>,
}

/// A file to write, and the payload of each access unit by decode number
struct Kept {
    path: PathBuf,
    payloads: Vec<Option<Vec<u8>>>,
}

impl Kept {
    fn new(path: PathBuf) -> Kept {
        Kept {
            path,
            payloads: Vec::new(),
        }
    }

    fn payload(&self, decoded: usize) -> Option<&[u8]> {
        self.payloads.get(decoded)?.as_deref()
    }

    fn keep(&mut self, decoded: usize, payload: Vec<u8>) {
        if self.payloads.len() <= decoded {
            self.payloads.resize(decoded + 1, None);
        }

        self.payloads[decoded] = Some(payload);
    }
}

impl Extracts {
    /// The files to write. `None` when there are none
    pub(crate) fn new(rpus: Option<PathBuf>, hdr10plus: Option<PathBuf>) -> Option<Extracts> {
        if rpus.is_none() && hdr10plus.is_none() {
            return None;
        }

        Some(Extracts {
            rpus: rpus.map(Kept::new),
            hdr10plus: hdr10plus.map(Kept::new),
            placed: Vec::new(),
        })
    }

    /// An RPU NAL as it goes out, in the access unit `decoded`
    pub(crate) fn rpu(&mut self, decoded: u64, nal: Nal) {
        if let Some(rpus) = &mut self.rpus {
            // the file carries each RPU without its NAL header
            let rpu = nal.get(2..).unwrap_or_default().to_vec();
            rpus.keep(decoded as usize, rpu);
        }
    }

    /// An SEI prefix NAL as it goes out, in the access unit `decoded`
    pub(crate) fn sei(&mut self, decoded: u64, nal: Nal) -> Result<(), Failure> {
        let Some(kept) = &mut self.hdr10plus else {
            return Ok(());
        };
        let Some(payload) = sei::hdr10plus_payload(nal) else {
            return Ok(());
        };
        if kept.payload(decoded as usize).is_some() {
            return Err(Failure::Stream(format!(
                "frame {decoded} in stream order carries two HDR10+ messages"
            )));
        }
        kept.keep(decoded as usize, payload);

        Ok(())
    }

    pub(crate) fn placed(&mut self, placed: Vec<Placed>) {
        self.placed.extend(placed);
    }

    /// Writes every file, in display order. Returns the frames that repeat
    /// the metadata of the frame before them
    pub(crate) fn write(&self) -> Result<Repeated, Failure> {
        let order = self.order()?;
        let mut display = vec![0; order.len()];
        for (shown, &decoded) in order.iter().enumerate() {
            display[decoded] = shown as u64;
        }
        let displayed = |decoded: Vec<usize>| {
            let mut frames: Vec<u64> = decoded.into_iter().map(|n| display[n]).collect();
            frames.sort_unstable();
            frames
        };

        let mut repeated = Repeated::default();
        if let Some(rpus) = &self.rpus {
            repeated.rpus = displayed(write_rpus(rpus, &order)?);
        }
        if let Some(hdr10plus) = &self.hdr10plus {
            repeated.hdr10plus = displayed(write_hdr10plus(hdr10plus, &order)?);
        }

        Ok(repeated)
    }

    /// The decode number of the access unit shown at each display number
    fn order(&self) -> Result<Vec<usize>, Failure> {
        if self.placed.is_empty() {
            return Err(failed("the stream holds no frames"));
        }

        let unordered = || failed("the frames could not be put in display order");
        let mut order = vec![None; self.placed.len()];
        for placed in &self.placed {
            let slot = order
                .get_mut(placed.display as usize)
                .ok_or_else(unordered)?;
            *slot = Some(placed.decoded as usize);
        }

        order.into_iter().map(|n| n.ok_or_else(unordered)).collect()
    }
}

fn failed(message: &str) -> Failure {
    Failure::Stream(message.to_owned())
}

/// The frames without metadata of their own, by display number.
/// They carry the metadata of the frame before them as a fallback
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Repeated {
    pub(crate) rpus: Vec<u64>,
    pub(crate) hdr10plus: Vec<u64>,
}

/// Each access unit's payload, in stream order. A unit without one repeats
/// the unit before it, as hdr10plus_tool does for HDR10+. Returns the
/// payloads and the decode numbers that repeat
fn fill<'a>(
    kept: &'a Kept,
    frames: usize,
    what: &str,
) -> Result<(Vec<&'a [u8]>, Vec<usize>), Failure> {
    let mut filled = Vec::with_capacity(frames);
    let mut repeated = Vec::new();
    let mut last = None;
    for decoded in 0..frames {
        match kept.payload(decoded) {
            Some(payload) => last = Some(payload),
            None => repeated.push(decoded),
        }

        // If even the first frame has no metadata, there is nothing we can do.
        let payload = last.ok_or_else(|| {
            Failure::Stream(format!("the first frame in stream order carries no {what}"))
        })?;
        filled.push(payload);
    }

    Ok((filled, repeated))
}

/// The RPUs as `extract-rpu` writes them: each behind a four-byte start
/// code, in display order. Returns the decode numbers that repeat
fn write_rpus(kept: &Kept, order: &[usize]) -> Result<Vec<usize>, Failure> {
    let (filled, repeated) = fill(kept, order.len(), "RPU")?;
    let mut out = BufWriter::with_capacity(CHUNK, File::create(&kept.path)?);
    for &decoded in order {
        out.write_all(&START_CODE)?;
        out.write_all(filled[decoded])?;
    }
    out.flush()?;

    Ok(repeated)
}

/// The metadata as hdr10plus_tool writes it, in display order. Returns the
/// decode numbers that repeat
fn write_hdr10plus(kept: &Kept, order: &[usize]) -> Result<Vec<usize>, Failure> {
    let (filled, repeated) = fill(kept, order.len(), "HDR10+ metadata")?;

    let mut metadata = Vec::with_capacity(order.len());
    for (display, &decoded) in order.iter().enumerate() {
        let read = Hdr10PlusMetadata::parse(filled[decoded])
            .and_then(|meta| meta.validate().map(|()| meta))
            .map_err(|e| {
                Failure::Stream(format!(
                    "frame {display}: the HDR10+ metadata cannot be read: {e}"
                ))
            })?;
        metadata.push(read);
    }
    let list: Vec<&Hdr10PlusMetadata> = metadata.iter().collect();
    let json = generate_json(&list, "remuxkit", env!("CARGO_PKG_VERSION"));

    let mut out = BufWriter::with_capacity(CHUNK, File::create(&kept.path)?);
    serde_json::to_writer_pretty(&mut out, &json).map_err(|e| failed(&e.to_string()))?;
    writeln!(out)?;
    out.flush()?;

    Ok(repeated)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;

    use hdr10plus::hevc::encode_hevc_from_json;
    use hdr10plus::metadata_json::{Hdr10PlusJsonMetadata, MetadataJsonRoot};

    use super::super::{Conversion, StreamFormat, convert, rpu_info};
    use super::*;
    use crate::probe::{MetadataFile, hdr10plus_file};
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{Unit, annex_b, matroska_hevc_timed, nals, rpu_nal};

    const AUD: Nal = &[0x46, 0x01, 0x50];
    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];

    /// A conversion of the Matroska file `input` that writes only the
    /// metadata files
    fn reading(
        input: PathBuf,
        rpu_out: Option<PathBuf>,
        hdr10plus_out: Option<PathBuf>,
    ) -> Conversion {
        Conversion {
            input,
            format: StreamFormat::Matroska,
            track: None,
            output: None,
            dolby_vision: None,
            hdr10plus: None,
            rpu_in: None,
            rpu_out,
            hdr10plus_out,
        }
    }

    fn run(conversion: &Conversion) -> Result<(), Failure> {
        convert(conversion, &mut |_| {}, &AtomicBool::new(false)).map(|_| ())
    }

    /// An SEI prefix NAL of HDR10+ metadata whose AverageRGB is `average`
    fn hdr10plus_sei(average: u32) -> Vec<u8> {
        let frame: Hdr10PlusJsonMetadata = serde_json::from_str(&format!(
            r#"{{
                "LuminanceParameters": {{
                    "AverageRGB": {average},
                    "LuminanceDistributions": {{
                        "DistributionIndex": [1, 5, 10, 25, 50, 75, 90, 95, 99],
                        "DistributionValues": [10, 20, 30, 40, 50, 60, 70, 80, 90]
                    }},
                    "MaxScl": [4000, 3900, 3800]
                }},
                "NumberOfWindows": 1,
                "TargetedSystemDisplayMaximumLuminance": 0,
                "SceneFrameIndex": 0,
                "SceneId": 0,
                "SequenceFrameIndex": 0
            }}"#
        ))
        .unwrap();

        encode_hevc_from_json(&frame, true).unwrap()
    }

    #[test]
    fn the_rpus_go_out_in_display_order_as_the_pass_writes_them() {
        let dir = tempfile::tempdir().unwrap();
        let fel = rpu_nal("transformers");
        let p8 = rpu_nal("pianist");
        let input = dir.path().join("in.mkv");
        // fel, p8, fel in the file, shown as fel, fel, p8
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, IDR, &fel]),
            (80, &[AUD, TRAIL, &p8]),
            (40, &[AUD, TRAIL, &fel]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let rpus = dir.path().join("out.bin");
        let mut conversion = reading(input, Some(rpus.clone()), None);

        run(&conversion).unwrap();
        let written = std::fs::read(&rpus).unwrap();
        assert_eq!(written, annex_b(&[&fel[2..], &fel[2..], &p8[2..]]));

        // the RPUs as the target leaves them, beside the stream
        conversion.dolby_vision = Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        conversion.output = Some(dir.path().join("out.hevc"));
        run(&conversion).unwrap();
        let written = std::fs::read(&rpus).unwrap();
        let profiles: Vec<u8> = nals(&written)
            .iter()
            .map(|rpu| rpu_info(rpu).unwrap().profile)
            .collect();
        assert_eq!(profiles, [8, 8, 8]);
        assert!(dir.path().join("out.hevc").is_file());
    }

    #[test]
    fn a_frame_without_an_rpu_repeats_the_one_before_it_in_stream_order() {
        let dir = tempfile::tempdir().unwrap();
        let fel = rpu_nal("transformers");
        let p8 = rpu_nal("pianist");
        let input = dir.path().join("in.mkv");
        let rpus = dir.path().join("out.bin");
        // the third frame in the file has none and repeats the second, and
        // it is shown between the other two
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, IDR, &fel]),
            (80, &[AUD, TRAIL, &p8]),
            (40, &[AUD, TRAIL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let conversion = reading(input.clone(), Some(rpus.clone()), None);

        let summary = convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            std::fs::read(&rpus).unwrap(),
            annex_b(&[&fel[2..], &p8[2..], &p8[2..]])
        );
        assert_eq!(summary.repeated.rpus, [1]);

        // a first frame without an RPU has nothing to repeat
        let blocks: &[(i16, Unit)] = &[(0, &[AUD, IDR]), (40, &[AUD, TRAIL, &fel])];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let failed = run(&conversion);
        assert!(
            matches!(failed, Err(Failure::Stream(ref m)) if m.contains("first frame")),
            "got: {failed:?}"
        );
    }

    #[test]
    fn the_hdr10plus_metadata_goes_out_in_display_order_with_gaps_filled_in_stream_order() {
        let dir = tempfile::tempdir().unwrap();
        let (dark, bright) = (hdr10plus_sei(100), hdr10plus_sei(300));
        let input = dir.path().join("in.mkv");
        let json = dir.path().join("out.json");
        // the third frame in the file has none and repeats the second, and
        // it is shown between the other two
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, &dark, IDR]),
            (80, &[AUD, &bright, TRAIL]),
            (40, &[AUD, TRAIL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();

        run(&reading(input.clone(), None, Some(json.clone()))).unwrap();
        let root = MetadataJsonRoot::from_file(&json).unwrap();
        let averages: Vec<u32> = root
            .scene_info
            .iter()
            .map(|frame| frame.luminance_parameters.average_rgb)
            .collect();
        assert_eq!(averages, [100, 300, 300]);
        assert_eq!(
            hdr10plus_file(&json).unwrap(),
            MetadataFile::Hdr10Plus { count: 3 }
        );

        // a first frame without metadata has nothing to repeat
        let blocks: &[(i16, Unit)] = &[(0, &[AUD, IDR]), (40, &[AUD, &dark, TRAIL])];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let failed = run(&reading(input, None, Some(json)));
        assert!(
            matches!(failed, Err(Failure::Stream(ref m)) if m.contains("first frame")),
            "got: {failed:?}"
        );
    }

    /// Set `REMUXKIT_DV_CLIP` to a Matroska file with Dolby Vision to compare
    /// its RPU files with dovi_tool's in `tools/`: as the RPUs are, at 8.1,
    /// and from the same stream written bare
    #[test]
    fn the_rpu_files_are_the_bytes_dovi_tool_writes() {
        let Ok(clip) = std::env::var("REMUXKIT_DV_CLIP") else {
            return;
        };
        let tool = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools")
            .join(format!("dovi_tool{}", std::env::consts::EXE_SUFFIX));
        if !tool.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip = PathBuf::from(clip);

        let reference = |mode: &[&str], name: &str| {
            let path = dir.path().join(name);
            let status = Command::new(&tool)
                .args(mode)
                .arg("extract-rpu")
                .arg("-i")
                .arg(&clip)
                .arg("-o")
                .arg(&path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "dovi_tool failed on {}", clip.display());
            std::fs::read(path).unwrap()
        };
        let ours = |input: &Path, format: StreamFormat, dolby_vision: Option<DolbyVision>| {
            let path = dir.path().join("ours.bin");
            let mut conversion = reading(input.to_owned(), Some(path.clone()), None);
            conversion.format = format;
            conversion.dolby_vision = dolby_vision;
            let summary = convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
            let written = std::fs::read(path).unwrap();

            // dovi_tool leaves out the frames that repeat the one before
            let kept: Vec<Nal> = nals(&written)
                .into_iter()
                .enumerate()
                .filter(|(display, _)| !summary.repeated.rpus.contains(&(*display as u64)))
                .map(|(_, rpu)| rpu)
                .collect();
            annex_b(&kept)
        };

        let as_is = reference(&[], "as-is.bin");
        assert!(
            ours(&clip, StreamFormat::Matroska, None) == as_is,
            "the RPUs as they are differ"
        );
        let to81 = Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        assert!(
            ours(&clip, StreamFormat::Matroska, to81) == reference(&["-m", "2"], "p81.bin"),
            "the 8.1 RPUs differ"
        );

        let bare = dir.path().join("bare.hevc");
        let mut writing = reading(clip.clone(), None, None);
        writing.output = Some(bare.clone());
        run(&writing).unwrap();
        assert!(
            ours(&bare, StreamFormat::Raw, None) == as_is,
            "the RPUs of the bare stream differ"
        );
    }
}
