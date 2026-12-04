use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};

use muxkit::{Frame, FrameBuf};

use super::t35::Av1RpuSize;
use super::{Failure, Nal, TemporalUnit};

/// The four-byte start code every NAL unit of a bare stream goes out with
pub(crate) const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Where a pass writes the units it keeps. An HEVC access unit goes out NAL
/// unit by NAL unit, between its begin and its end. An AV1 temporal unit
/// goes out whole. Each unit is written exactly once, in decode order
pub(crate) trait UnitWriter {
    fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure>;
    fn nal(&mut self, data: Nal) -> Result<(), Failure>;
    /// The unit begun last is complete
    fn end_unit(&mut self) -> Result<(), Failure>;
    /// The AV1 temporal unit `unit`, whose decode number is `decoded`
    fn temporal_unit(&mut self, decoded: u64, unit: TemporalUnit) -> Result<(), Failure>;
    /// The time of the AV1 temporal unit the pass writes next. A driver
    /// tells it before it hands the unit to the pass, which writes the unit
    /// at once. A writer that keeps no times ignores it
    fn time_next_unit(&mut self, _time: UnitTime) {}
    /// Whether the input marks the AV1 temporal unit the pass writes next
    /// as a keyframe. A driver tells it as it tells the unit's time. A
    /// writer that marks no keyframes ignores it
    fn key_next_unit(&mut self, _keyframe: bool) {}
    /// How long an RPU the pass writes into an AV1 unit may be. The units
    /// of a stream that a decoder reads take `Decodable`
    fn av1_rpu_size(&self) -> Av1RpuSize {
        Av1RpuSize::Decodable
    }
}

/// When an AV1 temporal unit is shown, as its input stores it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitTime {
    /// A Matroska block's time, in nanoseconds
    MatroskaNanos(u64),
    /// An IVF frame's time, in steps of the rate its file header names
    IvfSteps(u64),
}

/// A bare stream: each NAL unit behind a four-byte start code
#[derive(Debug)]
pub(crate) struct AnnexBWriter<W: Write>(pub(crate) W);

impl<W: Write> AnnexBWriter<W> {
    /// The stream, flushed
    pub(crate) fn finish(mut self) -> io::Result<W> {
        self.0.flush()?;
        Ok(self.0)
    }
}

impl<W: Write> UnitWriter for AnnexBWriter<W> {
    fn begin_unit(&mut self, _decoded: u64) -> Result<(), Failure> {
        Ok(())
    }

    fn nal(&mut self, data: Nal) -> Result<(), Failure> {
        self.0.write_all(&START_CODE)?;
        self.0.write_all(data)?;
        Ok(())
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        Ok(())
    }

    fn temporal_unit(&mut self, _decoded: u64, _unit: TemporalUnit) -> Result<(), Failure> {
        Err(Failure::Stream(
            "a bare HEVC stream holds no AV1 temporal unit".to_owned(),
        ))
    }
}

/// The writer of a pass that writes no stream, only metadata files. It
/// takes the units of either codec, and keeps none
#[derive(Debug)]
pub(crate) struct UnitSink;

impl UnitWriter for UnitSink {
    fn begin_unit(&mut self, _decoded: u64) -> Result<(), Failure> {
        Ok(())
    }

    fn nal(&mut self, _data: Nal) -> Result<(), Failure> {
        Ok(())
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        Ok(())
    }

    fn temporal_unit(&mut self, _decoded: u64, _unit: TemporalUnit) -> Result<(), Failure> {
        Ok(())
    }

    // no decoder reads a unit the sink drops
    fn av1_rpu_size(&self) -> Av1RpuSize {
        Av1RpuSize::Any
    }
}

/// Frames for a Matroska writer, one per unit, in the track's layout
#[derive(Debug)]
pub(crate) struct FrameWriter {
    layout: FrameLayout,
    /// The decode number the next unit has
    next: u64,
    /// Finished frames by decode number, for the driver to take
    done: VecDeque<(u64, FrameBuf)>,
    /// The frame the driver wrote last and gave back. The next unit's
    /// frame takes its room, so that no pages are mapped anew for it
    spare: Option<FrameBuf>,
}

