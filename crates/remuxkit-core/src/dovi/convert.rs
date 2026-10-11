use std::fs::File;
use std::io::{self, BufReader, Read};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use hevc_parser::HevcParser;
use hevc_parser::hevc::{NAL_SEI_PREFIX, NAL_UNSPEC62, NAL_UNSPEC63, NALUnit};
use hevc_parser::io::processor::{HevcProcessor, HevcProcessorOpts};
use hevc_parser::io::{IoFormat, IoProcessor};

use super::display_order::{Placed, presented};
use super::extract::{Extracts, Repeated};
use super::inject::Injection;
use super::rpu::{Edits, PictureChange};
use super::sei::{self, Sei};
use super::writer::NalWriter;
use super::{CHUNK, Failure, Nal, Progress};
use crate::spec::{DolbyVision, DvTarget, Hdr10Plus};

/// One pass over the NAL units of a stream, writing what the intents
/// make of each
pub(crate) struct Pass<W: NalWriter> {
    out: W,
    /// The RPU edits. `None` copies the RPU as it is
    edits: Option<Edits>,
    /// The track's RPUs are dropped. Either because DV is removed, or
    /// because a new set of RPUs is written instead.
    drop_rpu: bool,
    keep_el: bool,
    drop_hdr10plus: bool,
    /// An RPU went out since the last slice. A second one is the
    /// duplicate dovi_tool drops
    rpu_pending: bool,
    rpus: u64,
    duplicates: u64,
    /// SEI prefix NALs the drop could not read, kept as they were
    unread_seis: u64,
    /// The metadata kept for files, when the conversion writes any
    extracts: Option<Extracts>,
    /// The metadata files written in place of the track's
    injection: Option<Injection>,
    /// The decode number of the access unit the NAL units belong to
    decoded: u64,
}

/// What the pass counted
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) rpus: u64,
    pub(crate) duplicates: u64,
    pub(crate) unread_seis: u64,
    /// The frames of the metadata files that repeat the frame before them
    pub(crate) repeated: Repeated,
}

impl<W: NalWriter> Pass<W> {
    pub(crate) fn new(
        out: W,
        dolby_vision: Option<&DolbyVision>,
        hdr10plus: Option<&Hdr10Plus>,
    ) -> Pass<W> {
        Pass {
            out,
            edits: dolby_vision.and_then(Edits::of),
            drop_rpu: dolby_vision.is_some_and(|dv| dv.target == DvTarget::Removed),
            keep_el: dolby_vision
                .is_none_or(|dv| matches!(dv.target, DvTarget::Keep | DvTarget::Mel)),
            drop_hdr10plus: hdr10plus == Some(&Hdr10Plus::Drop),
            rpu_pending: false,
            rpus: 0,
            duplicates: 0,
            unread_seis: 0,
            extracts: None,
            injection: None,
            decoded: 0,
        }
    }

    /// The pass with the metadata files it keeps
    pub(crate) fn extracting(mut self, extracts: Option<Extracts>) -> Pass<W> {
        self.extracts = extracts;
        self
    }

    /// The pass with the metadata files it writes. An RPU file drops the
    /// track's own RPUs and enhancement layer. An HDR10+ file drops the
    /// track's own HDR10+ messages
    pub(crate) fn injecting(mut self, injection: Option<Injection>) -> Pass<W> {
        if let Some(injection) = &injection {
            if injection.writes_rpus() {
                self.drop_rpu = true;
                self.keep_el = false;
            }

            if injection.writes_hdr10plus() {
                self.drop_hdr10plus = true;
            }
        }

        self.injection = injection;
        self
    }

    /// The pass with the L5 offsets of the RPUs it writes moved into the
    /// picture an encode makes. `picture` says what the encode does to the
    /// picture
    pub(crate) fn moving_active_area(mut self, picture: PictureChange) -> Pass<W> {
        self.edits = Edits::moving_active_area(self.edits, picture);
        self
    }

    /// The pass with the mapping of every RPU it writes removed when
    /// `baked`. A baked picture is already mapped
    pub(crate) fn removing_every_mapping_if(mut self, baked: bool) -> Pass<W> {
        if baked {
            self.edits = Some(Edits::removing_every_mapping(self.edits));
        }

        self
    }

    /// The writer, for a driver that takes what was written as the pass goes
    pub(crate) fn writer(&mut self) -> &mut W {
        &mut self.out
    }

    /// Whether the pass needs each access unit's display number. It does to
    /// keep metadata for files and to write metadata files. Its driver then
    /// tells it each access unit and where the unit is shown
    pub(crate) fn needs_display_order(&self) -> bool {
        self.extracts.is_some() || self.injection.is_some()
    }

