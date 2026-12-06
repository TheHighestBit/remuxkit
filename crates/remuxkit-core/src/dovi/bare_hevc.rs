use std::fs::File;
use std::io::{self, BufReader, Read};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use hevc_parser::HevcParser;
use hevc_parser::hevc::NALUnit;
use hevc_parser::io::IoProcessor;

use super::convert::{Pass, Summary};
use super::display_order::presented;
use super::writer::UnitWriter;
use super::{CHUNK, ENDS_INSIDE_A_UNIT, Failure, Nal, Progress, is_unread_rpu};

/// The bytes of the start code that the parser finds a unit behind
const START_CODE_BYTES: usize = 3;

/// The bytes of a unit's header
const HEADER_BYTES: usize = 2;

/// What the reader saw, shared with the driver that reports it
#[derive(Default)]
struct Reading {
    bytes: AtomicU64,
}

/// A reader that fills the buffer it is given. The walk over a bare stream
/// takes a short read for the end of the stream
pub(super) struct Counted<R> {
    inner: R,
    reading: Arc<Reading>,
}

impl<R> Counted<R> {
    pub(super) fn new(inner: R) -> Counted<R> {
        Counted {
            inner,
            reading: Arc::default(),
        }
    }
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.inner.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.reading.bytes.fetch_add(filled as u64, Relaxed);
        Ok(filled)
    }
}

/// The pass as hevc_parser's callback over a bare stream
struct Driver<'a, W: UnitWriter> {
    input: PathBuf,
    pass: Pass<W>,
    /// The access unit begun last
    unit: Option<u64>,
    reading: Arc<Reading>,
    progress: Progress<'a>,
    cancel: &'a AtomicBool,
    /// The failure behind the error hevc_parser hands back
    failure: Option<Failure>,
    /// The frames the parser has numbered so far
    seen: usize,
}

impl<W: UnitWriter> IoProcessor for Driver<'_, W> {
    fn input(&self) -> &PathBuf {
        &self.input
    }

    fn update_progress(&mut self, _delta: u64) {}

    fn process_nals(
        &mut self,
        parser: &HevcParser,
        nals: &[NALUnit],
        chunk: &[u8],
    ) -> anyhow::Result<()> {
        if self.cancel.load(Relaxed) {
            self.failure = Some(Failure::Cancelled);
            anyhow::bail!("cancelled");
        }
        for nal in nals {
            let written = self.nal(nal.decoded_frame_index, &chunk[nal.start..nal.end]);
            self.checked(written)?;
        }
        let placed = presented(parser, &mut self.seen).and_then(|placed| self.pass.placed(placed));
        self.checked(placed)?;
        self.progress.at(self.reading.bytes.load(Relaxed));

        Ok(())
    }

    fn finalize(&mut self, parser: &HevcParser) -> anyhow::Result<()> {
        let ended = match self.unit {
            Some(_) => self.pass.end_unit(),
            None => Ok(()),
        };
        self.checked(ended)?;
        let placed = presented(parser, &mut self.seen).and_then(|placed| self.pass.placed(placed));

        self.checked(placed)
    }
}

impl<W: UnitWriter> Driver<'_, W> {
    /// Hands `data` to the pass, first beginning its access unit `decoded`
    /// when that is a new one.
    fn nal(&mut self, decoded: u64, data: Nal) -> Result<(), Failure> {
        if self.unit != Some(decoded) {
            if self.unit.is_some() {
                self.pass.end_unit()?;
            }

            self.pass.begin_unit(decoded)?;
            self.unit = Some(decoded);
        }

        self.pass.nal(data)
    }

    /// Keeps a failure of the pass for `stream`, and stops the parser on it
    fn checked(&mut self, result: Result<(), Failure>) -> anyhow::Result<()> {
        if let Err(failure) = result {
            self.failure = Some(failure);
            anyhow::bail!("failed");
        }

        Ok(())
    }
}

/// Where a walk over a bare stream found the stream to end
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamEnd {
    /// Behind a unit that the walk gave, as far as the walk can tell
    BehindAUnit,
    /// Inside a unit, which the walk left out
    InsideAUnit,
}

