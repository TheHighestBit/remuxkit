#[cfg(test)]
mod carry_tests;
mod spliced;
#[cfg(test)]
mod spliced_tests;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use hevc_parser::hevc::{NAL_SEI_PREFIX, NAL_UNSPEC62, NALUnit};

use super::convert::{Pass, Summary};
use super::display_order::{Placed, Timestamps, display_numbers, is_irap};
use super::extract::{Extracts, Repeated};
use super::inject::Injection;
use super::matroska::{Source, with_parameter_sets};
use super::rpu::PictureChange;
use super::writer::{AnnexBWriter, NalWriter};
use super::{
    CHUNK, Failure, Nal, NalBuf, Progress, Unit, plural, require_rpus, sei, summary_warnings,
};
use crate::backends::ffmpeg::leading_frames_warning;
use crate::spec::{DolbyVision, Hdr10Plus};

pub(crate) use spliced::SplicedCarry;

/// What the pass carries across the encode of one track. ffmpeg encodes
/// the picture and drops the RPUs and the HDR10+ metadata. The pass reads
/// them out of the source frames and writes them into the encoded frames
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Carry {
    /// The Matroska file the source frames are in
    pub(crate) source: PathBuf,
    /// The source track's number there
    pub(crate) track: u64,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The nanoseconds one frame of the source track lasts. `None` when
    /// the track declares no frame rate
    pub(crate) frame_duration: Option<u64>,
    /// The scratch file ffmpeg wrote, and the encoded track's number
    /// there. `None` in the copy, which hands the frames over
    pub(crate) encoded: Option<(PathBuf, u64)>,
    /// When the source file starts, in nanoseconds, for a carry that reads
    /// a scratch file. 0 in the copy, whose feed keeps the source's times
    pub(crate) file_start: u64,
    /// The bare stream written. `None` in the copy
    pub(crate) output: Option<PathBuf>,
    /// The file of the written frames' times, for mkvmerge. `None` in the
    /// copy, and when mkvmerge does not read the bare stream
    pub(crate) timestamps: Option<PathBuf>,
    /// How the RPUs are converted on the way. `None` writes them as they
    /// are
    pub(crate) dolby_vision: Option<DolbyVision>,
    pub(crate) hdr10plus: Option<Hdr10Plus>,
    /// Whether the carry only adds metadata the source track lacks: RPUs
    /// to a track without them, or HDR10+ to one without it
    pub(crate) injects: bool,
    /// The RPU file written in place of the track's RPUs
    pub(crate) rpu_in: Option<PathBuf>,
    /// The HDR10+ JSON written in place of the track's metadata
    pub(crate) hdr10plus_in: Option<PathBuf>,
    pub(crate) rpu_out: Option<PathBuf>,
    pub(crate) hdr10plus_out: Option<PathBuf>,
    /// What the encode does to the picture, for the L5 offsets
    pub(crate) picture: PictureChange,
}

/// The RPU and the HDR10+ message of one access unit
#[derive(Debug, Default)]
struct FrameMetadata {
    rpu: Option<NalBuf>,
    /// An SEI prefix NAL that holds the message alone
    hdr10plus: Option<NalBuf>,
    /// The unit had no RPU, and has the RPU of the unit before it
    repeats_rpu: bool,
    /// The unit had no HDR10+ message, and has the message of the unit
    /// before it
    repeats_hdr10plus: bool,
}

/// What the pass over the source frames writes, kept for the encoded
/// frames. Only the RPU and the HDR10+ message of each access unit are
/// kept. A unit without an RPU gets the RPU of the unit before it in
/// stream order. A unit without an HDR10+ message gets the message of the
/// unit before it
#[derive(Debug, Default)]
struct KeptMetadata {
    /// The unit begun and not ended yet, with its decode number
    open: Option<(u64, FrameMetadata)>,
    /// The units ended since they were last taken, by decode number
    units: HashMap<u64, FrameMetadata>,
    last_rpu: Option<NalBuf>,
    last_hdr10plus: Option<NalBuf>,
}