/// How a unit's frame holds the unit
#[derive(Debug)]
enum FrameLayout {
    /// An HEVC access unit's frame holds each of its NAL units behind its
    /// length
    LengthPrefixedNals {
        /// Bytes in front of every NAL unit, as the track's record says
        length_size: usize,
        /// The unit begun and not ended yet, and its frame so far
        open: Option<(u64, FrameBuf)>,
        /// What each unit's frame is given ahead of the unit, by decode
        /// number
        given: HashMap<u64, GivenFrame>,
    },
    /// An AV1 temporal unit is its own frame
    TemporalUnits,
}

/// What an HEVC access unit's frame is given ahead of the unit
#[derive(Debug)]
enum GivenFrame {
    /// Room for this many bytes, which the frame begins with
    Room(usize),
    /// The source's frame of the unit. It goes out in place of the NAL
    /// units the pass writes of the unit
    Source(FrameBuf),
}

impl FrameWriter {
    /// The frames of an HEVC track whose record puts `length_size` bytes in
    /// front of every NAL unit
    pub(crate) fn of_access_units(length_size: usize) -> FrameWriter {
        FrameWriter::laid_out(FrameLayout::LengthPrefixedNals {
            length_size,
            open: None,
            given: HashMap::new(),
        })
    }

    /// The frames of an AV1 track
    pub(crate) fn of_temporal_units() -> FrameWriter {
        FrameWriter::laid_out(FrameLayout::TemporalUnits)
    }

    fn laid_out(layout: FrameLayout) -> FrameWriter {
        FrameWriter {
            layout,
            next: 0,
            done: VecDeque::new(),
            spare: None,
        }
    }

    /// Takes back `frame`, a frame the driver has written
    pub(crate) fn give_back(&mut self, frame: FrameBuf) {
        self.spare = Some(frame);
    }

    /// Gives unit `decoded`'s frame room for `len` bytes when the unit
    /// begins. An AV1 unit is its own frame, so it takes no room
    pub(crate) fn reserve_frame(&mut self, decoded: u64, len: usize) {
        if let FrameLayout::LengthPrefixedNals { given, .. } = &mut self.layout {
            given.insert(decoded, GivenFrame::Room(len));
        }
    }

    /// Writes `frame`, the source's frame of unit `decoded`, as the unit's
    /// frame, whatever NAL units the pass writes of the unit. An AV1 unit
    /// is written as the pass gives it
    pub(crate) fn write_as_source(&mut self, decoded: u64, frame: Frame) {
        if let FrameLayout::LengthPrefixedNals { given, .. } = &mut self.layout {
            given.insert(decoded, GivenFrame::Source(frame.to_vec()));
        }
    }

    /// The frames ended since the last call, in decode order
    pub(crate) fn take(&mut self) -> impl Iterator<Item = (u64, FrameBuf)> + '_ {
        self.done.drain(..)
    }
}

/// Fails unless `decoded` is `next`, the number of the unit that comes next
fn require_next(decoded: u64, next: u64) -> Result<(), Failure> {
    if decoded != next {
        return Err(Failure::Stream(format!(
            "unit {decoded} began where unit {next} was next"
        )));
    }

    Ok(())
}

impl UnitWriter for FrameWriter {
    fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure> {
        let FrameLayout::LengthPrefixedNals { open, given, .. } = &mut self.layout else {
            return Err(Failure::Stream(format!(
                "access unit {decoded} came to the frames of an AV1 track"
            )));
        };
        if let Some((open, _)) = open {
            return Err(Failure::Stream(format!(
                "unit {decoded} began before unit {open} ended"
            )));
        }

        require_next(decoded, self.next)?;
        let room = match given.remove(&decoded) {
            Some(GivenFrame::Room(room)) => room,
            // the source's frame goes out once the unit ends
            Some(source) => {
                given.insert(decoded, source);
                0
            }
            None => 0,
        };
        let mut frame = self.spare.take().unwrap_or_default();
        frame.clear();
        frame.reserve(room);
        *open = Some((decoded, frame));
        self.next += 1;
        Ok(())
    }