    /// Starts access unit `decoded`: the NAL units that follow belong to it.
    /// While metadata files are written, the unit waits for its metadata and
    /// goes to the writer once that is known
    pub(crate) fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure> {
        self.decoded = decoded;
        match self.injection {
            Some(_) => Ok(()),
            None => self.out.begin_unit(decoded),
        }
    }

    /// The access unit begun last has all its NAL units
    pub(crate) fn end_unit(&mut self) -> Result<(), Failure> {
        match self.injection {
            Some(_) => Ok(()),
            None => self.out.end_unit(),
        }
    }

    /// Where access units are shown, as the driver learns it. The units
    /// whose metadata from the files is now known go out
    pub(crate) fn placed(&mut self, placed: Vec<Placed>) -> Result<(), Failure> {
        if let Some(injection) = &mut self.injection {
            injection.placed(&placed)?;
        }
        if let Some(extracts) = &mut self.extracts {
            extracts.placed(placed);
        }

        self.release()
    }

    /// One NAL unit without its start code
    pub(crate) fn nal(&mut self, data: Nal) -> Result<(), Failure> {
        let Some(&first) = data.first() else {
            return Ok(());
        };
        match first >> 1 {
            NAL_UNSPEC63 if !self.keep_el => return Ok(()),
            NAL_UNSPEC62 => {
                self.rpus += 1;
                if self.drop_rpu {
                    return Ok(());
                }
                if self.rpu_pending {
                    self.duplicates += 1;
                    return Ok(());
                }
                self.rpu_pending = true;
                let rewritten = self
                    .edits
                    .as_ref()
                    .map(|edits| edits.rewrite(data))
                    .transpose()
                    .map_err(Failure::Stream)?;
                let written = rewritten.as_deref().unwrap_or(data);
                if let Some(extracts) = &mut self.extracts {
                    extracts.rpu(self.decoded, written);
                }

                return self.write(written);
            }
            NAL_SEI_PREFIX if self.drop_hdr10plus => match sei::without_hdr10plus(data) {
                Sei::Kept => {}
                Sei::Unread => self.unread_seis += 1,
                Sei::Dropped => return Ok(()),
                Sei::Trimmed(trimmed) => return self.write(&trimmed),
            },
            NAL_SEI_PREFIX => {
                if let Some(extracts) = &mut self.extracts {
                    extracts.sei(self.decoded, data)?;
                }
            }
            kind if NALUnit::is_type_slice(kind) => self.rpu_pending = false,
            _ => {}
        }

        self.write(data)
    }

    /// Writes a NAL unit out. While metadata files are written, the NAL
    /// unit goes to its access unit, which waits for its metadata
    fn write(&mut self, data: Nal) -> Result<(), Failure> {
        if let Some(injection) = &mut self.injection {
            return injection.nal(self.decoded, data);
        }

        self.out.nal(data)
    }

    /// Writes the access units whose metadata from the files is known. The
    /// HDR10+ SEI goes before the unit's first slice, as hdr10plus_tool
    /// places it. The RPU goes after its last NAL unit, as dovi_tool places
    /// it
    fn release(&mut self) -> Result<(), Failure> {
        let Some(injection) = &mut self.injection else {
            return Ok(());
        };
        while let Some(ready) = injection.ready()? {
            let rewritten = match (&self.edits, &ready.rpu) {
                (Some(edits), Some(rpu)) => Some(edits.rewrite(rpu).map_err(|e| {
                    Failure::Stream(format!("RPU {} of the RPU file: {e}", ready.display))
                })?),
                _ => None,
            };

            let rpu = rewritten.as_deref().or(ready.rpu.as_deref());
            let (head, tail) = ready.nals.split_at(ready.slice);
            self.out.begin_unit(ready.decoded)?;
            for nal in head {
                self.out.nal(nal)?;
            }

            if let Some(sei) = &ready.hdr10plus {
                if let Some(extracts) = &mut self.extracts {
                    extracts.sei(ready.decoded, sei)?;
                }

                self.out.nal(sei)?;
            }

            for nal in tail {
                self.out.nal(nal)?;
            }

            if let Some(rpu) = rpu {
                if let Some(extracts) = &mut self.extracts {
                    extracts.rpu(ready.decoded, rpu);
                }

                self.out.nal(rpu)?;
            }

            self.out.end_unit()?;
        }

        Ok(())
    }

