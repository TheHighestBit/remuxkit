use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::ops::Range;
use std::path::Path;

use hdr10plus::hevc::encode_hevc_from_json;
use hdr10plus::metadata_json::Hdr10PlusJsonMetadata;
use hevc_parser::hevc::NALUnit;
use serde::Deserialize;
use serde::de::{self, SeqAccess, Visitor};

use super::convert::START_CODE;
use super::display_order::Placed;
use super::files::Json;
use super::{CHUNK, Failure, Nal};

/// The NAL header of an RPU, which an RPU file leaves out
const RPU_HEADER: [u8; 2] = [0x7C, 0x01];

/// A metadata file held in memory, one payload per frame in display order
struct Payloads {
    /// `the RPU file`, for the messages
    name: &'static str,
    /// What the file holds one and many of, for the messages
    noun: (&'static str, &'static str),
    bytes: Vec<u8>,
    /// Where each payload lies in `bytes`
    ranges: Vec<Range<usize>>,
}

impl Payloads {
    fn new(name: &'static str, noun: (&'static str, &'static str)) -> Payloads {
        Payloads {
            name,
            noun,
            bytes: Vec::new(),
            ranges: Vec::new(),
        }
    }

    fn push(&mut self, payload: &[u8]) {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(payload);
        self.ranges.push(start..self.bytes.len());
    }

    /// The payload shown at `display`. Fails when the file ends before it
    fn get(&self, display: u64) -> Result<&[u8], Failure> {
        let range = self.ranges.get(display as usize).ok_or_else(|| {
            failed(&format!(
                "{} holds {} for more frames",
                self.name,
                self.count()
            ))
        })?;

        Ok(&self.bytes[range.clone()])
    }

    /// Fails when the file holds a payload for another number of frames
    fn check(&self, frames: u64) -> Result<(), Failure> {
        if self.ranges.len() as u64 == frames {
            return Ok(());
        }

        Err(failed(&format!(
            "{} holds {} for {}",
            self.name,
            self.count(),
            plural(frames, ("frame", "frames"))
        )))
    }

    /// `2 RPUs`
    fn count(&self) -> String {
        plural(self.ranges.len() as u64, self.noun)
    }
}

/// An RPU file as `extract-rpu` writes it, read whole. Each RPU runs from
/// behind its start code to the next start code. The zeros in front of a
/// start code belong to the code
fn read_rpus(path: &Path) -> Result<Payloads, Failure> {
    let bytes = std::fs::read(path)?;
    let mut rpus: Vec<Range<usize>> = Vec::new();
    let mut zeros = 0;
    for (at, &byte) in bytes.iter().enumerate() {
        if byte == 1 && zeros >= 3 {
            if let Some(last) = rpus.last_mut() {
                last.end = at - zeros;
            }
            rpus.push(at + 1..bytes.len());
        } else if rpus.is_empty() && byte != 0 {
            return Err(failed("the RPU file does not start with a start code"));
        }

        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    if let Some(last) = rpus.last_mut() {
        last.end = bytes.len() - zeros;
    }

    if rpus.is_empty() {
        return Err(failed("the RPU file holds no RPU"));
    }
    if let Some(empty) = rpus.iter().position(Range::is_empty) {
        return Err(failed(&format!("RPU {empty} of the RPU file is empty")));
    }

    Ok(Payloads {
        bytes,
        ranges: rpus,
        ..Payloads::new("the RPU file", ("RPU", "RPUs"))
    })
}

/// A JSON file as hdr10plus_tool writes it. Each frame is encoded as an SEI
/// prefix NAL while the file is read, so the JSON is never held whole
fn read_hdr10plus(path: &Path) -> Result<Payloads, Failure> {
    let reader = BufReader::with_capacity(CHUNK, File::open(path)?);
    let json: Json<Encoded> = serde_json::from_reader(reader)
        .map_err(|e| failed(&format!("the HDR10+ file cannot be read: {e}")))?;
    let nals = json.frames.0;
    if nals.ranges.is_empty() {
        return Err(failed("the HDR10+ file holds no frames"));
    }

    Ok(nals)
}

/// The frame list of an HDR10+ file, each frame as the SEI prefix NAL
/// hdr10plus_tool's inject writes for it
struct Encoded(Payloads);

impl<'de> Deserialize<'de> for Encoded {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Encoded, D::Error> {
        struct Frames;

        impl<'de> Visitor<'de> for Frames {
            type Value = Encoded;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a list of frames")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Encoded, A::Error> {
                let mut nals = Payloads::new("the HDR10+ file", ("entry", "entries"));
                while let Some(frame) = seq.next_element::<Hdr10PlusJsonMetadata>()? {
                    // validated, as hdr10plus_tool validates by default
                    let nal = encode_hevc_from_json(&frame, true).map_err(|e| {
                        de::Error::custom(format!("frame {}: {e}", nals.ranges.len()))
                    })?;
                    nals.push(&nal);
                }

                Ok(Encoded(nals))
            }
        }

        deserializer.deserialize_seq(Frames)
    }
}