    fn nal(&mut self, data: Nal) -> Result<(), Failure> {
        let FrameLayout::LengthPrefixedNals {
            length_size,
            open: Some((decoded, frame)),
            ..
        } = &mut self.layout
        else {
            return Err(Failure::Stream(
                "a NAL unit came outside an access unit".to_owned(),
            ));
        };
        let length_size = *length_size;
        let length = data.len() as u64;
        if length >> (8 * length_size) != 0 {
            return Err(Failure::Stream(format!(
                "a NAL unit of access unit {decoded} takes {length} bytes, too many for a \
                 {length_size}-byte length"
            )));
        }

        frame.extend_from_slice(&length.to_be_bytes()[8 - length_size..]);
        frame.extend_from_slice(data);
        Ok(())
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        let (opened, given) = match &mut self.layout {
            FrameLayout::LengthPrefixedNals { open, given, .. } => (open.take(), Some(given)),
            FrameLayout::TemporalUnits => (None, None),
        };
        let Some((decoded, frame)) = opened else {
            return Err(Failure::Stream(
                "an access unit ended before it began".to_owned(),
            ));
        };
        // the frame of the pass's units goes nowhere, so the next unit's
        // frame takes its room
        let source = given.and_then(|given| given.remove(&decoded));
        if let Some(GivenFrame::Source(source)) = source {
            self.spare.get_or_insert(frame);
            self.done.push_back((decoded, source));
            return Ok(());
        }

        if frame.is_empty() {
            return Err(Failure::Stream(format!(
                "access unit {decoded} has no NAL unit left"
            )));
        }

        self.done.push_back((decoded, frame));
        Ok(())
    }