    /// Writes the access units still waiting, then the metadata files. Returns
    /// the Writer so it isn't dropped before all data is written.
    pub(crate) fn finish(mut self) -> Result<(Summary, W), Failure> {
        if let Some(injection) = &mut self.injection {
            for (decoded, nals) in injection.finish()? {
                self.out.begin_unit(decoded)?;
                for nal in &nals {
                    self.out.nal(nal)?;
                }

                self.out.end_unit()?;
            }
        }
        let repeated = match &self.extracts {
            Some(extracts) => extracts.write()?,
            None => Repeated::default(),
        };

        let summary = Summary {
            rpus: self.rpus,
            duplicates: self.duplicates,
            unread_seis: self.unread_seis,
            repeated,
        };
        Ok((summary, self.out))
    }
}

/// What the reader saw, shared with the driver that reports it
#[derive(Default)]
struct Reading {
    bytes: AtomicU64,
    error: Mutex<Option<io::Error>>,
}

/// A reader that fills the buffer it is given. hevc_parser takes a short
/// read for the end of the stream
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
                Err(e) => {
                    *self.reading.error.lock().unwrap() =
                        Some(io::Error::new(e.kind(), e.to_string()));
                    return Err(e);
                }
            }
        }
        self.reading.bytes.fetch_add(filled as u64, Relaxed);
        Ok(filled)
    }
}

/// The pass as hevc_parser's callback over a bare stream
struct Driver<'a, W: NalWriter> {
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

impl<W: NalWriter> IoProcessor for Driver<'_, W> {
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

impl<W: NalWriter> Driver<'_, W> {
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

/// hevc_parser's walk over a bare stream. With `parse_nals` off it only
/// splits at the start codes. With it on it also numbers the frames in
/// display order, and keeps a record of every NAL unit to do so.
///
/// A panic in the walk is a stream failure. It reads the first byte of a
/// NAL unit that has none
pub(super) fn split(
    reader: &mut dyn Read,
    processor: &mut dyn IoProcessor,
    parse_nals: bool,
) -> Result<(), Failure> {
    let opts = HevcProcessorOpts {
        buffer_frame: false,
        parse_nals,
        limit: None,
        container_opts: None,
    };
    let mut hevc = HevcProcessor::new(IoFormat::Raw, opts, CHUNK);
    match std::panic::catch_unwind(AssertUnwindSafe(|| hevc.process_io(reader, processor))) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(Failure::Stream(error.to_string())),
        Err(_) => Err(Failure::Stream(
            "the stream could not be split into NAL units".to_owned(),
        )),
    }
}

/// One pass over the bare stream `input`. The parser numbers the frames
/// only when the pass needs their display order, since it keeps a record
/// of every NAL unit to do so
pub(crate) fn stream<W: NalWriter>(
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
    let result = split(&mut reader, &mut driver, parse_nals);
    if let Some(failure) = driver.failure {
        return Err(failure);
    }
    result?;
    if let Some(error) = reading.error.lock().unwrap().take() {
        return Err(Failure::Io(error));
    }
    let read = reading.bytes.load(Relaxed);
    if read != len {
        return Err(Failure::Stream(format!(
            "the stream ended after {read} of {len} bytes"
        )));
    }
    driver.progress.at(len);

    driver.pass.finish()
}

#[cfg(test)]
mod tests {
    use super::super::writer::{AnnexBWriter, START_CODE};
    use super::super::{NalBuf, Stream, StreamBuf};
    use super::*;
    use crate::probe::Enhancement;
    use crate::spec::{ActiveArea, CmVersion};
    use crate::testing::{annex_b, nals, rpu_nal};