/// The metadata files the pass writes in place of the track's, and the
/// access units that wait for them.
///
/// A unit's metadata is known once its display number is. Units go out in
/// decode order, so a unit also waits for every unit before it
pub(crate) struct Injection {
    /// RPUs without their NAL header
    rpus: Option<Payloads>,
    /// SEI prefix NALs
    hdr10plus: Option<Payloads>,
    /// The units from decode number `first` on
    waiting: VecDeque<Waiting>,
    first: u64,
    /// The units placed so far
    frames: u64,
}

/// One access unit as it will go out, before its metadata
#[derive(Default)]
struct Waiting {
    /// Its NAL units, each behind a start code
    bytes: Vec<u8>,
    /// Where its first slice starts in `bytes`
    slice: Option<usize>,
    display: Option<u64>,
}

/// An access unit whose metadata is known
pub(crate) struct Ready {
    pub(crate) decoded: u64,
    pub(crate) display: u64,
    /// Its NAL units, each behind a start code
    pub(crate) bytes: Vec<u8>,
    /// Where its first slice starts in `bytes`, the end without one
    pub(crate) slice: usize,
    /// The RPU file's RPU for it, header included
    pub(crate) rpu: Option<Vec<u8>>,
    /// The HDR10+ file's SEI prefix NAL for it
    pub(crate) hdr10plus: Option<Vec<u8>>,
}

impl Injection {
    /// The files at `rpus` and `hdr10plus`, read whole. `None` without
    /// either
    pub(crate) fn read(
        rpus: Option<&Path>,
        hdr10plus: Option<&Path>,
    ) -> Result<Option<Injection>, Failure> {
        if rpus.is_none() && hdr10plus.is_none() {
            return Ok(None);
        }

        Ok(Some(Injection {
            rpus: rpus.map(read_rpus).transpose()?,
            hdr10plus: hdr10plus.map(read_hdr10plus).transpose()?,
            waiting: VecDeque::new(),
            first: 0,
            frames: 0,
        }))
    }

    pub(crate) fn writes_rpus(&self) -> bool {
        self.rpus.is_some()
    }

    pub(crate) fn writes_hdr10plus(&self) -> bool {
        self.hdr10plus.is_some()
    }

    /// Adds a NAL unit to the access unit `decoded`
    pub(crate) fn nal(&mut self, decoded: u64, data: Nal) -> Result<(), Failure> {
        let unit = self.slot(decoded)?;
        let slice = data.first().is_some_and(|b| NALUnit::is_type_slice(b >> 1));
        if slice && unit.slice.is_none() {
            unit.slice = Some(unit.bytes.len());
        }

        unit.bytes.extend_from_slice(&START_CODE);
        unit.bytes.extend_from_slice(data);

        Ok(())
    }

    pub(crate) fn placed(&mut self, placed: &[Placed]) -> Result<(), Failure> {
        for unit in placed {
            self.slot(unit.decoded)?.display = Some(unit.display);
        }
        self.frames += placed.len() as u64;

        Ok(())
    }

    /// The first access unit in decode order, once its display number is
    /// known. Fails when a file ends before that number, and when HDR10+
    /// metadata goes into a unit without a slice
    pub(crate) fn ready(&mut self) -> Result<Option<Ready>, Failure> {
        let Some(unit) = self.waiting.front() else {
            return Ok(None);
        };
        let Some(display) = unit.display else {
            return Ok(None);
        };
        let rpu = match &self.rpus {
            Some(rpus) => Some([&RPU_HEADER[..], rpus.get(display)?].concat()),
            None => None,
        };

        let hdr10plus = match &self.hdr10plus {
            Some(nals) => Some(nals.get(display)?.to_vec()),
            None => None,
        };

        if hdr10plus.is_some() && unit.slice.is_none() {
            return Err(failed(&format!(
                "frame {} in stream order has no slice to put its HDR10+ metadata before",
                self.first
            )));
        }

        let unit = self.waiting.pop_front().unwrap_or_default();
        let decoded = self.first;
        self.first += 1;

        Ok(Some(Ready {
            decoded,
            display,
            slice: unit.slice.unwrap_or(unit.bytes.len()),
            bytes: unit.bytes,
            rpu,
            hdr10plus,
        }))
    }