    fn temporal_unit(&mut self, decoded: u64, unit: TemporalUnit) -> Result<(), Failure> {
        if let FrameLayout::LengthPrefixedNals { .. } = self.layout {
            return Err(Failure::Stream(format!(
                "AV1 temporal unit {decoded} came to the frames of an HEVC track"
            )));
        }

        require_next(decoded, self.next)?;
        self.next += 1;
        self.done.push_back((decoded, unit.to_vec()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use super::super::convert::Pass;
    use super::super::inject::Injection;
    use super::super::matroska::{matroska, units};
    use super::super::{StreamBuf, delimiter, shown, unit};
    use super::*;
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{Unit, annex_b, matroska_hevc_timed, rpu_nal};

    const AUD: Nal = &[0x46, 0x01, 0x50];
    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];
    const EL: Nal = &[0x7E, 0x01, 0xAA];

    fn refused(result: Result<(), Failure>, reason: &str) -> bool {
        matches!(result, Err(Failure::Stream(r)) if r.contains(reason))
    }

    #[test]
    fn a_frame_holds_each_nal_unit_behind_its_length() {
        let mut writer = FrameWriter::of_access_units(2);
        for (decoded, nals) in [(0, [AUD, IDR]), (1, [AUD, TRAIL])] {
            writer.begin_unit(decoded).unwrap();
            for nal in nals {
                writer.nal(nal).unwrap();
            }
            writer.end_unit().unwrap();
        }

        let frames: Vec<_> = writer.take().collect();
        let framed = |nals: [Nal; 2]| [&[0, 3], nals[0], &[0, 3], nals[1]].concat();
        assert_eq!(frames, [(0, framed([AUD, IDR])), (1, framed([AUD, TRAIL]))]);
        assert_eq!(writer.take().count(), 0, "each frame is taken once");
    }

    #[test]
    fn a_unit_out_of_sequence_or_empty_fails() {
        let mut writer = FrameWriter::of_access_units(1);
        assert!(refused(
            writer.begin_unit(1),
            "unit 1 began where unit 0 was next"
        ));
        assert!(refused(writer.nal(IDR), "outside an access unit"));
        assert!(refused(writer.end_unit(), "ended before it began"));

        writer.begin_unit(0).unwrap();
        assert!(refused(
            writer.begin_unit(1),
            "unit 1 began before unit 0 ended"
        ));
        assert!(refused(
            writer.nal(&[0; 256]),
            "takes 256 bytes, too many for a 1-byte length"
        ));
        assert!(refused(writer.end_unit(), "unit 0 has no NAL unit left"));
    }

    #[test]
    fn an_av1_tracks_frames_are_its_temporal_units_in_decode_order() {
        let units = [unit(&[delimiter(), shown()]), unit(&[shown()])];
        let mut writer = FrameWriter::of_temporal_units();
        for (decoded, unit) in (0..).zip(&units) {
            writer.temporal_unit(decoded, unit).unwrap();
        }

        let frames: Vec<_> = writer.take().collect();
        assert_eq!(frames, [(0, units[0].clone()), (1, units[1].clone())]);
        // a unit out of sequence fails, and so does an access unit
        assert!(writer.temporal_unit(3, &units[0]).is_err());
        assert!(writer.begin_unit(2).is_err());
        // the frames of an HEVC track take no temporal unit
        let mut hevc = FrameWriter::of_access_units(4);
        assert!(hevc.temporal_unit(0, &units[0]).is_err());
    }

    /// The frames of a pass at 8.1 over the Matroska file `input`, with the
    /// RPU file `rpus`, and the stream the same pass writes bare
    fn written(input: &Path, rpus: Option<&Path>) -> (Vec<(u64, FrameBuf)>, StreamBuf) {
        fn pass<W: UnitWriter>(out: W, rpus: Option<&Path>) -> Pass<W> {
            let profile_81 = DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            };
            let injection = Injection::read(rpus, None).unwrap();
            Pass::new(out, Some(&profile_81), None).injecting(injection)
        }
        let cancel = AtomicBool::new(false);
        let frames = pass(FrameWriter::of_access_units(4), rpus);
        let (_, mut frames) = matroska(input, None, frames, &mut |_| {}, &cancel).unwrap();
        let bare = pass(AnnexBWriter(Vec::new()), rpus);
        let (_, bare) = matroska(input, None, bare, &mut |_| {}, &cancel).unwrap();

        (frames.take().collect(), bare.0)
    }

    #[test]
    fn a_pass_writes_one_frame_per_unit_with_or_without_an_rpu_file() {
        let dir = tempfile::tempdir().unwrap();
        let fel = rpu_nal("transformers");
        let p8 = rpu_nal("pianist");
        let input = dir.path().join("in.mkv");
        // shown as 0, 2, 1, 3
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, IDR, &fel, EL]),
            (80, &[AUD, TRAIL, &fel, EL]),
            (40, &[AUD, TRAIL, &fel, EL]),
            (120, &[AUD, IDR, &fel, EL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let rpus = dir.path().join("in.bin");
        std::fs::write(&rpus, annex_b(&[&p8[2..], &p8[2..], &fel[2..], &p8[2..]])).unwrap();

        // with the file, the last units go out only once the pass finishes
        for rpus in [None, Some(rpus.as_path())] {
            let (frames, bare) = written(&input, rpus);
            let decoded: Vec<u64> = frames.iter().map(|(decoded, _)| *decoded).collect();
            assert_eq!(decoded, [0, 1, 2, 3], "{rpus:?}");
            let unframed: StreamBuf = (frames.iter())
                .flat_map(|(_, frame)| annex_b(&units(frame, 4)))
                .collect();
            assert_eq!(unframed, bare, "{rpus:?}: the NAL units of the bare stream");
        }
    }
}