/// A walk over a bare stream with hevc_parser's parser, which gives
/// `processor` the units of each read. With `parse_nals` off the parser
/// only splits at the start codes. With it on it also numbers the frames
/// in display order, and keeps a record of every NAL unit to do so.
///
/// The stream's last unit is left out where the stream ends inside it
/// (`last_unit`).
///
/// A panic in the walk is a stream failure. The parser reads the first
/// byte of a NAL unit that has none
pub(super) fn split(
    reader: &mut dyn Read,
    processor: &mut dyn IoProcessor,
    parse_nals: bool,
) -> Result<StreamEnd, Failure> {
    let walked = std::panic::catch_unwind(AssertUnwindSafe(|| walk(reader, processor, parse_nals)));

    walked.unwrap_or_else(|_| {
        Err(Failure::Stream(
            "the stream could not be split into NAL units".to_owned(),
        ))
    })
}

/// The walk of `split`. A read shorter than `CHUNK` is the stream's last.
/// The last unit of any other read may go on in the next read, and waits
/// for it
fn walk(
    reader: &mut dyn Read,
    processor: &mut dyn IoProcessor,
    parse_nals: bool,
) -> Result<StreamEnd, Failure> {
    let failed = |error: anyhow::Error| Failure::Stream(error.to_string());
    let mut parser = HevcParser::default();
    let mut read = vec![0; CHUNK];
    // the bytes read whose units are not yet given
    let mut held = Vec::with_capacity(CHUNK);
    let mut starts = Vec::new();
    let mut end = StreamEnd::BehindAUnit;
    loop {
        let count = reader.read(&mut read)?;
        let ends = count < read.len();
        held.extend_from_slice(&read[..count]);
        parser.get_offsets(&held, &mut starts);
        let Some(last) = starts.pop() else {
            if ends {
                break;
            }
            continue;
        };

        let whole = parser.split_nals(&held, &starts, last, parse_nals);
        let mut nals = whole.map_err(failed)?;
        if ends {
            match last_unit(&mut parser, &held, last, parse_nals) {
                LastUnit::Read(nal) => nals.push(nal),
                LastUnit::Empty => {}
                LastUnit::Cut => end = StreamEnd::InsideAUnit,
            }
        }
        let given = processor.process_nals(&parser, &nals, &held);
        given.map_err(failed)?;
        if ends {
            break;
        }

        held.drain(..last);
    }
    parser.finish();
    processor.finalize(&parser).map_err(failed)?;

    Ok(end)
}

/// What the walk makes of the stream's last unit
enum LastUnit {
    Read(NALUnit),
    /// The unit holds no byte but zero bytes, which belong to no unit
    Empty,
    /// The stream ends inside the unit
    Cut,
}

/// The stream's last unit, which lies behind the start code at `start` of
/// `held`. The stream ends inside a unit that is shorter than its header,
/// inside an RPU that does not read, and inside a unit that the parser
/// cannot read
fn last_unit(parser: &mut HevcParser, held: &[u8], start: usize, parse_nals: bool) -> LastUnit {
    let unit = held.get(start + START_CODE_BYTES..).unwrap_or_default();
    if unit.iter().all(|&byte| byte == 0) {
        return LastUnit::Empty;
    }
    if unit.len() < HEADER_BYTES || is_unread_rpu(unit) {
        return LastUnit::Cut;
    }

    let read = parser.split_nals(held, &[start], start, parse_nals);
    match read.ok().and_then(|mut nals| nals.pop()) {
        Some(nal) => LastUnit::Read(nal),
        None => LastUnit::Cut,
    }
}

/// One pass over the bare stream `input`. The parser numbers the frames
/// only when the pass needs their display order, since it keeps a record
/// of every NAL unit to do so
pub(crate) fn stream<W: UnitWriter>(
    input: &Path,
    pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Summary, W), Failure> {
    let file = File::open(input)?;
    let len = file.metadata()?.len();
    let mut reader = Counted::new(BufReader::with_capacity(CHUNK, file));
    let reading = Arc::clone(&reader.reading);
    let parse_nals = pass.needs_display_order();
    let mut driver = Driver {
        input: input.to_owned(),
        pass,
        unit: None,
        reading: Arc::clone(&reading),
        progress: Progress::new(len, progress),
        cancel,
        failure: None,
        seen: 0,
    };
    let end = split(&mut reader, &mut driver, parse_nals);
    if let Some(failure) = driver.failure {
        return Err(failure);
    }
    let end = end?;
    let read = reading.bytes.load(Relaxed);
    if read != len {
        return Err(Failure::Stream(format!(
            "the stream ended after {read} of {len} bytes"
        )));
    }
    driver.progress.at(len);

    let (mut summary, out) = driver.pass.finish()?;
    if end == StreamEnd::InsideAUnit {
        summary.read_warnings.push(ENDS_INSIDE_A_UNIT.to_owned());
    }

    Ok((summary, out))
}

