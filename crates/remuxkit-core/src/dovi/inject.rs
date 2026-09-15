use std::collections::VecDeque;
use std::ops::Range;
use std::path::Path;

use super::Failure;
use super::display_order::Placed;

/// The NAL header of an RPU, which an RPU file leaves out
const RPU_HEADER: [u8; 2] = [0x7C, 0x01];

/// An RPU file as `extract-rpu` writes it, held whole in memory
struct RpuFile {
    bytes: Vec<u8>,
    /// Where each RPU lies in `bytes`, by display number
    rpus: Vec<Range<usize>>,
}

impl RpuFile {
    /// Each RPU runs from behind its start code to the next start code. The
    /// zeros in front of a start code belong to the code
    fn read(path: &Path) -> Result<RpuFile, Failure> {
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

        Ok(RpuFile { bytes, rpus })
    }

    fn count(&self) -> u64 {
        self.rpus.len() as u64
    }

    /// The RPU shown at `display` as a NAL, header included
    fn nal(&self, display: u64) -> Option<Vec<u8>> {
        let range = self.rpus.get(display as usize)?;
        let mut nal = RPU_HEADER.to_vec();
        nal.extend_from_slice(&self.bytes[range.clone()]);

        Some(nal)
    }
}

/// An RPU file the pass writes in place of the track's RPUs, and the access
/// units that wait for their RPU.
///
/// A unit's RPU is known once its display number is. Units go out in decode
/// order, so a unit also waits for every unit before it
pub(crate) struct Injection {
    rpus: RpuFile,
    /// The units from decode number `first` on
    waiting: VecDeque<Waiting>,
    first: u64,
    /// The units placed so far
    frames: u64,
}

/// One access unit as it will go out, before its RPU
#[derive(Default)]
struct Waiting {
    /// Its NAL units, each behind a start code
    bytes: Vec<u8>,
    display: Option<u64>,
}

/// An access unit whose RPU is known
pub(crate) struct Ready {
    pub(crate) decoded: u64,
    pub(crate) display: u64,
    /// Its NAL units, each behind a start code
    pub(crate) bytes: Vec<u8>,
    /// The file's RPU for it, header included
    pub(crate) rpu: Vec<u8>,
}

impl Injection {
    /// The RPU file at `path`, read whole
    pub(crate) fn read(path: &Path) -> Result<Injection, Failure> {
        Ok(Injection {
            rpus: RpuFile::read(path)?,
            waiting: VecDeque::new(),
            first: 0,
            frames: 0,
        })
    }

    /// The bytes of the access unit `decoded`, for its NAL units
    pub(crate) fn unit(&mut self, decoded: u64) -> Result<&mut Vec<u8>, Failure> {
        Ok(&mut self.slot(decoded)?.bytes)
    }

    pub(crate) fn placed(&mut self, placed: &[Placed]) -> Result<(), Failure> {
        for unit in placed {
            self.slot(unit.decoded)?.display = Some(unit.display);
        }
        self.frames += placed.len() as u64;

        Ok(())
    }

    /// The first access unit in decode order, once its display number is
    /// known. Fails when the file has no RPU for that number
    pub(crate) fn ready(&mut self) -> Result<Option<Ready>, Failure> {
        let Some(display) = self.waiting.front().and_then(|unit| unit.display) else {
            return Ok(None);
        };
        let rpu = self.rpus.nal(display).ok_or_else(|| {
            failed(&format!(
                "the RPU file holds {} for more frames",
                plural(self.rpus.count(), "RPU")
            ))
        })?;
        let unit = self.waiting.pop_front().unwrap_or_default();
        let decoded = self.first;
        self.first += 1;

        Ok(Some(Ready {
            decoded,
            display,
            bytes: unit.bytes,
            rpu,
        }))
    }

    /// The access units still waiting once the stream has ended. The parser
    /// numbers only units with a picture, so these hold none, like a
    /// delimiter at the very end. Fails when the file's RPUs and the frames
    /// differ in count
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, Failure> {
        if self.waiting.iter().any(|unit| unit.display.is_some()) {
            return Err(failed("the frames could not be put in display order"));
        }
        let count = self.rpus.count();
        if count != self.frames {
            return Err(failed(&format!(
                "the RPU file holds {} for {}",
                plural(count, "RPU"),
                plural(self.frames, "frame")
            )));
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

/// `1 RPU`, `2 RPUs`
fn plural(count: u64, noun: &str) -> String {
    match count {
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;

    use super::super::{Conversion, StreamFormat, convert, rpu_info};
    use super::*;
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{Nal, Unit, annex_b, matroska_hevc_timed, nals, rpu_nal};

    const AUD: Nal = &[0x46, 0x01, 0x50];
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

        let file = RpuFile::read(&path).unwrap();
        assert_eq!(file.count(), 2);
        assert_eq!(file.nal(0), Some(fel.clone()));
        assert_eq!(file.nal(1), Some(p8.clone()));
        assert_eq!(file.nal(2), None);

        let reason = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            match RpuFile::read(&path) {
                Err(Failure::Stream(message)) => message,
                _ => panic!("the file should fail as a stream"),
            }
        };
        assert!(reason(b"").contains("no RPU"));
        assert!(reason(b"not an rpu file").contains("start code"));
        assert!(reason(&annex_b(&[&fel[2..], &[], &p8[2..]])).contains("RPU 1"));
        assert!(matches!(
            RpuFile::read(&dir.path().join("none.bin")),
            Err(Failure::Io(_))
        ));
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
    fn a_file_with_another_count_of_rpus_fails_the_pass() {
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
}