    // hand-made NALs: the header bytes name the type, the rest is filler
    const VPS: Nal = &[0x40, 0x01, 0x0C, 0x01];
    const SPS: Nal = &[0x42, 0x01, 0x01, 0x02];
    const PPS: Nal = &[0x44, 0x01, 0xC0];
    const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10, 0x20];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
    const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];
    const SEI_PLAIN: Nal = &[0x4E, 0x01, 0x05, 0x03, 0x01, 0x02, 0x03, 0x80];

    /// The NAL unit type of each NAL unit
    fn kinds(stream: Stream) -> Vec<u8> {
        nals(stream).iter().map(|n| n[0] >> 1).collect()
    }

    fn run(
        stream: Stream,
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
    ) -> (StreamBuf, Summary) {
        let mut out = Vec::new();
        let writer = AnnexBWriter(&mut out);
        let mut pass = Pass::new(writer, dolby_vision.as_ref(), hdr10plus.as_ref());
        for nal in nals(stream) {
            pass.nal(nal).unwrap();
        }
        let (summary, _) = pass.finish().unwrap();
        (out, summary)
    }

    fn target(target: DvTarget) -> Option<DolbyVision> {
        Some(DolbyVision {
            target,
            ..DolbyVision::default()
        })
    }

    #[test]
    fn profile_81_drops_the_enhancement_layer_and_rewrites_the_rpu() {
        let rpu = rpu_nal("transformers");
        let input = annex_b(&[VPS, SPS, PPS, IDR, &rpu, EL, TRAIL, &rpu, EL]);

        let (out, summary) = run(&input, target(DvTarget::Profile81), None);
        assert_eq!(kinds(&out), [32, 33, 34, 19, 62, 1, 62]);
        assert_eq!(
            summary,
            Summary {
                rpus: 2,
                duplicates: 0,
                unread_seis: 0,
                repeated: Repeated::default(),
            }
        );
        let written = super::super::rpu_info(nals(&out)[4]).unwrap();
        assert_eq!((written.profile, written.enhancement), (8, None));
        assert!(out.starts_with(&START_CODE));
        assert_eq!(
            out.windows(4).filter(|w| *w == START_CODE).count(),
            7,
            "every NAL behind a four-byte start code"
        );
    }

    #[test]
    fn each_target_leaves_the_layers_it_says() {
        let rpu = rpu_nal("transformers");
        let input = annex_b(&[IDR, &rpu, EL]);

        let (mel, _) = run(&input, target(DvTarget::Mel), None);
        assert_eq!(kinds(&mel), [19, 62, 63], "MEL keeps the layer");
        let written = super::super::rpu_info(nals(&mel)[1]).unwrap();
        assert_eq!(written.enhancement, Some(Enhancement::Mel));

        let (removed, summary) = run(&input, target(DvTarget::Removed), None);
        assert_eq!(kinds(&removed), [19]);
        assert_eq!(summary.rpus, 1, "the dropped RPUs are still counted");

        let (mapped, _) = run(&input, target(DvTarget::Profile81Mapped), None);
        assert_eq!(kinds(&mapped), [19, 62]);
        assert!(super::super::rpu_info(nals(&mapped)[1]).unwrap().mapped);

        // Keep alone copies the bytes
        let (kept, _) = run(&input, target(DvTarget::Keep), None);
        assert_eq!(kept, input);
        let (untouched, _) = run(&input, None, None);
        assert_eq!(untouched, input);

        // Keep with an edit rewrites the RPU and keeps the layer
        let (cropped, _) = run(
            &input,
            Some(DolbyVision {
                active_area: Some(ActiveArea::Crop),
                cm_version: Some(CmVersion::V29),
                ..DolbyVision::default()
            }),
            None,
        );
        assert_eq!(kinds(&cropped), [19, 62, 63]);
        let written = super::super::rpu_info(nals(&cropped)[1]).unwrap();
        assert_eq!(
            (written.profile, written.active_area),
            (7, Some([0, 0, 0, 0]))
        );
    }

    #[test]
    fn a_second_rpu_before_the_next_slice_is_dropped() {
        let rpu = rpu_nal("transformers");
        let input = annex_b(&[IDR, &rpu, &rpu, TRAIL, &rpu]);

        let (out, summary) = run(&input, target(DvTarget::Profile81), None);
        assert_eq!(kinds(&out), [19, 62, 1, 62]);
        assert_eq!(
            summary,
            Summary {
                rpus: 3,
                duplicates: 1,
                unread_seis: 0,
                repeated: Repeated::default(),
            }
        );
    }

    #[test]
    fn the_hdr10plus_sei_goes_with_the_drop() {
        let hdr10plus: NalBuf = [0x4E, 0x01, 0x04, 0x0A]
            .into_iter()
            .chain([0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01, 1, 2, 3])
            .chain([0x80])
            .collect();
        let input = annex_b(&[SEI_PLAIN, &hdr10plus, IDR]);

        let (out, _) = run(&input, None, Some(Hdr10Plus::Drop));
        assert_eq!(nals(&out), [SEI_PLAIN, IDR]);
        let (kept, _) = run(&input, None, None);
        assert_eq!(kept, input);
    }

    #[test]
    fn an_empty_nal_unit_is_a_stream_failure_and_no_panic() {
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
        // a start code at the very end
        let trailing = run(&annex_b(&[IDR, TRAIL, &[]]));
        assert!(
            matches!(trailing, Err(Failure::Stream(_))),
            "got: {trailing:?}"
        );
        assert!(run(&annex_b(&[IDR, TRAIL])).is_ok());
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
        let pass = Pass::new(writer, target(DvTarget::Profile81).as_ref(), None);
        let (summary, _) =
            stream(&input, pass, &mut |p| seen.push(p), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            summary,
            Summary {
                rpus: 4000,
                duplicates: 0,
                unread_seis: 0,
                repeated: Repeated::default(),
            }
        );
        assert_eq!(kinds(&out).len(), 8000, "the layer is gone");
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