#[cfg(test)]
mod tests {
    use super::super::Stream;
    use super::super::extract::Repeated;
    use super::super::writer::AnnexBWriter;
    use super::*;
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{annex_b, nals, rpu_nal};

    // hand-made NALs: the header bytes name the type, the rest is filler
    const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10, 0x20];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
    const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];

    #[test]
    fn an_empty_nal_unit_inside_the_stream_is_a_stream_failure_and_no_panic() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        let run = |written: Stream| {
            std::fs::write(&input, written).unwrap();
            stream(
                &input,
                Pass::new(AnnexBWriter(Vec::new()), None, None),
                &mut |_| {},
                &AtomicBool::new(false),
            )
        };

        // two start codes in a row
        let doubled = run(&annex_b(&[IDR, &[], TRAIL]));
        assert!(
            matches!(doubled, Err(Failure::Stream(_))),
            "got: {doubled:?}"
        );
        assert!(run(&annex_b(&[IDR, TRAIL])).is_ok());
        // a start code at the very end starts no unit
        assert!(run(&annex_b(&[IDR, TRAIL, &[]])).is_ok());
    }

    /// The stream's last unit is left out, with a warning, where the stream
    /// ends inside it: an RPU that does not read, and a unit shorter than
    /// its header. An RPU ends with a checksum, so one that is cut does not
    /// read
    #[test]
    fn a_unit_that_the_streams_end_cuts_is_left_out_with_a_warning() {
        let rpu = rpu_nal("transformers");
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        // the units written, the RPUs counted, and what the read met
        let ended_by = |last: Nal| {
            std::fs::write(&input, annex_b(&[IDR, &rpu, TRAIL, last])).unwrap();
            let mut out = Vec::new();
            let pass = Pass::new(AnnexBWriter(&mut out), None, None);
            let (summary, _) = stream(&input, pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();

            (nals(&out).len(), summary.rpus, summary.read_warnings)
        };
        let cut = vec!["the stream ends inside a unit. The unit is left out".to_owned()];

        assert_eq!(ended_by(&rpu), (4, 2, Vec::new()));
        // an RPU without its last bytes, and one of its header alone
        assert_eq!(ended_by(&rpu[..rpu.len() - 5]), (3, 1, cut.clone()));
        assert_eq!(ended_by(&rpu[..2]), (3, 1, cut.clone()));
        // half of a unit's header
        assert_eq!(ended_by(&[0x02]), (3, 1, cut));
    }

    #[test]
    fn a_bare_stream_file_is_read_whole_with_its_progress() {
        let rpu = rpu_nal("transformers");
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        let mut bytes = Vec::new();
        for _ in 0..2000 {
            bytes.extend(annex_b(&[IDR, &rpu, EL, TRAIL, &rpu, EL]));
        }
        std::fs::write(&input, &bytes).unwrap();

        let mut seen = Vec::new();
        let mut out = Vec::new();
        let writer = AnnexBWriter(&mut out);
        let profile_81 = DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        };
        let pass = Pass::new(writer, Some(&profile_81), None);
        let (summary, _) =
            stream(&input, pass, &mut |p| seen.push(p), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            summary,
            Summary {
                rpus: 4000,
                duplicates: 0,
                unread_seis: 0,
                repeated: Repeated::default(),
                grown_under_decoder_model: 0,
                read_warnings: Vec::new(),
            }
        );
        assert_eq!(nals(&out).len(), 8000, "the layer is gone");
        assert!(seen.len() > 2, "more than one chunk: {seen:?}");
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "climbing: {seen:?}");
        assert_eq!(seen.last(), Some(&1.0));

        // a cancel is read on the first chunk
        let mut out = Vec::new();
        let pass = Pass::new(AnnexBWriter(&mut out), None, None);
        let cancelled = stream(&input, pass, &mut |_| {}, &AtomicBool::new(true));
        assert!(matches!(cancelled, Err(Failure::Cancelled)));
        assert!(out.is_empty());

        let missing = stream(
            &dir.path().join("none.hevc"),
            Pass::new(AnnexBWriter(Vec::new()), None, None),
            &mut |_| {},
            &AtomicBool::new(false),
        );
        assert!(matches!(missing, Err(Failure::Io(_))));
    }
}