impl NalWriter for KeptMetadata {
    fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure> {
        self.open = Some((decoded, FrameMetadata::default()));
        Ok(())
    }

    fn nal(&mut self, data: Nal) -> Result<(), Failure> {
        let (Some((_, unit)), Some(first)) = (&mut self.open, data.first()) else {
            return Ok(());
        };
        match first >> 1 {
            NAL_UNSPEC62 => unit.rpu = Some(data.to_vec()),
            NAL_SEI_PREFIX => {
                if let Some(message) = sei::hdr10plus_alone(data) {
                    unit.hdr10plus = Some(message);
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        let Some((decoded, mut unit)) = self.open.take() else {
            return Ok(());
        };
        unit.repeats_rpu = repeat_last(&mut unit.rpu, &mut self.last_rpu);
        unit.repeats_hdr10plus = repeat_last(&mut unit.hdr10plus, &mut self.last_hdr10plus);
        self.units.insert(decoded, unit);

        Ok(())
    }
}

/// Keeps a unit's own NAL as the last one seen, or gives a unit without
/// one the last one. Returns whether the unit repeats it
fn repeat_last(own: &mut Option<NalBuf>, last: &mut Option<NalBuf>) -> bool {
    match own {
        Some(nal) => {
            *last = Some(nal.clone());
            false
        }
        None => {
            own.clone_from(last);
            own.is_some()
        }
    }
}

/// The pass over the source frames, and what it counted once the source
/// has ended
enum SourcePass {
    Reading(Box<Pass<KeptMetadata>>),
    Ended(Summary),
}

/// What a finished carry reports
#[derive(Debug, PartialEq)]
pub(crate) struct Carried {
    pub(crate) warnings: Vec<String>,
    /// The time of each frame written, in nanoseconds, the earliest first
    pub(crate) times: Vec<u64>,
}

/// One carry as it runs. It takes the source frames in stream order, and
/// keeps their metadata. It takes the encoded frames in the order ffmpeg
/// returned them, and writes each with the metadata of the source frame
/// at its time
pub(crate) struct Carrying {
    name: String,
    source: SourcePass,
    display_order: Timestamps,
    /// The metadata of each source frame the pass has written, by decode
    /// number. An entry leaves the map when its encoded frame is written
    kept: HashMap<u64, FrameMetadata>,
    /// The time of each source frame in nanoseconds, by decode number
    source_times: Vec<u64>,
    /// When the source file starts, in nanoseconds. See `encoded_millis`
    file_start: u64,
    /// The decode numbers of the source frames no encoded frame has taken
    /// yet, by the time ffmpeg writes their encodes at, in milliseconds.
    /// Frames of one time are in stream order
    unreturned: HashMap<u64, VecDeque<u64>>,
    /// The time of the first encoded frame, in milliseconds
    first_returned: Option<u64>,
    /// The time of each written frame's source frame in nanoseconds, in
    /// the order the frames were written
    written_times: Vec<u64>,
    /// The written frames that repeat the RPU of a frame before them, by
    /// their place in `written_times`
    repeated_rpus: Vec<usize>,
    /// The written frames that repeat the HDR10+ message of a frame
    /// before them, by their place in `written_times`
    repeated_hdr10plus: Vec<usize>,
    /// The metadata files written from the encoded frames
    extracts: Option<Extracts>,
    /// Whether the carry fails when the source frames hold no RPU
    requires_rpus: bool,
}

impl Carrying {
    /// Starts `carry`. The metadata files it writes into the frames are
    /// read here, before any output is created, since a file may not
    /// match
    pub(crate) fn begin(carry: &Carry) -> Result<Carrying, Failure> {
        let injection = Injection::read(carry.rpu_in.as_deref(), carry.hdr10plus_in.as_deref())?;
        let (dolby_vision, hdr10plus) = (carry.dolby_vision.as_ref(), carry.hdr10plus.as_ref());
        let pass = Pass::new(KeptMetadata::default(), dolby_vision, hdr10plus)
            .injecting(injection)
            .moving_active_area(carry.picture);

        Ok(Carrying {
            name: carry.name.clone(),
            source: SourcePass::Reading(Box::new(pass)),
            display_order: Timestamps::default(),
            kept: HashMap::new(),
            source_times: Vec::new(),
            file_start: carry.file_start,
            unreturned: HashMap::new(),
            first_returned: None,
            written_times: Vec::new(),
            repeated_rpus: Vec::new(),
            repeated_hdr10plus: Vec::new(),
            extracts: Extracts::new(carry.rpu_out.clone(), carry.hdr10plus_out.clone(), None),
            requires_rpus: carry.dolby_vision.is_some() && carry.rpu_in.is_none(),
        })
    }

    /// The next frame of the source track in stream order, at `time`
    /// nanoseconds
    pub(crate) fn source_frame(&mut self, time: u64, nals: Unit) -> Result<(), Failure> {
        let SourcePass::Reading(pass) = &mut self.source else {
            return Err(failed("a source frame came after the source ended"));
        };
        let decoded = self.source_times.len() as u64;
        pass.placed(self.display_order.push(time, is_irap(nals)))?;
        pass.begin_unit(decoded)?;
        for nal in nals {
            pass.nal(nal)?;
        }

        pass.end_unit()?;
        self.kept.extend(pass.writer().units.drain());

        self.source_times.push(time);
        let encoded_at = encoded_millis(time, self.file_start);
        let at_its_time = self.unreturned.entry(encoded_at).or_default();
        at_its_time.push_back(decoded);

        Ok(())
    }

    /// The source track has no more frames. The pass writes the frames it
    /// still held
    pub(crate) fn end_source(&mut self) -> Result<(), Failure> {
        let ended = SourcePass::Ended(Summary::default());
        self.source = match std::mem::replace(&mut self.source, ended) {
            SourcePass::Reading(mut pass) => {
                pass.placed(self.display_order.finish())?;
                let (summary, written) = pass.finish()?;
                self.kept.extend(written.units);
                SourcePass::Ended(summary)
            }
            ended @ SourcePass::Ended(_) => ended,
        };

        Ok(())
    }

    /// Whether `encoded_frame` can take the encoded frame at `time`
    /// milliseconds. It can once the pass has written the metadata of the
    /// source frame at that time. Also true when the source has no frame
    /// at that time. `encoded_frame` then fails for it
    pub(crate) fn can_take_encoded_frame_at(&self, time: u64) -> bool {
        let source_decoded = self.unreturned.get(&time).and_then(VecDeque::front);

        source_decoded.is_none_or(|decoded| self.kept.contains_key(decoded))
    }

    /// Writes an encoded frame into `out` with the metadata of its source
    /// frame. `time` is the encoded frame's time in milliseconds. Returns
    /// the source frame's time in nanoseconds. Fails when the source has
    /// no frame at that time
    pub(crate) fn encoded_frame<W: NalWriter>(
        &mut self,
        time: u64,
        nals: Unit,
        out: &mut W,
    ) -> Result<u64, Failure> {
        let at_its_time = self.unreturned.get_mut(&time);
        let Some(source_decoded) = at_its_time.and_then(VecDeque::pop_front) else {
            return Err(Failure::Stream(format!(
                "the encode returned a frame at {} that the source does not have",
                clock_text(time)
            )));
        };
        let Some(metadata) = self.kept.remove(&source_decoded) else {
            return Err(Failure::Stream(format!(
                "the metadata of the source frame at {} is not read yet",
                clock_text(time)
            )));
        };

        self.first_returned.get_or_insert(time);
        let decoded = self.written_times.len();
        write_unit(out, decoded as u64, nals, &metadata)?;
        if let Some(extracts) = &mut self.extracts {
            if let Some(rpu) = &metadata.rpu {
                extracts.rpu(decoded as u64, rpu);
            }

            if let Some(message) = &metadata.hdr10plus {
                extracts.sei(decoded as u64, message)?;
            }
        }

        if metadata.repeats_rpu {
            self.repeated_rpus.push(decoded);
        }

        if metadata.repeats_hdr10plus {
            self.repeated_hdr10plus.push(decoded);
        }

        let source_time = self.source_times[source_decoded as usize];
        self.written_times.push(source_time);

        Ok(source_time)
    }

    /// Ends the carry, and writes its metadata files. A source frame that
    /// never came back is a warning when it is shown before the first
    /// encoded frame. No decoder can show such a frame. Any other source
    /// frame that never came back fails the carry
    pub(crate) fn finish(mut self) -> Result<Carried, Failure> {
        self.end_source()?;
        let SourcePass::Ended(summary) = self.source else {
            unreachable!("the source has ended");
        };
        let Some(first_returned) = self.first_returned else {
            return Err(Failure::Stream(format!(
                "the encode returned no frame of {}",
                self.name
            )));
        };

        let (mut leading, mut left_out) = (0, 0);
        for (&time, frames) in &self.unreturned {
            match time < first_returned {
                true => leading += frames.len() as u64,
                false => left_out += frames.len() as u64,
            }
        }

        if left_out > 0 {
            return Err(Failure::Stream(format!(
                "the encode left out {} of {}",
                plural(left_out, ("frame", "frames")),
                self.name
            )));
        }

        require_rpus(self.requires_rpus, &summary)?;

        // a frame's place among the written frames in time order is its
        // display number
        let mut order: Vec<usize> = (0..self.written_times.len()).collect();
        order.sort_by_key(|&decoded| self.written_times[decoded]);
        let display = display_numbers(&order);
        let displayed = |decoded: &[usize]| {
            let mut frames: Vec<u64> = decoded.iter().map(|&n| display[n]).collect();
            frames.sort_unstable();
            frames
        };

        let mut repeated = Repeated {
            rpus: displayed(&self.repeated_rpus),
            hdr10plus: displayed(&self.repeated_hdr10plus),
        };
        if let Some(mut extracts) = self.extracts {
            let placed =
                (display.iter().zip(0..)).map(|(&display, decoded)| Placed { decoded, display });
            extracts.placed(placed.collect());
            let filled = extracts.write()?;
            repeated.rpus.extend(filled.rpus);
            repeated.hdr10plus.extend(filled.hdr10plus);
        }

        let mut warnings = Vec::new();
        if leading > 0 {
            warnings.push(leading_frames_warning(&self.name, leading));
        }

        warnings.extend(summary_warnings(&Summary {
            repeated,
            ..summary
        }));
        let times = order.iter().map(|&decoded| self.written_times[decoded]);

        Ok(Carried {
            warnings,
            times: times.collect(),
        })
    }
}

/// Writes the access unit `nals` into `out` as unit `decoded`, with
/// `metadata` added. The HDR10+ message goes before the first slice,
/// and the RPU after the last NAL unit
fn write_unit<W: NalWriter>(
    out: &mut W,
    decoded: u64,
    nals: Unit,
    metadata: &FrameMetadata,
) -> Result<(), Failure> {
    let is_slice = |nal: &Nal| nal.first().is_some_and(|b| NALUnit::is_type_slice(b >> 1));
    let slice = nals.iter().position(is_slice);
    let (head, tail) = nals.split_at(slice.unwrap_or(nals.len()));

    out.begin_unit(decoded)?;
    for nal in head {
        out.nal(nal)?;
    }

    if let Some(message) = &metadata.hdr10plus {
        if slice.is_none() {
            return Err(Failure::Stream(format!(
                "encoded frame {decoded} in stream order has no slice to put its HDR10+ metadata before"
            )));
        }

        out.nal(message)?;
    }

    for nal in tail {
        out.nal(nal)?;
    }

    if let Some(rpu) = &metadata.rpu {
        out.nal(rpu)?;
    }

    out.end_unit()
}

fn failed(message: &str) -> Failure {
    Failure::Stream(message.to_owned())
}

/// `time` nanoseconds as milliseconds, rounded to the nearest. ffmpeg
/// rounds a time to the nearest millisecond when it writes Matroska
fn nearest_millis(time: u64) -> u64 {
    (time + 500_000) / 1_000_000
}

/// The time ffmpeg writes the encode of a source frame at, in
/// milliseconds. `time` is the source frame's, in nanoseconds, and
/// `file_start` is when its file starts.
///
/// ffmpeg counts a file's times from the file's start and rounds them to
/// milliseconds. It then moves them back by the start, which it rounds on
/// its own. A file that starts off a whole millisecond can come out one
/// millisecond beside the source's rounded time. The copy's feed keeps
/// the source's times, and its `file_start` is 0.
///
/// A frame before the file's start is a leading frame of an open GOP.
/// ffmpeg returns no encode of it, and it keeps its own rounded time
fn encoded_millis(time: u64, file_start: u64) -> u64 {
    match time.checked_sub(file_start) {
        Some(since_start) => nearest_millis(since_start) + nearest_millis(file_start),
        None => nearest_millis(time),
    }
}

/// `0:12:03.456` for a time in milliseconds
fn clock_text(time: u64) -> String {
    let (hours, minutes) = (time / 3_600_000, time / 60_000 % 60);
    let (seconds, thousandths) = (time / 1000 % 60, time % 1000);

    format!("{hours}:{minutes:02}:{seconds:02}.{thousandths:03}")
}

/// The carry `carry` asks for, outside the copy. It reads the source
/// track for its metadata, then the encoded track. It writes the encoded
/// frames with their metadata as a bare stream, and the file of their
/// times. Blocks until both are written. `cancel` is read once per frame
pub(crate) fn carry(
    carry: &Carry,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let (Some((encoded, encoded_track)), Some(output)) = (&carry.encoded, &carry.output) else {
        return Err(failed(
            "a carry outside the copy names no encoded file or no output",
        ));
    };
    let cancelled = || match cancel.load(Relaxed) {
        true => Err(Failure::Cancelled),
        false => Ok(()),
    };

    let mut carrying = Carrying::begin(carry)?;
    let mut source = Source::open(&carry.source, Some(carry.track))?;
    let mut encoded = Source::open(encoded, Some(*encoded_track))?;
    let source_len = source.len();
    let mut progress = Progress::new(source_len + encoded.len(), progress);

    let tick = source.timestamp_scale();
    while let Some(block) = source.next()? {
        cancelled()?;
        carrying.source_frame(block.timestamp * tick, &block.nals)?;
        progress.at(source.bytes_read());
    }

    carrying.end_source()?;

    let mut out = AnnexBWriter(BufWriter::with_capacity(CHUNK, File::create(output)?));
    let tick = encoded.timestamp_scale();
    let parameter_sets = encoded.parameter_sets().to_vec();
    let mut decoded = 0;
    while let Some(block) = encoded.next()? {
        cancelled()?;
        let nals = match decoded {
            0 => with_parameter_sets(block.nals, &parameter_sets),
            _ => block.nals,
        };
        carrying.encoded_frame(nearest_millis(block.timestamp * tick), &nals, &mut out)?;

        decoded += 1;
        progress.at(source_len + encoded.bytes_read());
    }

    out.finish()?;

    let carried = carrying.finish()?;
    if let Some(path) = &carry.timestamps {
        write_timestamps(path, &carried.times, carry.frame_duration)?;
    }

    progress.at(source_len + encoded.len());

    Ok(carried.warnings)
}

/// Writes `times` as a timestamps file of mkvmerge's format v2: a
/// millisecond value per frame, the earliest first. `times` are in
/// nanoseconds, the earliest first. They are written on frame grids of
/// `frame_duration`
pub(crate) fn write_timestamps(
    path: &Path,
    times: &[u64],
    frame_duration: Option<u64>,
) -> Result<(), Failure> {
    let frame_duration = frame_duration.filter(|duration| *duration > 0);
    let on_grids = frame_duration.map(|duration| on_frame_grids(times, duration));
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "# timestamp format v2")?;
    for time in on_grids.as_deref().unwrap_or(times) {
        writeln!(out, "{}", millis_text(*time))?;
    }

    out.flush()?;

    Ok(())
}

/// `times` moved onto grids of `frame_duration` nanoseconds. Each new
/// time rounds to the millisecond its old time rounds to, so mkvmerge
/// writes each frame at the time it had. `times` are in nanoseconds, the
/// earliest first.
///
/// Frames in a row share one grid while each of them fits it. A frame
/// that fits no point of that grid starts a grid of its own: after a jump
/// in the times, and at each frame of a variable frame rate.
///
/// mkvmerge sets a track's DefaultDuration to the most common gap in its
/// timestamps file. Times in whole milliseconds give 42 ms for a frame of
/// 41.708 ms, which reads as 23.81 frames a second. On a grid every gap
/// is the frame's own duration
fn on_frame_grids(times: &[u64], frame_duration: u64) -> Vec<u64> {
    let mut on_grids = Vec::with_capacity(times.len());
    let mut run = GridRun::default();
    for &time in times {
        if !run.take(time, frame_duration) {
            run.write_into(&mut on_grids);
            run = GridRun::starting_at(time);
        }
    }

    run.write_into(&mut on_grids);

    on_grids
}

/// Frames in a row whose times lie on one grid
#[derive(Default)]
struct GridRun {
    /// A grid point per frame, counted from the first frame's own time
    points: Vec<u64>,
    /// The least the grid may move, in nanoseconds, with every point
    /// still in the millisecond of its frame
    earliest_shift: i64,
    /// The most the grid may move
    latest_shift: i64,
}

impl GridRun {
    fn starting_at(time: u64) -> GridRun {
        let (earliest_shift, latest_shift) = shifts_within_millisecond(time, time);

        GridRun {
            points: vec![time],
            earliest_shift,
            latest_shift,
        }
    }

    /// Adds the frame at `time` when it lies on the run's grid, and says
    /// whether it does
    fn take(&mut self, time: u64, frame_duration: u64) -> bool {
        let Some((&first, &last)) = self.points.first().zip(self.points.last()) else {
            return false;
        };

        let frames = (time.saturating_sub(first) + frame_duration / 2) / frame_duration;
        let point = first + frames * frame_duration;
        let (earliest, latest) = shifts_within_millisecond(time, point);
        let earliest = self.earliest_shift.max(earliest);
        let latest = self.latest_shift.min(latest);
        if point <= last || earliest > latest {
            return false;
        }

        self.points.push(point);
        (self.earliest_shift, self.latest_shift) = (earliest, latest);

        true
    }

    /// Writes the run's times. A frame alone has no gap to keep, so it is
    /// written at its own time. No time goes below 0
    fn write_into(&self, times: &mut Vec<u64>) {
        let (first, earliest) = match self.points[..] {
            [] => return,
            [alone] => {
                times.push(alone);
                return;
            }
            [first, ..] => (first, self.earliest_shift),
        };

        // a grid that can stay at or above 0 does, so its first gap is
        // the frame's too
        let above_zero = -(first.min(500_000) as i64);
        let earliest = match above_zero <= self.latest_shift {
            true => earliest.max(above_zero),
            false => earliest,
        };
        let shift = (earliest + self.latest_shift) / 2;
        times.extend(
            self.points
                .iter()
                .map(|point| point.saturating_add_signed(shift)),
        );
    }
}

/// How far the grid point `point` may move, in nanoseconds, and still
/// round to the millisecond that `time` rounds to: the least and the most
fn shifts_within_millisecond(time: u64, point: u64) -> (i64, i64) {
    let millisecond = nearest_millis(time) * 1_000_000;
    let apart = millisecond as i64 - point as i64;

    (apart - 500_000, apart + 499_999)
}

/// `time` nanoseconds in milliseconds: `41.708333`, and `42` for a whole
/// millisecond
fn millis_text(time: u64) -> String {
    let (whole, fraction) = (time / 1_000_000, time % 1_000_000);
    if fraction == 0 {
        return whole.to_string();
    }

    let text = format!("{whole}.{fraction:06}");
    text.trim_end_matches('0').to_owned()
}