    /// The access units still waiting once the stream has ended. The parser
    /// numbers only units with a picture, so these hold none, like a
    /// delimiter at the very end. Fails when a file and the frames differ
    /// in count
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, Failure> {
        if self.waiting.iter().any(|unit| unit.display.is_some()) {
            return Err(failed("the frames could not be put in display order"));
        }
        for file in [&self.rpus, &self.hdr10plus].into_iter().flatten() {
            file.check(self.frames)?;
        }

        Ok(self.waiting.drain(..).flat_map(|unit| unit.bytes).collect())
    }

    /// The waiting unit `decoded`, added when it is new
    fn slot(&mut self, decoded: u64) -> Result<&mut Waiting, Failure> {
        let index = decoded
            .checked_sub(self.first)
            .ok_or_else(|| failed("the access units are out of stream order"))?
            as usize;
        if self.waiting.len() <= index {
            self.waiting.resize_with(index + 1, Waiting::default);
        }

        Ok(&mut self.waiting[index])
    }
}

fn failed(message: &str) -> Failure {
    Failure::Stream(message.to_owned())
}

/// `1 entry`, `2 entries`
fn plural(count: u64, (one, many): (&str, &str)) -> String {
    match count {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufWriter, Write};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;

    use hdr10plus::metadata_json::MetadataJsonRoot;

    use super::super::{Conversion, StreamFormat, convert, rpu_info};
    use super::*;
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{
        Nal, Unit, annex_b, hdr10plus_frame, hdr10plus_json, hdr10plus_sei, matroska_hevc_timed,
        nals, rpu_nal,
    };

    const AUD: Nal = &[0x46, 0x01, 0x50];
    const SEI: Nal = &[0x4E, 0x01, 0x05, 0x03, 0x01, 0x02, 0x03, 0x80];
    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];
    const EL: Nal = &[0x7E, 0x01, 0xAA];

    /// A conversion of the Matroska file `input` to the stream `output`
    fn writing(input: PathBuf, output: PathBuf) -> Conversion {
        Conversion {
            input,
            format: StreamFormat::Matroska,
            track: None,
            output: Some(output),
            dolby_vision: None,
            hdr10plus: None,
            rpu_in: None,
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
        }
    }

    fn run(conversion: &Conversion) -> Result<(), Failure> {
        convert(conversion, &mut |_| {}, &AtomicBool::new(false)).map(|_| ())
    }

    #[test]
    fn an_rpu_file_is_split_at_its_start_codes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.bin");
        let fel = rpu_nal("transformers");
        let p8 = rpu_nal("pianist");
        // the zeros in front of a start code and at the end are no RPU's
        let mut bytes = annex_b(&[&fel[2..]]);
        bytes.push(0);
        bytes.extend(annex_b(&[&p8[2..]]));
        bytes.extend([0, 0]);
        std::fs::write(&path, &bytes).unwrap();

        let file = read_rpus(&path).unwrap();
        assert_eq!(file.count(), "2 RPUs");
        assert_eq!(file.get(0).unwrap(), &fel[2..]);
        assert_eq!(file.get(1).unwrap(), &p8[2..]);
        assert!(file.get(2).is_err());

        let reason = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            match read_rpus(&path) {
                Err(Failure::Stream(message)) => message,
                _ => panic!("the file should fail as a stream"),
            }
        };
        assert!(reason(b"").contains("no RPU"));
        assert!(reason(b"not an rpu file").contains("start code"));
        assert!(reason(&annex_b(&[&fel[2..], &[], &p8[2..]])).contains("RPU 1"));
        assert!(matches!(
            read_rpus(&dir.path().join("none.bin")),
            Err(Failure::Io(_))
        ));
    }

    #[test]
    fn an_hdr10plus_file_is_encoded_frame_by_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.json");
        let write = |frames: &[String]| std::fs::write(&path, hdr10plus_json(frames)).unwrap();

        write(&[hdr10plus_frame(100), hdr10plus_frame(300)]);
        let file = read_hdr10plus(&path).unwrap();
        assert_eq!(file.count(), "2 entries");
        assert_eq!(file.get(0).unwrap(), hdr10plus_sei(100));
        assert_eq!(file.get(1).unwrap(), hdr10plus_sei(300));

        let reason = |frames: &[String]| {
            write(frames);
            match read_hdr10plus(&path) {
                Err(Failure::Stream(message)) => message,
                _ => panic!("the file should fail as a stream"),
            }
        };
        assert!(reason(&[]).contains("no frames"));
        // profile A wants no target display
        let targeted = hdr10plus_frame(100).replace("Luminance\": 0", "Luminance\": 400");
        assert!(reason(&[hdr10plus_frame(100), targeted]).contains("frame 1"));
    }

    #[test]
    fn each_frame_gets_the_rpu_of_its_display_number_after_its_last_nal() {
        let dir = tempfile::tempdir().unwrap();
        let fel = rpu_nal("transformers");
        let p8 = rpu_nal("pianist");
        let input = dir.path().join("in.mkv");
        // shown as 0, 2, 1, 3. The track's own RPUs and layer go
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, IDR, &fel, EL]),
            (80, &[AUD, TRAIL, &fel, EL]),
            (40, &[AUD, TRAIL, &fel, EL]),
            (120, &[AUD, IDR, &fel, EL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let rpus = dir.path().join("in.bin");
        std::fs::write(&rpus, annex_b(&[&p8[2..], &p8[2..], &fel[2..], &p8[2..]])).unwrap();
        let output = dir.path().join("out.hevc");
        let mut conversion = writing(input, output.clone());
        conversion.rpu_in = Some(rpus.clone());

        run(&conversion).unwrap();
        let out = std::fs::read(&output).unwrap();
        assert_eq!(
            nals(&out),
            [
                AUD,
                IDR,
                &p8[..], //
                AUD,
                TRAIL,
                &fel[..], //
                AUD,
                TRAIL,
                &p8[..], //
                AUD,
                IDR,
                &p8[..],
            ]
        );

        // the RPUs extracted are the ones written
        let extracted = dir.path().join("out.bin");
        conversion.rpu_out = Some(extracted.clone());
        run(&conversion).unwrap();
        assert_eq!(
            std::fs::read(&extracted).unwrap(),
            std::fs::read(&rpus).unwrap()
        );

        // the target applies to the file's RPUs
        conversion.dolby_vision = Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        run(&conversion).unwrap();
        let out = std::fs::read(&output).unwrap();
        let profiles: Vec<u8> = nals(&out)
            .iter()
            .filter(|nal| nal[0] >> 1 == 62)
            .map(|rpu| rpu_info(rpu).unwrap().profile)
            .collect();
        assert_eq!(profiles, [8, 8, 8, 8]);
    }

    #[test]
    fn each_frame_gets_the_hdr10plus_of_its_display_number_before_its_first_slice() {
        let dir = tempfile::tempdir().unwrap();
        let own = hdr10plus_sei(999);
        let input = dir.path().join("in.mkv");
        // shown as 0, 2, 1. The track's own HDR10+ goes, its other SEI stays
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, SEI, &own, IDR, IDR]),
            (80, &[AUD, &own, TRAIL]),
            (40, &[AUD, TRAIL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let json = dir.path().join("in.json");
        let frames = Vec::from([100, 200, 300].map(hdr10plus_frame));
        std::fs::write(&json, hdr10plus_json(&frames)).unwrap();
        let output = dir.path().join("out.hevc");
        let mut conversion = writing(input, output.clone());
        conversion.hdr10plus_in = Some(json);

        run(&conversion).unwrap();
        let (first, second, third) = (hdr10plus_sei(100), hdr10plus_sei(200), hdr10plus_sei(300));
        let out = std::fs::read(&output).unwrap();
        assert_eq!(
            nals(&out),
            [
                AUD,
                SEI,
                &first[..],
                IDR,
                IDR, //
                AUD,
                &third[..],
                TRAIL, //
                AUD,
                &second[..],
                TRAIL,
            ]
        );

        // the metadata extracted is the file's
        let extracted = dir.path().join("out.json");
        conversion.hdr10plus_out = Some(extracted.clone());
        run(&conversion).unwrap();
        let averages: Vec<u32> = MetadataJsonRoot::from_file(&extracted)
            .unwrap()
            .scene_info
            .iter()
            .map(|frame| frame.luminance_parameters.average_rgb)
            .collect();
        assert_eq!(averages, [100, 200, 300]);

        // with an RPU file too, the RPU still goes last
        let p8 = rpu_nal("pianist");
        let rpus = dir.path().join("in.bin");
        std::fs::write(&rpus, annex_b(&[&p8[2..]; 3])).unwrap();
        conversion.rpu_in = Some(rpus);
        run(&conversion).unwrap();
        let out = std::fs::read(&output).unwrap();
        let kinds: Vec<u8> = nals(&out).iter().map(|nal| nal[0] >> 1).collect();
        assert_eq!(
            kinds,
            [35, 39, 39, 19, 19, 62, 35, 39, 1, 62, 35, 39, 1, 62]
        );
    }

    #[test]
    fn a_file_with_another_count_fails_the_pass() {
        let dir = tempfile::tempdir().unwrap();
        let p8 = rpu_nal("pianist");
        let input = dir.path().join("in.mkv");
        let blocks: &[(i16, Unit)] = &[(0, &[IDR]), (80, &[TRAIL]), (40, &[TRAIL])];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let rpus = dir.path().join("in.bin");
        let mut conversion = writing(input, dir.path().join("out.hevc"));
        conversion.rpu_in = Some(rpus.clone());
        let with = |count: usize| {
            let file: Vec<Nal> = vec![&p8[2..]; count];
            std::fs::write(&rpus, annex_b(&file)).unwrap();
            run(&conversion)
        };

        assert!(with(3).is_ok());
        let short = with(2);
        assert!(
            matches!(short, Err(Failure::Stream(ref m)) if m.contains("2 RPUs for more frames")),
            "got: {short:?}"
        );
        let long = with(4);
        assert!(
            matches!(long, Err(Failure::Stream(ref m)) if m.contains("4 RPUs for 3 frames")),
            "got: {long:?}"
        );

        let json = dir.path().join("in.json");
        conversion.rpu_in = None;
        conversion.hdr10plus_in = Some(json.clone());
        let with = |count: usize| {
            let frames = vec![hdr10plus_frame(100); count];
            std::fs::write(&json, hdr10plus_json(&frames)).unwrap();
            run(&conversion)
        };

        assert!(with(3).is_ok());
        let short = with(2);
        assert!(
            matches!(short, Err(Failure::Stream(ref m)) if m.contains("2 entries for more frames")),
            "got: {short:?}"
        );
        let long = with(4);
        assert!(
            matches!(long, Err(Failure::Stream(ref m)) if m.contains("4 entries for 3 frames")),
            "got: {long:?}"
        );
    }

    /// Set `REMUXKIT_DV_CLIP` to a Matroska file with Dolby Vision to compare
    /// the pass with `dovi_tool inject-rpu` in `tools/`. The clip is written
    /// bare at 8.1 first, since dovi_tool keeps the enhancement layer the
    /// pass drops. The RPUs go in reversed, so each frame gets another's
    #[test]
    fn the_stream_is_the_bytes_dovi_tool_inject_rpu_writes() {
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

        let bare = dir.path().join("bare.hevc");
        let rpus = dir.path().join("rpus.bin");
        let mut bared = writing(clip.clone(), bare.clone());
        bared.rpu_out = Some(rpus.clone());
        bared.dolby_vision = Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        run(&bared).unwrap();
        let written = std::fs::read(&rpus).unwrap();
        let mut reversed = nals(&written);
        reversed.reverse();
        let reversed_path = dir.path().join("reversed.bin");
        std::fs::write(&reversed_path, annex_b(&reversed)).unwrap();

        let theirs = dir.path().join("theirs.hevc");
        let status = Command::new(&tool)
            .arg("inject-rpu")
            .arg("-i")
            .arg(&bare)
            .arg("--rpu-in")
            .arg(&reversed_path)
            .arg("--no-add-aud")
            .arg("-o")
            .arg(&theirs)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "dovi_tool failed on {}", bare.display());
        let theirs = std::fs::read(theirs).unwrap();

        for (input, format) in [(bare, StreamFormat::Raw), (clip, StreamFormat::Matroska)] {
            let ours = dir.path().join("ours.hevc");
            let mut injected = writing(input, ours.clone());
            injected.format = format;
            injected.rpu_in = Some(reversed_path.clone());
            run(&injected).unwrap();
            let ours = std::fs::read(ours).unwrap();
            assert_eq!(ours.len(), theirs.len(), "the {format:?} lengths differ");
            assert!(ours == theirs, "the {format:?} bytes differ");
        }
    }

    /// Whether two files hold the same bytes, read a chunk at a time
    fn same_bytes(a: &Path, b: &Path) -> bool {
        let open = |path: &Path| BufReader::with_capacity(CHUNK, File::open(path).unwrap());
        let (mut a, mut b) = (open(a), open(b));
        loop {
            let (x, y) = (a.fill_buf().unwrap(), b.fill_buf().unwrap());
            let n = x.len().min(y.len());
            if n == 0 {
                return x.len() == y.len();
            }

            if x[..n] != y[..n] {
                return false;
            }

            a.consume(n);
            b.consume(n);
        }
    }

    /// Set `REMUXKIT_DV_HDR10PLUS_CLIP` to a Matroska file with Dolby Vision
    /// and HDR10+ to compare the pass with `hdr10plus_tool inject` and
    /// `dovi_tool inject-rpu` in `tools/`. The clip is written bare at 8.1
    /// first, since the tools read bare streams only and dovi_tool keeps
    /// the enhancement layer the pass drops. The metadata goes in reversed,
    /// so each frame gets another's. For both files at once, dovi_tool runs
    /// on hdr10plus_tool's stream
    #[test]
    fn the_streams_are_the_bytes_the_tools_inject() {
        let Ok(clip) = std::env::var("REMUXKIT_DV_HDR10PLUS_CLIP") else {
            return;
        };
        let tool = |name: &str| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tools")
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
        };
        let (hdr10plus_tool, dovi_tool) = (tool("hdr10plus_tool"), tool("dovi_tool"));
        if !hdr10plus_tool.is_file() || !dovi_tool.is_file() {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let clip = PathBuf::from(clip);

        let bare = path("bare.hevc");
        let mut bared = writing(clip.clone(), bare.clone());
        bared.dolby_vision = Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        bared.rpu_out = Some(path("rpus.bin"));
        bared.hdr10plus_out = Some(path("metadata.json"));
        run(&bared).unwrap();

        let written = std::fs::read(path("rpus.bin")).unwrap();
        let mut rpus = nals(&written);
        rpus.reverse();
        let reversed_rpus = path("reversed.bin");
        std::fs::write(&reversed_rpus, annex_b(&rpus)).unwrap();
        let mut root = MetadataJsonRoot::from_file(path("metadata.json")).unwrap();
        root.scene_info.reverse();
        let reversed_json = path("reversed.json");
        let mut out = BufWriter::new(File::create(&reversed_json).unwrap());
        serde_json::to_writer(&mut out, &root).unwrap();
        out.flush().unwrap();

        let succeed = |command: &mut Command| {
            let status = command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{command:?} failed");
        };
        let hdr10plus_only = path("hdr10plus.hevc");
        succeed(
            Command::new(&hdr10plus_tool)
                .arg("inject")
                .arg("-i")
                .arg(&bare)
                .arg("-j")
                .arg(&reversed_json)
                .arg("-o")
                .arg(&hdr10plus_only),
        );
        let both = path("both.hevc");
        succeed(
            Command::new(&dovi_tool)
                .arg("inject-rpu")
                .arg("-i")
                .arg(&hdr10plus_only)
                .arg("--rpu-in")
                .arg(&reversed_rpus)
                .arg("--no-add-aud")
                .arg("-o")
                .arg(&both),
        );

        let ours = path("ours.hevc");
        for (input, format) in [(bare, StreamFormat::Raw), (clip, StreamFormat::Matroska)] {
            let mut injected = writing(input, ours.clone());
            injected.format = format;
            injected.hdr10plus_in = Some(reversed_json.clone());
            for (rpu_in, theirs) in [(None, &hdr10plus_only), (Some(&reversed_rpus), &both)] {
                injected.rpu_in = rpu_in.cloned();
                run(&injected).unwrap();
                assert!(
                    same_bytes(&ours, theirs),
                    "{format:?} with the RPU file {rpu_in:?}: the bytes differ"
                );
            }
        }
    }
}
