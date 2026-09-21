use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use hdr10plus::metadata::Hdr10PlusMetadata;
use hdr10plus::metadata_json::generate_json;

use super::convert::START_CODE;
use super::display_order::Placed;
use super::generate::Generate;
use super::sei;
use super::{CHUNK, Failure, Nal, Payload, PayloadBuf};

/// The metadata a pass keeps for its files, and where each access unit is
/// shown
pub(crate) struct Extracts {
    /// Where the RPUs go, as `extract-rpu` writes them
    rpu_file: Option<PathBuf>,
    /// Where the HDR10+ metadata goes, as hdr10plus_tool writes it
    json: Option<PathBuf>,
    /// The RPU file made from the HDR10+ metadata
    generate: Option<Generate>,
    rpus: Kept,
    hdr10plus: Kept,
    placed: Vec<Placed>,
}

/// The payload of each access unit, by decode number
#[derive(Default)]
struct Kept(Vec<Option<PayloadBuf>>);

impl Kept {
    fn payload(&self, decoded: usize) -> Option<Payload<'_>> {
        self.0.get(decoded)?.as_deref()
    }

    fn keep(&mut self, decoded: usize, payload: PayloadBuf) {
        if self.0.len() <= decoded {
            self.0.resize(decoded + 1, None);
        }

        self.0[decoded] = Some(payload);
    }
}

impl Extracts {
    /// The files to write. `None` when there are none
    pub(crate) fn new(
        rpu_file: Option<PathBuf>,
        json: Option<PathBuf>,
        generate: Option<Generate>,
    ) -> Option<Extracts> {
        if rpu_file.is_none() && json.is_none() && generate.is_none() {
            return None;
        }

        Some(Extracts {
            rpu_file,
            json,
            generate,
            rpus: Kept::default(),
            hdr10plus: Kept::default(),
            placed: Vec::new(),
        })
    }

    /// An RPU NAL as it goes out, in the access unit `decoded`
    pub(crate) fn rpu(&mut self, decoded: u64, nal: Nal) {
        if self.rpu_file.is_some() {
            // the file carries each RPU without its NAL header
            let rpu: PayloadBuf = nal.get(2..).unwrap_or_default().to_vec();
            self.rpus.keep(decoded as usize, rpu);
        }
    }

    /// An SEI prefix NAL as it goes out, in the access unit `decoded`
    pub(crate) fn sei(&mut self, decoded: u64, nal: Nal) -> Result<(), Failure> {
        if self.json.is_none() && self.generate.is_none() {
            return Ok(());
        }
        let Some(payload) = sei::hdr10plus_payload(nal) else {
            return Ok(());
        };
        if self.hdr10plus.payload(decoded as usize).is_some() {
            return Err(Failure::Stream(format!(
                "frame {decoded} in stream order carries two HDR10+ messages"
            )));
        }
        self.hdr10plus.keep(decoded as usize, payload);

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
        if let Some(path) = &self.rpu_file {
            let (rpus, decoded) = fill(&self.rpus, &order, "RPU")?;
            write_rpus(path, &rpus)?;
            repeated.rpus = displayed(decoded);
        }

        if self.json.is_some() || self.generate.is_some() {
            let (frames, decoded) = fill(&self.hdr10plus, &order, "HDR10+ metadata")?;
            if let Some(path) = &self.json {
                write_hdr10plus(path, &frames)?;
            }

            if let Some(generate) = &self.generate {
                generate.write(&frames)?;
            }

            repeated.hdr10plus = displayed(decoded);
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

/// Each frame's payload, in display order. An access unit without one
/// repeats the unit before it in stream order, as hdr10plus_tool does for
/// HDR10+. Returns the payloads and the decode numbers that repeat
fn fill<'a>(
    kept: &'a Kept,
    order: &[usize],
    what: &str,
) -> Result<(Vec<Payload<'a>>, Vec<usize>), Failure> {
    let mut filled = Vec::with_capacity(order.len());
    let mut repeated = Vec::new();
    let mut last = None;
    for decoded in 0..order.len() {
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

    let shown = order.iter().map(|&decoded| filled[decoded]).collect();
    Ok((shown, repeated))
}

/// The RPUs as `extract-rpu` writes them: each behind a four-byte start
/// code
fn write_rpus(path: &Path, rpus: &[Payload]) -> Result<(), Failure> {
    let mut out = BufWriter::with_capacity(CHUNK, File::create(path)?);
    for rpu in rpus {
        out.write_all(&START_CODE)?;
        out.write_all(rpu)?;
    }
    out.flush()?;

    Ok(())
}

/// The metadata as hdr10plus_tool writes it
fn write_hdr10plus(path: &Path, frames: &[Payload]) -> Result<(), Failure> {
    let metadata = frames
        .iter()
        .enumerate()
        .map(|(display, payload)| hdr10plus_metadata(payload, display))
        .collect::<Result<Vec<_>, _>>()?;
    let list: Vec<&Hdr10PlusMetadata> = metadata.iter().collect();
    let json = generate_json(&list, "remuxkit", env!("CARGO_PKG_VERSION"));

    let mut out = BufWriter::with_capacity(CHUNK, File::create(path)?);
    serde_json::to_writer_pretty(&mut out, &json).map_err(|e| failed(&e.to_string()))?;
    writeln!(out)?;
    out.flush()?;

    Ok(())
}

/// The HDR10+ metadata of the frame shown at `display`, read and checked
/// as hdr10plus_tool reads it
pub(super) fn hdr10plus_metadata(
    payload: Payload,
    display: usize,
) -> Result<Hdr10PlusMetadata, Failure> {
    Hdr10PlusMetadata::parse(payload)
        .and_then(|meta| meta.validate().map(|()| meta))
        .map_err(|e| {
            Failure::Stream(format!(
                "frame {display}: the HDR10+ metadata cannot be read: {e}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;

    use hdr10plus::metadata_json::MetadataJsonRoot;

    use super::super::{Conversion, StreamFormat, convert, rpu_info};
    use super::*;
    use crate::probe::{HdrMetadataFile, hdr10plus_file};
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{Unit, annex_b, hdr10plus_sei, matroska_hevc_timed, nals, rpu_nal};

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
            hdr10plus_in: None,
            rpu_out,
            hdr10plus_out,
            generate: None,
        }
    }

    fn run(conversion: &Conversion) -> Result<(), Failure> {
        convert(conversion, &mut |_| {}, &AtomicBool::new(false)).map(|_| ())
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
            HdrMetadataFile::Hdr10Plus { count: 3 }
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
