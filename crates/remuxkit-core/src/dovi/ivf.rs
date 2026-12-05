use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::convert::{Pass, Summary};
use super::obu::{
    SequenceHeader, TEMPORAL_DELIMITER, starts_with_temporal_delimiter, with_size_fields,
};
use super::writer::{UnitTime, UnitWriter};
use super::{CHUNK, Failure, Nal, Progress, TemporalUnit, TemporalUnitBuf, clock_text, plural};
use crate::backends::mkvmerge::nearest_millis;
use crate::fel::frame_times::write_frame_times;
use crate::ops::STAGING_SUFFIX;

const SIGNATURE: &[u8; 4] = b"DKIF";

/// The fourcc of an AV1 stream
const AV1_FOURCC: &[u8; 4] = b"AV01";

const FILE_HEADER_LEN: usize = 32;

/// A frame's header: its size in 4 bytes, then its time in 8
const FRAME_HEADER_LEN: usize = 12;

/// Where in the file header its rate lies. Its scale follows it
const RATE_AT: u64 = 16;

/// Where in the file header its frame count lies
const FRAME_COUNT_AT: u64 = 24;

/// The most bytes a frame's buffer starts with. It grows as a larger frame
/// is read, so a size past the file's end sets little aside
const MOST_FRAME_CAPACITY: usize = 1 << 20;

/// How far a frame's time may lie from a step of the header's rate.
/// Matroska stores times rounded to the millisecond, and a frame's time
/// counts from another frame's
const STEP_SLACK_NANOS: u128 = 1_000_000;

/// The time base of an IVF header whose frames' times are whole
/// milliseconds, as a rate and a scale
const MILLISECOND_TIME_BASE: (u32, u32) = (1000, 1);

/// The time base of an IVF header whose frames' times are not all whole
/// milliseconds, as a rate and a scale
const NANOSECOND_TIME_BASE: (u32, u32) = (1_000_000_000, 1);

/// The fewest steps a second of a rate that is a time base, and no frame
/// rate. ffprobe reads the rate of an IVF header that holds a time base as
/// the file's frame rate [measured: 1000/1, 1000000000/1]
const SLOWEST_TIME_BASE: u64 = 1000;

/// The frame rates of film and TV, as numerators and denominators. A
/// track's frames are counted in one of them when the track's own rate
/// does not fit their times
const COMMON_FRAME_RATES: [(u32, u32); 9] = [
    (24000, 1001),
    (24, 1),
    (25, 1),
    (30000, 1001),
    (30, 1),
    (48, 1),
    (50, 1),
    (60000, 1001),
    (60, 1),
];

/// What the header of an AV1 IVF file says of its track. A frame's time
/// counts steps of `scale / rate` seconds. remuxkit writes there a frame
/// rate the track's frames lie on, at one frame per step. Frames that lie
/// at no steady frame rate get a time base of a millisecond or a
/// nanosecond instead (`IvfRate`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IvfHeader {
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// The frame rate's numerator: 24000 at 23.976 fps. mkvmerge reads the
    /// frame rate from it and `scale`
    pub(crate) rate: u32,
    /// The frame rate's denominator: 1001 at 23.976 fps
    pub(crate) scale: u32,
}

impl IvfHeader {
    /// The time of a frame at `time` nanoseconds, in steps of the header's
    /// rate from 0. The track's earliest frame lies at `earliest`
    /// nanoseconds. `None` when `time` lies off the steps, as a frame of a
    /// variable frame rate does
    pub(crate) fn frame_time(&self, earliest: u64, time: u64) -> Option<u64> {
        frame_steps(self.rate, self.scale, earliest, time)
    }

    /// A frame's time of `steps` steps of the header's rate, in nanoseconds
    /// from 0. `whole_steps` says whether a step lasts whole nanoseconds, as
    /// a Matroska DefaultDuration does. A frame then lies where mkvmerge
    /// numbers it at the header's rate. Without `whole_steps`, the steps are
    /// counted exactly, and the time is rounded to the nanosecond. `None`
    /// when the header names no rate
    pub(crate) fn nanos(&self, steps: u64, whole_steps: bool) -> Option<u64> {
        if self.rate == 0 {
            return None;
        }

        let (rate, scale) = (u128::from(self.rate), u128::from(self.scale));
        let second = scale * 1_000_000_000;
        let nanos = match whole_steps {
            true => u128::from(steps) * (second / rate),
            false => (u128::from(steps) * second + rate / 2) / rate,
        };

        u64::try_from(nanos).ok()
    }

    /// `steps` steps of the header's rate, in seconds. `None` when the
    /// header names no rate
    pub(crate) fn secs(&self, steps: u64) -> Option<f64> {
        (self.rate > 0).then(|| steps as f64 * f64::from(self.scale) / f64::from(self.rate))
    }

    /// The bytes of an IVF file header of the track. Its frame count is 0
    pub(crate) fn file_header(&self) -> Vec<u8> {
        let size = (self.width, self.height);
        ivf_file_header(AV1_FOURCC, size, (self.rate, self.scale), 0).to_vec()
    }

    /// Whether the header holds one of the time bases that remuxkit writes
    /// for frames at no steady frame rate. Each frame's time is exact in it,
    /// and the frames leave most of its steps empty
    pub(crate) fn holds_a_time_base(&self) -> bool {
        let rate = (self.rate, self.scale);

        rate == MILLISECOND_TIME_BASE || rate == NANOSECOND_TIME_BASE
    }
}

/// The bytes of an IVF file header of version 0. `size` is the picture's
/// width and height. `rate` is the frame rate's numerator and denominator
pub(crate) fn ivf_file_header(
    fourcc: &[u8; 4],
    size: (u16, u16),
    rate: (u32, u32),
    frames: u32,
) -> [u8; FILE_HEADER_LEN] {
    let mut header = [0; FILE_HEADER_LEN];
    header[..4].copy_from_slice(SIGNATURE);
    header[6..8].copy_from_slice(&(FILE_HEADER_LEN as u16).to_le_bytes());
    header[8..12].copy_from_slice(fourcc);
    header[12..14].copy_from_slice(&size.0.to_le_bytes());
    header[14..16].copy_from_slice(&size.1.to_le_bytes());
    header[16..20].copy_from_slice(&rate.0.to_le_bytes());
    header[20..24].copy_from_slice(&rate.1.to_le_bytes());
    header[24..28].copy_from_slice(&frames.to_le_bytes());

    header
}

/// The time of a frame at `time` nanoseconds, in steps of `scale / rate`
/// seconds from 0. The track's earliest frame lies at `earliest`
/// nanoseconds. It takes its nearest step, as the extraction rounds every
/// frame's time. A later frame counts whole steps from it. A track that
/// starts between two steps then keeps one frame per step. `None` when
/// `time` lies more than a millisecond from such a step
fn frame_steps(rate: u32, scale: u32, earliest: u64, time: u64) -> Option<u64> {
    if rate == 0 || scale == 0 {
        return None;
    }

    let step_nanos = u128::from(scale) * 1_000_000_000;
    let rate = u128::from(rate);
    let nearest_step = |nanos: u64| (u128::from(nanos) * rate + step_nanos / 2) / step_nanos;
    let since_earliest = time.checked_sub(earliest)?;
    let steps_since_earliest = nearest_step(since_earliest);
    let at_step = steps_since_earliest * step_nanos / rate;
    if at_step.abs_diff(u128::from(since_earliest)) > STEP_SLACK_NANOS {
        return None;
    }

    u64::try_from(nearest_step(earliest) + steps_since_earliest).ok()
}

/// The frame rates tried for the frames of a track that declares
/// `declared`. The declared rate goes first. The common frame rates follow
/// it, since a declared rate may be rounded: a DefaultDuration in whole
/// milliseconds declares 500/21 for 23.976 fps. A declared rate may also be
/// a multiple of the frames' own
fn frame_rates_tried(declared: Option<(u32, u32)>) -> impl Iterator<Item = (u32, u32)> {
    declared.into_iter().chain(COMMON_FRAME_RATES)
}

/// The first of `frame_rates_tried` whose steps hold the frames at `times`
/// nanoseconds. Each time lies on a step, counted from the earliest time.
/// The frames leave at most one step empty for each ten frames
/// (`most_empty_steps_at_a_frame_rate`). So a rate finer than the frames'
/// own does not fit. `None` when no rate fits, as for a variable frame
/// rate
fn fitting_frame_rate(declared: Option<(u32, u32)>, times: &[u64]) -> Option<(u32, u32)> {
    let earliest = times.iter().min().copied().unwrap_or_default();

    frame_rates_tried(declared)
        .find(|&(rate, scale)| steps_hold_the_frames(rate, scale, earliest, times))
}

/// The frame rate on whose steps the frames at `times` nanoseconds lie,
/// each on a step of its own, with the fewest steps left empty. The rates
/// are `frame_rates_tried`, and the one tried first goes first among rates
/// that leave as many empty. A rate finer than the frames' own leaves more
/// steps empty, and loses to it. A `declared` rate of `SLOWEST_TIME_BASE`
/// steps a second or more is a time base, and is not tried. `None` where no
/// rate's steps hold every frame, as for a variable frame rate
pub(crate) fn frame_rate_with_fewest_empty_steps(
    declared: Option<(u32, u32)>,
    times: &[u64],
) -> Option<(u32, u32)> {
    let mut in_order = times.to_vec();
    in_order.sort_unstable();
    let earliest = in_order.first().copied().unwrap_or_default();
    let frame_rate =
        |&(rate, scale): &(u32, u32)| u64::from(rate) < SLOWEST_TIME_BASE * u64::from(scale);
    let empty_steps_at = |(rate, scale)| {
        let steps: Option<Vec<u64>> = (in_order.iter())
            .map(|&time| frame_steps(rate, scale, earliest, time))
            .collect();
        let steps = steps?;
        let each_on_its_own = steps.windows(2).all(|pair| pair[1] > pair[0]);

        each_on_its_own.then(|| (empty_steps(steps), (rate, scale)))
    };

    frame_rates_tried(declared.filter(frame_rate))
        .filter_map(empty_steps_at)
        .min_by_key(|&(empty, _)| empty)
        .map(|(_, rate)| rate)
}

/// Whether steps of `scale / rate` seconds, counted from `earliest`, hold
/// the frames at `times` nanoseconds. Each frame lies on a step, and the
/// frames leave no more steps empty than `most_empty_steps_at_a_frame_rate`
/// allows
fn steps_hold_the_frames(rate: u32, scale: u32, earliest: u64, times: &[u64]) -> bool {
    let steps: Option<Vec<u64>> = (times.iter())
        .map(|&time| frame_steps(rate, scale, earliest, time))
        .collect();

    steps.is_some_and(|steps| dense_on_steps(&steps))
}

/// The time in nanoseconds from which the frames at `times` lie at no
/// steady frame rate. A rate of `frame_rates_tried` holds the frames
/// steady from the earliest, in the order of their times, while each lies
/// one step after the frame ahead of it. The time is that of the first
/// frame past the longest such run
fn unsteady_from(declared: Option<(u32, u32)>, times: &[u64]) -> u64 {
    let mut in_order = times.to_vec();
    in_order.sort_unstable();
    let earliest = in_order.first().copied().unwrap_or_default();
    let latest = in_order.last().copied().unwrap_or_default();
    let first_unsteady = |(rate, scale)| {
        let mut ahead: Option<u64> = None;
        for &time in &in_order {
            let steps = frame_steps(rate, scale, earliest, time);
            let steady = steps.is_some_and(|steps| ahead.is_none_or(|ahead| steps == ahead + 1));
            if !steady {
                return time;
            }

            ahead = steps;
        }

        latest
    };

    (frame_rates_tried(declared).map(first_unsteady))
        .max()
        .unwrap_or(earliest)
}

/// How many steps the frames at `steps` leave empty, from the earliest
/// frame's step to the latest's
pub(crate) fn empty_steps(steps: impl IntoIterator<Item = u64>) -> u64 {
    let (mut first, mut last, mut frames) = (u64::MAX, 0, 0);
    for step in steps {
        (first, last, frames) = (first.min(step), last.max(step), frames + 1);
    }

    if frames == 0 {
        return 0;
    }

    (last - first).saturating_add(1).saturating_sub(frames)
}

/// The most steps that `frames` frames may leave empty under a rate that is
/// their own frame rate: one for each ten frames. A rate twice the frames'
/// own or finer leaves a step empty after every frame but the last. So does
/// a variable frame rate on the steps of a finer rate
pub(crate) fn most_empty_steps_at_a_frame_rate(frames: usize) -> u64 {
    frames as u64 / 10
}

/// Whether the frames at `steps` lie one per step of their header's rate,
/// with no more steps empty than `most_empty_steps_at_a_frame_rate` allows
pub(crate) fn dense_on_steps(steps: &[u64]) -> bool {
    empty_steps(steps.iter().copied()) <= most_empty_steps_at_a_frame_rate(steps.len())
}

/// The steps that the frames of an IVF file leave empty, from the first
/// frame's step to the last's. mkvmerge numbers the frames of IVF one per
/// step, and leaves out their own times. So each empty step puts every
/// later frame one step early in its mux
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EmptySteps {
    /// How many steps are empty
    count: u64,
    /// The first empty step, in steps from 0
    first: u64,
    /// The header's rate
    rate: u32,
    /// The header's scale
    scale: u32,
}

impl EmptySteps {
    /// The empty steps of frames at `steps`, in steps of `scale / rate`
    /// seconds. `None` when they leave no step empty
    fn of(rate: u32, scale: u32, steps: &[u64]) -> Option<EmptySteps> {
        let count = empty_steps(steps.iter().copied());
        if count == 0 || rate == 0 {
            return None;
        }

        let mut sorted = steps.to_vec();
        sorted.sort_unstable();
        let first = (sorted.windows(2))
            .find(|pair| pair[1] > pair[0] + 1)
            .map(|pair| pair[0] + 1)?;

        Some(EmptySteps {
            count,
            first,
            rate,
            scale,
        })
    }

    /// The warning of the IVF file `ivf` whose frames leave these steps
    /// empty. It names the file as the job leaves it, the first empty
    /// step's time, and how early a mkvmerge mux of the file puts its last
    /// frames
    fn warning(&self, ivf: &Path) -> String {
        let (rate, scale) = (u128::from(self.rate), u128::from(self.scale));
        let millis = |steps: u64| (u128::from(steps) * scale * 1000 + rate / 2) / rate;
        let first = u64::try_from(millis(self.first)).unwrap_or(u64::MAX);

        format!(
            "{} lacks {}, the first at {}: a mkvmerge mux of it puts its last frames {} ms early",
            file_name_once_written(ivf),
            plural(self.count, ("frame", "frames")),
            clock_text(first),
            millis(self.count)
        )
    }
}

/// The name of the file `path` once the job has written it. A file the job
/// stages has the staging marker at the end of its stem until then
fn file_name_once_written(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let stem = stem.strip_suffix(STAGING_SUFFIX).unwrap_or(&stem);

    match path.extension() {
        Some(extension) => format!("{stem}.{}", extension.to_string_lossy()),
        None => stem.to_owned(),
    }
}

/// What the header of an IVF file that remuxkit writes counts its frames'
/// times in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IvfRate {
    /// A frame rate whose steps hold one frame each, as a numerator and a
    /// denominator
    FrameRate((u32, u32)),
    /// A time base, as a rate and a scale. Each frame's time is exact in
    /// it. The frames lie at no steady frame rate from `unsteady_from`
    /// nanoseconds on
    TimeBase {
        base: (u32, u32),
        unsteady_from: u64,
    },
}

impl IvfRate {
    /// The rate of frames at `times` nanoseconds of a track that declares
    /// `declared`. A frame rate whose steps hold the frames comes first
    /// (`fitting_frame_rate`). Then comes one on whose steps every frame
    /// lies, as a frame rate with frames left out has them
    /// (`frame_rate_with_fewest_empty_steps`). Frames that no frame rate
    /// holds get a time base. It is a millisecond where every time is a
    /// whole millisecond, and a nanosecond otherwise
    pub(crate) fn of(declared: Option<(u32, u32)>, times: &[u64]) -> IvfRate {
        let frame_rate = fitting_frame_rate(declared, times)
            .or_else(|| frame_rate_with_fewest_empty_steps(declared, times));
        if let Some(rate) = frame_rate {
            return IvfRate::FrameRate(rate);
        }

        let whole_millis = times.iter().all(|time| time % 1_000_000 == 0);
        let base = match whole_millis {
            true => MILLISECOND_TIME_BASE,
            false => NANOSECOND_TIME_BASE,
        };

        IvfRate::TimeBase {
            base,
            unsteady_from: unsteady_from(declared, times),
        }
    }

    /// The header's rate and scale
    pub(crate) fn rate_and_scale(self) -> (u32, u32) {
        match self {
            IvfRate::FrameRate(rate) | IvfRate::TimeBase { base: rate, .. } => rate,
        }
    }

    /// The time of the frame at `time` nanoseconds, in steps of the rate
    /// from 0. The earliest of the frames whose times gave the rate lies at
    /// `earliest`. Under a frame rate it takes its nearest step, and a later
    /// time counts whole steps from it. Under a time base each time is exact
    pub(crate) fn steps(self, earliest: u64, time: u64) -> u64 {
        let (rate, scale) = self.rate_and_scale();

        // every time lies on a step of the rate
        frame_steps(rate, scale, earliest, time).unwrap_or_default()
    }

    /// What a job warns of in a file of this rate whose frames lie at
    /// `steps` of it
    pub(crate) fn timing(self, steps: &[u64]) -> IvfTiming {
        match self {
            IvfRate::FrameRate((rate, scale)) => match EmptySteps::of(rate, scale, steps) {
                Some(empty) => IvfTiming::EmptySteps(empty),
                None => IvfTiming::Regular,
            },
            IvfRate::TimeBase { unsteady_from, .. } => IvfTiming::OwnTimes { unsteady_from },
        }
    }
}

/// How the frames of an IVF file that a job writes are timed, as the job
/// warns of it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IvfTiming {
    /// Nothing to warn of
    Regular,
    /// The frames lie on the steps of the header's frame rate, and leave
    /// some empty
    EmptySteps(EmptySteps),
    /// The frames lie at no steady frame rate from `unsteady_from`
    /// nanoseconds on. The header holds a time base, and each frame its own
    /// time
    OwnTimes { unsteady_from: u64 },
}

impl IvfTiming {
    /// The warning of the AV1 IVF file `ivf` whose frames are so timed. It
    /// names the file as the job leaves it. mkvmerge numbers the frames of
    /// such a file one per step of its header [measured, mkvmerge v100: 1 ms
    /// apart under 1000/1]. `None` where nothing is warned of
    pub(crate) fn warning(&self, ivf: &Path) -> Option<String> {
        match self {
            IvfTiming::Regular => None,
            IvfTiming::EmptySteps(empty) => Some(empty.warning(ivf)),
            IvfTiming::OwnTimes { unsteady_from } => Some(format!(
                "{}, which a mkvmerge mux of it does not read",
                own_times_warning(ivf, *unsteady_from)
            )),
        }
    }

    /// The warning of the IVF file `ivf` of VP8 or VP9 whose frames are so
    /// timed. It names the file as the job leaves it. mkvmerge reads the
    /// time of each frame of such a file [measured, mkvmerge v100], so steps
    /// left empty move no frame. `None` where nothing is warned of
    pub(crate) fn warning_of_vp8_or_vp9(&self, ivf: &Path) -> Option<String> {
        match self {
            IvfTiming::Regular | IvfTiming::EmptySteps(_) => None,
            IvfTiming::OwnTimes { unsteady_from } => Some(own_times_warning(ivf, *unsteady_from)),
        }
    }
}

/// The warning of the IVF file `ivf`, whose frames lie at no steady frame
/// rate from `unsteady_from` nanoseconds on
fn own_times_warning(ivf: &Path, unsteady_from: u64) -> String {
    format!(
        "the frames of {} lie at no steady frame rate from {} on: the file holds each frame's own \
         time",
        file_name_once_written(ivf),
        clock_text(nearest_millis(unsteady_from))
    )
}

/// Gives the frames of the AV1 IVF file `file` the times `times`, in
/// nanoseconds, one per frame in the file's order. The file is rewritten
/// in place. Its header takes the rate `IvfRate::of` gives a track that
/// declares `declared`. A frame's time is in the rate's steps from 0.
/// Under a frame rate, the earliest of `times` takes its nearest step. A
/// later time counts whole steps from it, so a step without a frame stays
/// empty. Under a time base, each time is exact. Returns what the job warns
/// of. Fails on a file that is not AV1 IVF, and when the file holds another
/// number of frames
pub(crate) fn retime_ivf_frames<F: Read + Write + Seek>(
    file: &mut F,
    declared: Option<(u32, u32)>,
    times: &[u64],
) -> Result<IvfTiming, Failure> {
    let ivf_rate = IvfRate::of(declared, times);
    let (rate, scale) = ivf_rate.rate_and_scale();
    file.rewind()?;
    // fails on a file that is not AV1 IVF
    IvfReader::new(&mut *file)?;
    file.seek(SeekFrom::Start(RATE_AT))?;
    file.write_all(&[rate.to_le_bytes(), scale.to_le_bytes()].concat())?;

    file.seek(SeekFrom::Start(FILE_HEADER_LEN as u64))?;
    let earliest = times.iter().copied().min().unwrap_or_default();
    let mut written = Vec::with_capacity(times.len());
    for (frame, &time) in times.iter().enumerate() {
        // a frame's header is its size, then its time
        let mut size = [0; 4];
        file.read_exact(&mut size).map_err(|error| {
            let fewer = format!("the IVF file holds {frame} frames of {}", times.len());
            eof_as_stream_failure(error, &fewer)
        })?;
        let steps = ivf_rate.steps(earliest, time);
        file.write_all(&steps.to_le_bytes())?;
        file.seek(SeekFrom::Current(i64::from(u32::from_le_bytes(size))))?;
        written.push(steps);
    }

    let mut past_the_last = [0; 1];
    if file.read(&mut past_the_last)? > 0 {
        let more = format!("the IVF file holds more than {} frames", times.len());
        return Err(Failure::Stream(more));
    }

    Ok(ivf_rate.timing(&written))
}

/// An AV1 IVF file that ffmpeg writes of an encode. ffmpeg keeps the time
/// base of its input there, and each frame at the time of the frame it is
/// made of
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FfmpegIvf {
    pub(crate) path: PathBuf,
    /// The frame rate the encoded track declares, a numerator and a
    /// denominator
    pub(crate) declared: Option<(u32, u32)>,
}

impl FfmpegIvf {
    /// Gives the file's frames the rate of their times once ffmpeg has
    /// written it (`retime_ivf_frames`), with the declared rate tried
    /// first. Returns the file's warning. A file whose times do not fit 64
    /// bits of nanoseconds is left as ffmpeg wrote it. Fails on a file that
    /// is not AV1 IVF
    pub(crate) fn retime(&self) -> Result<Option<String>, Failure> {
        let file = File::open(&self.path)?;
        // a frame's header alone is read, so a small buffer serves
        let mut reader = IvfReader::new(BufReader::with_capacity(FRAME_HEADER_LEN, file))?;
        let header = reader.header();
        let mut nanos = Vec::new();
        while let Some((_, steps)) = reader.pass_over_next_frame()? {
            let Some(time) = header.nanos(steps, false) else {
                return Ok(None);
            };
            nanos.push(time);
        }

        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let timing = retime_ivf_frames(&mut file, self.declared, &nanos)?;

        Ok(timing.warning(&self.path))
    }
}

/// A width or a height of `pixels`, as an IVF header holds it. Fails when
/// the header cannot hold it
pub(super) fn ivf_side(pixels: u64) -> Result<u16, Failure> {
    u16::try_from(pixels)
        .map_err(|_| Failure::Stream("the picture is too large for an IVF header".to_owned()))
}

/// The width and the height an IVF header holds of `picture_size`: the size
/// the probe reads, or the size an encode's entry gives. Fails without a
/// size, and on a picture the header cannot hold
pub(super) fn ivf_picture(picture_size: Option<(u64, u64)>) -> Result<(u16, u16), Failure> {
    let Some((width, height)) = picture_size else {
        return Err(Failure::Stream(
            "the AV1 track has no picture size".to_owned(),
        ));
    };

    Ok((ivf_side(width)?, ivf_side(height)?))
}

/// The IVF file `path`, created anew. `IvfUnitWriter` reads it back to give
/// the frames of a Matroska track their times
pub(super) fn ivf_file(path: &Path) -> io::Result<File> {
    (OpenOptions::new().read(true).write(true))
        .create(true)
        .truncate(true)
        .open(path)
}

/// Writes the times of the frames of the AV1 IVF file `ivf` to `path`, as a
/// timestamps file for mkvmerge, in the file's order. A header whose steps
/// hold one frame each (`dense_on_steps`) names the frames' rate, and a
/// step lasts whole nanoseconds. Any other header holds a time base, such as
/// the 24000/1 of ffmpeg's IVF of an MP4 track, and its steps are counted
/// exactly. `frame_rate` is the track's frame rate. The times lie on grids
/// of its frame's duration where they fit them. A frame of 0 bytes gets no
/// time, and neither does a last frame that the file ends inside, since
/// mkvmerge's mux of the file leaves both out. Returns how many times are
/// written. Fails on a file that is not IVF, and on a header that names no
/// rate
pub(super) fn write_ivf_timestamps(
    ivf: &Path,
    path: &Path,
    frame_rate: Option<(u32, u32)>,
) -> Result<usize, Failure> {
    let (header, steps) = whole_ivf_frame_times(ivf)?;
    let whole_steps = dense_on_steps(&steps);
    let nanos: Option<Vec<u64>> = (steps.iter())
        .map(|&steps| header.nanos(steps, whole_steps))
        .collect();
    let Some(nanos) = nanos else {
        return Err(Failure::Stream(
            "the IVF file's header names no frame rate".to_owned(),
        ));
    };

    let frame_duration = frame_rate
        .and_then(|(num, den)| (1_000_000_000 * u64::from(den)).checked_div(u64::from(num)));
    write_frame_times(path, &nanos, frame_duration)?;

    Ok(nanos.len())
}

/// One frame of an IVF file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IvfFrame {
    /// In steps of `scale / rate` seconds
    pub(crate) time: u64,
    /// As the file holds it. A unit of AV1 has its temporal delimiter
    pub(crate) unit: TemporalUnitBuf,
}

impl IvfFrame {
    /// Writes the frame to `out` as an IVF file holds it: its size, its time,
    /// then its unit. A frame read from a file fits its 4-byte size
    pub(crate) fn write_to(&self, out: &mut Vec<u8>) {
        let size = u32::try_from(self.unit.len()).expect("a frame of IVF fits its size field");
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&self.time.to_le_bytes());
        out.extend_from_slice(&self.unit);
    }
}

/// Reads the frames of an IVF file in order. `new` reads a file of AV1
/// alone
pub(crate) struct IvfReader<R> {
    read: R,
    header: IvfHeader,
    bytes_read: u64,
}

impl<R: Read> IvfReader<R> {
    /// A reader of `read` that has read the file header. Fails on a file
    /// that is not AV1 IVF. The header's length is taken as 32. Its frame
    /// count is not read, since a writer that cannot seek leaves it 0
    pub(crate) fn new(read: R) -> Result<IvfReader<R>, Failure> {
        let (reader, fourcc) = IvfReader::of_any_codec(read)?;
        if &fourcc != AV1_FOURCC {
            return Err(Failure::Stream("the file is not AV1 in IVF".to_owned()));
        }

        Ok(reader)
    }

    /// A reader of `read` that has read the file header, and the fourcc of
    /// the file's codec. Fails on a file that is not IVF
    pub(crate) fn of_any_codec(mut read: R) -> Result<(IvfReader<R>, [u8; 4]), Failure> {
        let mut bytes = [0; FILE_HEADER_LEN];
        read.read_exact(&mut bytes)
            .map_err(|error| eof_as_stream_failure(error, "the IVF file ends inside its header"))?;
        if !bytes.starts_with(SIGNATURE) {
            return Err(Failure::Stream("the file is not IVF".to_owned()));
        }

        let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let u32_at = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        // past the signature, the version, the header's length and the fourcc
        let header = IvfHeader {
            width: u16_at(12),
            height: u16_at(14),
            rate: u32_at(RATE_AT as usize),
            scale: u32_at(RATE_AT as usize + 4),
        };
        let reader = IvfReader {
            read,
            header,
            bytes_read: FILE_HEADER_LEN as u64,
        };

        Ok((reader, [bytes[8], bytes[9], bytes[10], bytes[11]]))
    }

    pub(crate) fn header(&self) -> IvfHeader {
        self.header
    }

    /// How many bytes of the file have been read: the file header and
    /// every frame read whole
    pub(crate) fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// The next frame that holds a unit. A frame of 0 bytes is passed over,
    /// as mkvmerge and ffmpeg pass it over. `None` at the end of the file
    pub(crate) fn next_frame(&mut self) -> Result<Option<IvfFrame>, Failure> {
        let (size, time) = loop {
            match self.next_frame_header()? {
                None => return Ok(None),
                Some((0, _)) => {}
                Some(frame) => break frame,
            }
        };
        let mut unit = TemporalUnitBuf::with_capacity(size.min(MOST_FRAME_CAPACITY));
        (self.read.by_ref().take(size as u64)).read_to_end(&mut unit)?;
        if unit.len() != size {
            return Err(cut_frame());
        }

        self.bytes_read += size as u64;

        Ok(Some(IvfFrame { time, unit }))
    }

    /// The size and the time of the next frame, read from its frame header.
    /// `None` at the end of the file
    fn next_frame_header(&mut self) -> Result<Option<(usize, u64)>, Failure> {
        // a frame's header is its size, then its time
        let mut size = [0; 4];
        match self.read.read_exact(&mut size[..1]) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            read => read?,
        }

        let mut time = [0; 8];
        let cut_header =
            |error| eof_as_stream_failure(error, "the IVF file ends inside a frame's header");
        self.read.read_exact(&mut size[1..]).map_err(cut_header)?;
        self.read.read_exact(&mut time).map_err(cut_header)?;
        self.bytes_read += (size.len() + time.len()) as u64;

        Ok(Some((
            u32::from_le_bytes(size) as usize,
            u64::from_le_bytes(time),
        )))
    }
}

impl<R: Read + Seek> IvfReader<R> {
    /// The size and the time of the next frame. Its unit is passed over, not
    /// read. `None` at the end of the file
    fn pass_over_next_frame(&mut self) -> Result<Option<(usize, u64)>, Failure> {
        let Some((size, time)) = self.next_frame_header()? else {
            return Ok(None);
        };
        self.read.seek_relative(size as i64)?;
        self.bytes_read += size as u64;

        Ok(Some((size, time)))
    }
}

/// The failure of an IVF file that ends inside a frame
fn cut_frame() -> Failure {
    Failure::Stream("the IVF file ends inside a frame".to_owned())
}

/// The file header of the AV1 IVF file `path`, and each frame's time in
/// steps of its rate. A frame of 0 bytes is left out. The frames' units are
/// passed over, not read. Fails on a file that is not AV1 IVF, and on one
/// that ends inside a frame
pub(crate) fn ivf_frame_times(path: &Path) -> Result<(IvfHeader, Vec<u64>), Failure> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    // a frame's header alone is read, so a small buffer serves
    let reader = IvfReader::new(BufReader::with_capacity(FRAME_HEADER_LEN, file))?;

    match frames_held_whole(reader, len)? {
        WholeFrames { cut: true, .. } => Err(cut_frame()),
        WholeFrames { header, frames, .. } => Ok((header, times_of(&frames))),
    }
}

/// The file header of the IVF file `path`, of any codec, and the time of
/// each frame it holds whole, in steps of its rate. A frame of 0 bytes and
/// a last frame that the file ends inside are left out, as mkvmerge leaves
/// both out of its mux of the file. The frames' units are passed over, not
/// read. Fails on a file that is not IVF
pub(crate) fn whole_ivf_frame_times(path: &Path) -> Result<(IvfHeader, Vec<u64>), Failure> {
    let (header, frames) = whole_ivf_frames(path)?;

    Ok((header, times_of(&frames)))
}

/// The file header of the IVF file `path`, of any codec, and the place and
/// the time of each frame it holds whole (`whole_ivf_frame_times`)
pub(crate) fn whole_ivf_frames(path: &Path) -> Result<(IvfHeader, Vec<IvfFramePlace>), Failure> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    // a frame's header alone is read, so a small buffer serves
    let (reader, _) = IvfReader::of_any_codec(BufReader::with_capacity(FRAME_HEADER_LEN, file))?;
    let WholeFrames { header, frames, .. } = frames_held_whole(reader, len)?;

    Ok((header, frames))
}

/// Where a frame's unit lies in an IVF file, and the frame's time
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IvfFramePlace {
    /// In steps of `scale / rate` seconds
    pub(crate) time: u64,
    /// The bytes of the file ahead of the unit
    pub(crate) at: u64,
    /// The unit's bytes
    pub(crate) size: usize,
}

/// The time of each of `frames`
fn times_of(frames: &[IvfFramePlace]) -> Vec<u64> {
    frames.iter().map(|frame| frame.time).collect()
}

/// The frames an IVF file holds whole, as `frames_held_whole` reads them
struct WholeFrames {
    header: IvfHeader,
    frames: Vec<IvfFramePlace>,
    /// Whether the file ends inside a frame, which is left out
    cut: bool,
}

/// Each frame that `reader` holds whole, in a file of `len` bytes. A frame
/// of 0 bytes has no unit, and is left out. A frame's header that does not
/// fit before the end, or a unit that runs past it, is a cut frame. The
/// frames' units are passed over, not read
fn frames_held_whole<R: Read + Seek>(
    mut reader: IvfReader<R>,
    len: u64,
) -> Result<WholeFrames, Failure> {
    let mut frames = Vec::new();
    let cut = loop {
        let left = len.saturating_sub(reader.bytes_read());
        if left < FRAME_HEADER_LEN as u64 {
            break left > 0;
        }

        let at = reader.bytes_read() + FRAME_HEADER_LEN as u64;
        match reader.pass_over_next_frame()? {
            // a unit passed over may run past the end
            Some(_) if reader.bytes_read() > len => break true,
            Some((0, _)) => {}
            Some((size, time)) => frames.push(IvfFramePlace { time, at, size }),
            None => break false,
        }
    };

    Ok(WholeFrames {
        header: reader.header(),
        frames,
        cut,
    })
}

/// Writes an AV1 IVF file frame by frame
pub(crate) struct IvfWriter<W> {
    out: W,
    /// Where the file header starts in `out`
    start: u64,
    frames: u32,
}

impl<W: Write + Seek> IvfWriter<W> {
    /// A writer that has written the file header of `header` to `out`.
    /// `finish` writes its frame count
    pub(crate) fn new(mut out: W, header: IvfHeader) -> io::Result<IvfWriter<W>> {
        let start = out.stream_position()?;
        out.write_all(&header.file_header())?;

        Ok(IvfWriter {
            out,
            start,
            frames: 0,
        })
    }

    /// Writes `unit` as the frame at `time`, in steps of `scale / rate`
    /// seconds. A unit without a temporal delimiter at its start gets one.
    /// Its last OBU gains a size field when it lacks one. Fails on a unit
    /// whose OBUs cannot be read
    pub(crate) fn write_frame(&mut self, time: u64, unit: TemporalUnit) -> Result<(), Failure> {
        let unit = with_size_fields(unit).map_err(Failure::Stream)?;
        let delimiter: &[u8] = if starts_with_temporal_delimiter(&unit) {
            &[]
        } else {
            &TEMPORAL_DELIMITER
        };
        let size = u32::try_from(delimiter.len() + unit.len())
            .map_err(|_| Failure::Stream("a frame is too long for IVF".to_owned()))?;
        self.out.write_all(&size.to_le_bytes())?;
        self.out.write_all(&time.to_le_bytes())?;
        self.out.write_all(delimiter)?;
        self.out.write_all(&unit)?;
        self.frames = self.frames.saturating_add(1);

        Ok(())
    }

    /// Writes the frame count into the file header. `out` comes back at
    /// the end of the file
    pub(crate) fn finish(mut self) -> io::Result<W> {
        let end = self.out.stream_position()?;
        self.out
            .seek(SeekFrom::Start(self.start + FRAME_COUNT_AT))?;
        self.out.write_all(&self.frames.to_le_bytes())?;
        self.out.seek(SeekFrom::Start(end))?;

        Ok(self.out)
    }
}

/// AV1 temporal units written as the frames of an IVF file. Each frame takes
/// the time its unit is given before the unit comes
pub(crate) struct IvfUnitWriter<W: Write> {
    ivf: IvfWriter<BufWriter<W>>,
    times: IvfFrameTimes,
    /// The time given the unit that comes next
    next_time: Option<UnitTime>,
}

/// How the frames of an IVF file a pass writes take their times
enum IvfFrameTimes {
    /// Each frame keeps the time of its frame of an IVF input. The file
    /// keeps that input's header, whose rate the times count in
    Kept,
    /// Each frame takes the time of its Matroska block. The header takes the
    /// rate of those times (`IvfRate`), once every frame is written. The
    /// track declares `declared`. `nanos` holds the times so far
    Fitted {
        declared: Option<(u32, u32)>,
        nanos: Vec<u64>,
    },
}

impl<W: Read + Write + Seek> IvfUnitWriter<W> {
    /// The writer of IVF to `out` whose frames keep the times of an IVF
    /// input. `header` is the input's file header
    pub(crate) fn keeping_times(out: W, header: IvfHeader) -> Result<IvfUnitWriter<W>, Failure> {
        IvfUnitWriter::new(out, header, IvfFrameTimes::Kept)
    }

    /// The writer of IVF to `out` whose frames take the times of the
    /// Matroska blocks they come from. The picture is `width` by `height`.
    /// The track declares the frame rate `declared`
    pub(crate) fn fitting_rate(
        out: W,
        (width, height): (u16, u16),
        declared: Option<(u32, u32)>,
    ) -> Result<IvfUnitWriter<W>, Failure> {
        // `finish` writes the rate once every frame's time is known
        let header = IvfHeader {
            width,
            height,
            rate: 0,
            scale: 0,
        };
        let nanos = Vec::new();

        IvfUnitWriter::new(out, header, IvfFrameTimes::Fitted { declared, nanos })
    }

    fn new(out: W, header: IvfHeader, times: IvfFrameTimes) -> Result<IvfUnitWriter<W>, Failure> {
        Ok(IvfUnitWriter {
            ivf: IvfWriter::new(BufWriter::with_capacity(CHUNK, out), header)?,
            times,
            next_time: None,
        })
    }

    /// The file, with its frame count written, and the rate and each frame's
    /// time where the frames take their Matroska blocks' times. Also what
    /// the job warns of in those times. The frames of an IVF input keep its
    /// header and times, and nothing is warned of
    pub(crate) fn finish(self) -> Result<(W, IvfTiming), Failure> {
        let out = self.ivf.finish()?;
        let mut out = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        let timing = match &self.times {
            IvfFrameTimes::Fitted { declared, nanos } => {
                retime_ivf_frames(&mut out, *declared, nanos)?
            }
            IvfFrameTimes::Kept => IvfTiming::Regular,
        };

        Ok((out, timing))
    }
}

impl<W: Write + Seek> UnitWriter for IvfUnitWriter<W> {
    fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure> {
        Err(Failure::Stream(format!(
            "access unit {decoded} came to an AV1 IVF file"
        )))
    }

    fn nal(&mut self, _data: Nal) -> Result<(), Failure> {
        Err(Failure::Stream(
            "a NAL unit came to an AV1 IVF file".to_owned(),
        ))
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        Err(Failure::Stream(
            "an access unit came to an AV1 IVF file".to_owned(),
        ))
    }

    fn temporal_unit(&mut self, decoded: u64, unit: TemporalUnit) -> Result<(), Failure> {
        let time = match (self.next_time.take(), &mut self.times) {
            (Some(UnitTime::IvfSteps(steps)), IvfFrameTimes::Kept) => steps,
            // `finish` gives the frame its time
            (Some(UnitTime::MatroskaNanos(time)), IvfFrameTimes::Fitted { nanos, .. }) => {
                nanos.push(time);
                decoded
            }
            _ => {
                return Err(Failure::Stream(format!(
                    "AV1 temporal unit {decoded} came without the time its IVF file takes"
                )));
            }
        };

        self.ivf.write_frame(time, unit)
    }

    fn time_next_unit(&mut self, time: UnitTime) {
        self.next_time = Some(time);
    }
}

/// One pass over the AV1 IVF file `input`. Each frame is one temporal unit,
/// and is its own display frame. The writer is told each frame's time
pub(crate) fn ivf<W: UnitWriter>(
    input: &Path,
    mut pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Summary, W), Failure> {
    let file = File::open(input)?;
    let len = file.metadata()?.len();
    let mut reader = IvfReader::new(BufReader::with_capacity(CHUNK, file))?;
    let mut progress = Progress::new(len, progress);
    let mut sequence = SequenceHeader::default();
    let mut decoded = 0;

    while let Some(frame) = reader.next_frame()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        pass.writer().time_next_unit(UnitTime::IvfSteps(frame.time));
        pass.temporal_unit(decoded, &frame.unit, &mut sequence)?;

        decoded += 1;
        progress.at(reader.bytes_read());
    }

    progress.at(len);

    pass.finish()
}

/// `error` as a failure. An end of file is the stream failure `reason`
fn eof_as_stream_failure(error: io::Error, reason: &str) -> Failure {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => Failure::Stream(reason.to_owned()),
        _ => Failure::Io(error),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// UHD at 23.976 fps
    const UHD_23_976: IvfHeader = IvfHeader {
        width: 3840,
        height: 2160,
        rate: 24000,
        scale: 1001,
    };

    /// A unit as a Matroska block holds it, without a temporal delimiter: a
    /// shown key frame
    const BLOCK: [u8; 4] = [0x32, 0x02, 0x10, 0xAA];

    /// A unit as a bare stream holds it: a temporal delimiter, then a frame
    /// header that shows an earlier frame
    const DELIMITED: [u8; 5] = [0x12, 0x00, 0x1A, 0x01, 0x80];

    fn written(units: &[(u64, TemporalUnit)]) -> Vec<u8> {
        let mut writer = IvfWriter::new(Cursor::new(Vec::new()), UHD_23_976).unwrap();
        for &(time, unit) in units {
            writer.write_frame(time, unit).unwrap();
        }

        writer.finish().unwrap().into_inner()
    }

    fn read(file: &[u8]) -> Result<(IvfHeader, Vec<IvfFrame>), Failure> {
        let mut reader = IvfReader::new(file)?;
        let mut frames = Vec::new();
        while let Some(frame) = reader.next_frame()? {
            frames.push(frame);
        }

        Ok((reader.header(), frames))
    }

    #[test]
    fn units_written_to_ivf_read_back_with_their_times() {
        let file = written(&[(0, &BLOCK), (1, &DELIMITED), (3, &BLOCK)]);

        #[rustfmt::skip]
        let header = [
            b'D', b'K', b'I', b'F',
            0, 0, 32, 0, // the version and the header's length
            b'A', b'V', b'0', b'1',
            0x00, 0x0F, 0x70, 0x08, // 3840 by 2160
            0xC0, 0x5D, 0, 0, // 24000
            0xE9, 0x03, 0, 0, // 1001
            3, 0, 0, 0, // the frame count
            0, 0, 0, 0,
        ];
        assert_eq!(file[..32], header);
        // the first frame's size and time, then its unit behind a delimiter
        assert_eq!(file[32..44], [6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(file[44..50], [0x12, 0x00, 0x32, 0x02, 0x10, 0xAA]);

        let (header, frames) = read(&file).unwrap();
        assert_eq!(header, UHD_23_976);
        let delimited_block = [&TEMPORAL_DELIMITER[..], &BLOCK].concat();
        let expected = [
            (0, delimited_block.clone()),
            (1, DELIMITED.to_vec()),
            (3, delimited_block),
        ];
        let frames: Vec<(u64, TemporalUnitBuf)> = (frames.into_iter())
            .map(|frame| (frame.time, frame.unit))
            .collect();
        assert_eq!(frames, expected);

        // a file of no frames
        let (_, frames) = read(&written(&[])).unwrap();
        assert!(frames.is_empty());
    }

    #[test]
    fn the_frame_times_are_read_past_the_units_and_a_cut_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.ivf");
        let file = written(&[(0, &BLOCK), (2, &DELIMITED), (3, &BLOCK)]);
        std::fs::write(&path, &file).unwrap();
        assert_eq!(ivf_frame_times(&path).unwrap(), (UHD_23_976, vec![0, 2, 3]));

        std::fs::write(&path, &file[..file.len() - 1]).unwrap();
        assert!(matches!(ivf_frame_times(&path), Err(Failure::Stream(_))));
    }

    #[test]
    fn the_whole_frames_times_leave_out_a_cut_last_frame_whatever_the_codec() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.ivf");
        let mut file = written(&[(0, &BLOCK), (2, &DELIMITED), (3, &BLOCK)]);
        file[8..12].copy_from_slice(b"VP90");
        let whole_times = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            whole_ivf_frame_times(&path).unwrap()
        };

        assert_eq!(whole_times(&file), (UHD_23_976, vec![0, 2, 3]));
        // the last unit cut short, and the last frame's header cut short
        let last_frame_at = file.len() - (FRAME_HEADER_LEN + 2 + BLOCK.len());
        for end in [file.len() - 1, last_frame_at + 5] {
            assert_eq!(whole_times(&file[..end]), (UHD_23_976, vec![0, 2]), "{end}");
        }
        assert!(
            ivf_frame_times(&path).is_err(),
            "AV1 alone, every frame whole"
        );
    }

    #[test]
    fn the_timestamps_of_an_ivf_file_leave_out_a_cut_last_frame() {
        let dir = tempfile::tempdir().unwrap();
        let (ivf, timestamps) = (dir.path().join("in.ivf"), dir.path().join("in.txt"));
        let file = written(&[(0, &BLOCK), (1, &DELIMITED), (3, &BLOCK)]);
        std::fs::write(&ivf, &file[..file.len() - 1]).unwrap();

        let film = Some((24000, 1001));
        assert_eq!(write_ivf_timestamps(&ivf, &timestamps, film).unwrap(), 2);
        assert_eq!(timestamps_millis(&timestamps).len(), 2);
    }

    /// The times of a timestamps file in milliseconds, past the line that
    /// names its format
    fn timestamps_millis(path: &Path) -> Vec<f64> {
        let written = std::fs::read_to_string(path).unwrap();

        (written.lines().skip(1))
            .map(|line| line.parse().unwrap())
            .collect()
    }

    #[test]
    fn frames_of_0_bytes_and_zero_padding_get_no_time_and_move_no_frame() {
        let dir = tempfile::tempdir().unwrap();
        let (ivf, timestamps) = (dir.path().join("in.ivf"), dir.path().join("in.txt"));
        let mut file = written(&[(5, &BLOCK), (6, &DELIMITED), (8, &BLOCK)]);
        // a frame of 0 bytes before the last frame, and zero padding of ten
        // frame headers after it
        let empty_frame = [&0u32.to_le_bytes()[..], &7u64.to_le_bytes()].concat();
        let last = file.len() - (FRAME_HEADER_LEN + TEMPORAL_DELIMITER.len() + BLOCK.len());
        file.splice(last..last, empty_frame);
        file.extend([0; 10 * FRAME_HEADER_LEN]);
        std::fs::write(&ivf, &file).unwrap();

        assert_eq!(whole_ivf_frame_times(&ivf).unwrap().1, [5, 6, 8]);
        assert_eq!(ivf_frame_times(&ivf).unwrap().1, [5, 6, 8]);
        let (_, frames) = read(&file).unwrap();
        let times: Vec<u64> = frames.iter().map(|frame| frame.time).collect();
        assert_eq!(times, [5, 6, 8]);

        // in the file's order, from the first frame's time
        let film = Some((24000, 1001));
        assert_eq!(write_ivf_timestamps(&ivf, &timestamps, film).unwrap(), 3);
        let rounded: Vec<u64> = (timestamps_millis(&timestamps).iter())
            .map(|millis| millis.round() as u64)
            .collect();
        assert_eq!(rounded, [209, 250, 334]);
    }

    /// Writes an IVF file to `path` under `header`, with a frame at each of
    /// `times`
    fn write_ivf_file(path: &Path, header: IvfHeader, times: impl Iterator<Item = u64>) {
        let mut writer = IvfWriter::new(Cursor::new(Vec::new()), header).unwrap();
        for time in times {
            writer.write_frame(time, &BLOCK).unwrap();
        }

        std::fs::write(path, writer.finish().unwrap().into_inner()).unwrap();
    }

    #[test]
    fn the_times_of_an_ivf_file_whose_header_is_a_time_base_keep_their_milliseconds_for_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let (ivf, timestamps) = (dir.path().join("in.ivf"), dir.path().join("in.txt"));
        // each frame's time against its own, in ticks of `rate`
        let check = |rate: u32, ticks: &[u64], frame_rate| {
            let header = IvfHeader {
                rate,
                scale: 1,
                ..UHD_23_976
            };
            write_ivf_file(&ivf, header, ticks.iter().copied());

            write_ivf_timestamps(&ivf, &timestamps, frame_rate).unwrap();
            let written = timestamps_millis(&timestamps);
            assert_eq!(written.len(), ticks.len(), "{rate}");
            for (frame, (millis, tick)) in written.iter().zip(ticks).enumerate() {
                let own = *tick as f64 * 1000.0 / f64::from(rate);
                assert!(
                    (millis - own).abs() < 0.5,
                    "{rate}: frame {frame} at {millis} ms, its own time {own} ms"
                );
            }
        };
        // an hour of 23.976 fps, in ticks of 1/24000 s and of 1/90000 s
        let frames = 86_400;
        for rate in [24000, 90000] {
            let tick_of = |frame: u64| (frame * u64::from(rate) * 1001 + 12_000) / 24000;
            let ticks: Vec<u64> = (0..frames).map(tick_of).collect();
            check(rate, &ticks, Some((24000, 1001)));
        }

        // an hour of a variable frame rate in ticks of 1/90000 s, 3000 to
        // 4500 apart. ffprobe names no other frame rate than the ticks'
        let mut seed: u64 = 1;
        let mut tick = 0;
        let variable: Vec<u64> = (0..frames)
            .map(|_| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let at = tick;
                tick += 3000 + (seed >> 33) % 1500;
                at
            })
            .collect();
        check(90000, &variable, Some((90000, 1)));
    }

    #[test]
    fn a_unit_comes_to_an_ivf_file_with_the_time_its_frames_take() {
        let out = Cursor::new(Vec::new());
        let mut writer = IvfUnitWriter::keeping_times(out, UHD_23_976).unwrap();
        assert!(writer.temporal_unit(0, &BLOCK).is_err(), "no time");
        writer.time_next_unit(UnitTime::MatroskaNanos(0));
        assert!(writer.temporal_unit(0, &BLOCK).is_err(), "a block's time");
        writer.time_next_unit(UnitTime::IvfSteps(4));
        writer.temporal_unit(0, &BLOCK).unwrap();

        let (file, timing) = writer.finish().unwrap();
        assert_eq!(timing, IvfTiming::Regular);
        let (header, frames) = read(&file.into_inner()).unwrap();
        assert_eq!(header, UHD_23_976);
        let times: Vec<u64> = frames.iter().map(|frame| frame.time).collect();
        assert_eq!(times, [4]);
    }

    #[test]
    fn a_last_obu_without_its_size_field_gains_one_in_ivf() {
        // the shown key frame of `BLOCK` without its size field
        let file = written(&[(0, &[0x30, 0x10, 0xAA])]);
        let (_, frames) = read(&file).unwrap();
        assert_eq!(frames[0].unit, [0x12, 0x00, 0x32, 0x02, 0x10, 0xAA]);

        // a unit with its forbidden bit set
        let mut writer = IvfWriter::new(Cursor::new(Vec::new()), UHD_23_976).unwrap();
        let failed = writer.write_frame(0, &[0x80]);
        assert!(matches!(failed, Err(Failure::Stream(_))));
    }

    #[test]
    fn the_frame_count_lands_in_a_header_written_past_the_start() {
        let mut out = Cursor::new(vec![0xEE; 3]);
        out.set_position(3);
        let mut writer = IvfWriter::new(out, UHD_23_976).unwrap();
        writer.write_frame(0, &BLOCK).unwrap();
        let file = writer.finish().unwrap();
        assert_eq!(file.position(), file.get_ref().len() as u64);

        let file = file.into_inner();
        assert_eq!(file[..3], [0xEE; 3]);
        assert_eq!(file[3 + 24..3 + 28], [1, 0, 0, 0]);
    }

    #[test]
    fn a_frames_time_counts_the_steps_of_the_headers_rate() {
        // the times Matroska stores, rounded to the millisecond. A frame
        // left out keeps the count
        let at = |millis: u64| UHD_23_976.frame_time(0, millis * 1_000_000);
        let counted = [0, 42, 83, 125, 209, 1001, 3_600_014].map(at);
        let frames = [0, 1, 2, 3, 5, 24, 86_314].map(Some);
        assert_eq!(counted, frames);
        // between two frames, as a variable frame rate has them
        assert_eq!(at(20), None);
        let pal = IvfHeader {
            rate: 25,
            scale: 1,
            ..UHD_23_976
        };
        assert_eq!(pal.frame_time(0, 80_000_000), Some(2));
    }

    #[test]
    fn a_frame_lies_where_mkvmerge_numbers_it_at_the_headers_rate() {
        // a step of 23.976 fps lasts 41708333 ns, as its DefaultDuration
        // does. Frame 12 lies just before 500.5 ms
        assert_eq!(UHD_23_976.nanos(12, true), Some(500_499_996));
        let doubled = IvfHeader {
            rate: 48000,
            scale: 2002,
            ..UHD_23_976
        };
        assert_eq!(doubled.nanos(12, true), Some(500_499_996));
        let millis = IvfHeader {
            rate: 1000,
            scale: 1,
            ..UHD_23_976
        };
        assert_eq!(millis.nanos(42, true), Some(42_000_000));
        let unrated = IvfHeader {
            rate: 0,
            ..UHD_23_976
        };
        assert_eq!(unrated.nanos(1, true), None);

        // steps counted exactly. Frame 12 of 23.976 fps is tick 12012 of
        // 1/24000 s, and frame 86400 lies at 3603.6 s
        let ticks = IvfHeader {
            rate: 24000,
            scale: 1,
            ..UHD_23_976
        };
        assert_eq!(ticks.nanos(12_012, false), Some(500_500_000));
        assert_eq!(ticks.nanos(86_400 * 1001, false), Some(3_603_600_000_000));
        assert_eq!(UHD_23_976.nanos(12, false), Some(500_500_000));
        let ninety = IvfHeader {
            rate: 90000,
            scale: 1,
            ..UHD_23_976
        };
        assert_eq!(ninety.nanos(1, false), Some(11_111));
        assert_eq!(ninety.nanos(2, false), Some(22_222));
    }

    /// The frame number the extraction writes for a frame at `time` nanoseconds
    /// into an IVF file of `header`'s rate
    fn extracted_frame_time(header: IvfHeader, time: u64) -> u64 {
        let rate_steps = u128::from(time) * u128::from(header.rate) / u128::from(header.scale);

        ((rate_steps + 500_000_000) / 1_000_000_000) as u64
    }

    #[test]
    fn a_track_that_starts_after_0_keeps_its_frames_times_as_the_extraction_counts_them() {
        let millis = |times: &[u64]| times.iter().map(|ms| ms * 1_000_000).collect::<Vec<_>>();
        let counted = |times: &[u64]| -> Vec<Option<u64>> {
            let earliest = times[0];
            (times.iter())
                .map(|&time| UHD_23_976.frame_time(earliest, time))
                .collect()
        };
        // the first two frames left out, as a decode leaves out leading
        // frames it cannot show. Then a cut that starts at 1 s, between two
        // steps of 23.976 fps
        for times in [
            millis(&[83, 125, 167, 209]),
            millis(&[1000, 1042, 1083, 1125]),
        ] {
            let by_the_extraction = (times.iter())
                .map(|&time| Some(extracted_frame_time(UHD_23_976, time)))
                .collect::<Vec<_>>();
            assert_eq!(counted(&times), by_the_extraction, "{times:?}");
        }
        assert_eq!(counted(&millis(&[83, 125]))[0], Some(2));

        // a start near half a step is rounded once, and every later frame
        // keeps a step of its own. The extraction rounds each time, and gives the
        // second and the third frame one time
        let times = millis(&[21, 63, 104]);
        assert_eq!(counted(&times), [1, 2, 3].map(Some));
        let by_the_extraction: Vec<u64> = (times.iter())
            .map(|&time| extracted_frame_time(UHD_23_976, time))
            .collect();
        assert_eq!(by_the_extraction, [1, 2, 2]);
    }

    #[test]
    fn the_headers_rate_is_one_every_frame_lies_on() {
        let millis = |times: Vec<u64>| times.into_iter().map(|ms| ms * 1_000_000).collect();
        // 23.976 fps rounded to the millisecond, in a file that starts at
        // 1 s. Its DefaultDuration of 42 ms declares 500/21
        let film: Vec<u64> = millis((0..300).map(|i| 1000 + (i * 1001 + 12) / 24).collect());
        assert_eq!(
            fitting_frame_rate(Some((500, 21)), &film),
            Some((24000, 1001))
        );
        assert_eq!(fitting_frame_rate(None, &film), Some((24000, 1001)));

        // the declared rate goes first while it fits. Frames 42 ms apart lie
        // within a millisecond of the steps of 24 fps and of 23.976 fps
        let near_both = millis(vec![0, 42, 83, 125, 167]);
        assert_eq!(fitting_frame_rate(Some((24, 1)), &near_both), Some((24, 1)));
        assert_eq!(fitting_frame_rate(None, &near_both), Some((24000, 1001)));

        // a declared rate twice the frames' own leaves every other step
        // empty, and does not fit
        let pal: Vec<u64> = millis((0..300).map(|i| i * 40).collect());
        assert_eq!(fitting_frame_rate(Some((50, 1)), &pal), Some((25, 1)));
        let double = Some((48000, 1001));
        assert_eq!(fitting_frame_rate(double, &film), Some((24000, 1001)));
        assert_eq!(
            IvfRate::of(Some((50, 1)), &pal),
            IvfRate::FrameRate((25, 1))
        );

        // frames left out keep the rate up to one for each ten frames kept:
        // 27 of 300. With the sixth frame left out too, no rate fits. Every
        // frame still lies on a step of 25 fps, whose steps the header takes
        let mut sparse = pal.clone();
        for frame in (1..=27).rev() {
            sparse.remove(frame * 10);
        }
        assert_eq!(fitting_frame_rate(Some((25, 1)), &sparse), Some((25, 1)));
        sparse.remove(5);
        assert_eq!(fitting_frame_rate(Some((25, 1)), &sparse), None);
        assert_eq!(
            IvfRate::of(Some((25, 1)), &sparse),
            IvfRate::FrameRate((25, 1))
        );

        // a frame between two steps of every rate. The frames lie at 25 fps
        // up to it
        let mut uneven = pal;
        uneven[100] += 13_000_000;
        assert_eq!(fitting_frame_rate(Some((25, 1)), &uneven), None);
        let in_millis = IvfRate::TimeBase {
            base: (1000, 1),
            unsteady_from: uneven[100],
        };
        assert_eq!(IvfRate::of(Some((25, 1)), &uneven), in_millis);

        // frames 50 ms and 33 ms apart in turn lie three and two steps of
        // 59.94 fps apart, and fit no rate. Every frame lies on a step of
        // 59.94 fps, whose steps the header takes
        let steps = |i: u64| i / 2 * 5 + i % 2 * 3;
        let variable: Vec<u64> = millis((0..300).map(|i| (steps(i) * 1001 + 30) / 60).collect());
        let declared = Some((30000, 1001));
        assert_eq!(fitting_frame_rate(declared, &variable), None);
        assert_eq!(
            IvfRate::of(declared, &variable),
            IvfRate::FrameRate((60000, 1001))
        );
    }

    /// The rate on whose steps every frame lies, each on a step of its own,
    /// with the fewest left empty. A rate twice the frames' own holds them
    /// too, with more empty, and loses. A declared rate of a time base is
    /// not tried. No rate holds a frame 3 ms off its step, nor two frames
    /// at one step
    #[test]
    fn the_frame_rate_of_frames_left_out_is_the_one_whose_steps_hold_every_frame() {
        let millis = |times: &[u64]| times.iter().map(|ms| ms * 1_000_000).collect::<Vec<_>>();
        // 25 fps, with frames 10, 11, 20, 30, 31, 32 and 40 of 50 left out
        let left_out = [10, 11, 20, 30, 31, 32, 40];
        let kept: Vec<u64> = (0..50)
            .filter(|frame| !left_out.contains(frame))
            .map(|frame| frame * 40)
            .collect();
        let pal = millis(&kept);
        for declared in [Some((25, 1)), Some((50, 1)), Some((1000, 1)), None] {
            let rate = frame_rate_with_fewest_empty_steps(declared, &pal);
            assert_eq!(rate, Some((25, 1)), "{declared:?}");
        }
        assert_eq!(
            IvfRate::of(Some((25, 1)), &pal),
            IvfRate::FrameRate((25, 1))
        );

        // 40 ms apart, then 33 and 34. Each lies on a step of 1000/1 alone
        let variable = millis(&[0, 40, 80, 113, 147, 180]);
        assert_eq!(
            frame_rate_with_fewest_empty_steps(Some((1000, 1)), &variable),
            None
        );
        let one_off = millis(&[0, 40, 83, 120, 160]);
        assert_eq!(
            frame_rate_with_fewest_empty_steps(Some((25, 1)), &one_off),
            None
        );
        let at_one_step = millis(&[0, 40, 40, 80]);
        assert_eq!(
            frame_rate_with_fewest_empty_steps(Some((25, 1)), &at_one_step),
            None
        );
    }

    #[test]
    fn the_empty_steps_are_counted_from_the_earliest_frame_to_the_latest() {
        assert_eq!(empty_steps([]), 0);
        assert_eq!(empty_steps([24, 25, 26]), 0);
        assert_eq!(empty_steps([26, 24, 30]), 4);
        assert_eq!(empty_steps([3, 3, 4]), 0);
        assert_eq!(empty_steps([0, u64::MAX]), u64::MAX - 2);
        let most = [9, 10, 19, 20, 300].map(most_empty_steps_at_a_frame_rate);
        assert_eq!(most, [0, 1, 1, 2, 30]);
        assert!(dense_on_steps(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 10]));
        assert!(!dense_on_steps(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 11]));

        // the first empty step lies after the first frame before a gap, in
        // the frames' order of time
        let empty = EmptySteps::of(25, 1, &[7, 0, 1, 3, 4]);
        let expected = EmptySteps {
            count: 3,
            first: 2,
            rate: 25,
            scale: 1,
        };
        assert_eq!(empty, Some(expected));
        assert_eq!(EmptySteps::of(25, 1, &[2, 4, 3]), None);
    }

    #[test]
    fn frames_retimed_in_place_lie_on_a_rate_every_time_fits() {
        // counted at 25 fps, as for a track that declares no rate
        let pal = IvfHeader {
            rate: 25,
            scale: 1,
            ..UHD_23_976
        };
        // 23.976 fps rounded to the millisecond, from 1 s, with the third
        // frame left out. 1 s lies nearest the 24th step from 0
        let kept = || (0..30).filter(|&frame| frame != 2);
        let times: Vec<u64> = kept()
            .map(|frame| (1000 + (frame * 1001 + 12) / 24) * 1_000_000)
            .collect();
        let mut writer = IvfWriter::new(Cursor::new(Vec::new()), pal).unwrap();
        for time in 0..times.len() as u64 {
            writer.write_frame(time, &BLOCK).unwrap();
        }
        let mut file = writer.finish().unwrap();
        let timing = retime_ivf_frames(&mut file, None, &times).unwrap();

        // the step left empty stays so
        let (header, frames) = read(file.get_ref()).unwrap();
        assert_eq!(header, UHD_23_976);
        let delimited_block = [&TEMPORAL_DELIMITER[..], &BLOCK].concat();
        let expected: Vec<IvfFrame> = kept()
            .map(|frame| IvfFrame {
                time: 24 + frame,
                unit: delimited_block.clone(),
            })
            .collect();
        assert_eq!(frames, expected);
        let one_empty = EmptySteps {
            count: 1,
            first: 26,
            rate: 24000,
            scale: 1001,
        };
        assert_eq!(timing, IvfTiming::EmptySteps(one_empty));

        // a file of another number of frames
        let is_stream_failure = |result| matches!(result, Err(Failure::Stream(_)));
        let fewer = &times[..times.len() - 1];
        assert!(is_stream_failure(retime_ivf_frames(&mut file, None, fewer)));
        let next = times[times.len() - 1] + 41_708_333;
        let more = [&times[..], &[next]].concat();
        assert!(is_stream_failure(retime_ivf_frames(&mut file, None, &more)));
    }

    /// An IVF file of `frames` frames under a header of 25 fps, numbered from
    /// 0, as an encode writes it before its frames are retimed
    fn counted_at_25_fps(frames: u64) -> Cursor<Vec<u8>> {
        let pal = IvfHeader {
            rate: 25,
            scale: 1,
            ..UHD_23_976
        };
        let mut writer = IvfWriter::new(Cursor::new(Vec::new()), pal).unwrap();
        for frame in 0..frames {
            writer.write_frame(frame, &BLOCK).unwrap();
        }

        writer.finish().unwrap()
    }

    /// Frames that fit no frame rate keep their own times under a time base
    /// in the header: a millisecond where every time is a whole
    /// millisecond, and a nanosecond otherwise. The job warns of them from
    /// the first frame that leaves a steady rate. Frames that fit a rate are
    /// counted in it, as before
    #[test]
    fn frames_retimed_in_place_that_fit_no_rate_keep_their_own_times_under_a_time_base() {
        let retimed = |times: &[u64]| {
            let mut file = counted_at_25_fps(times.len() as u64);
            let timing = retime_ivf_frames(&mut file, Some((25, 1)), times).unwrap();
            let (header, frames) = read(file.get_ref()).unwrap();
            let steps: Vec<u64> = frames.iter().map(|frame| frame.time).collect();
            ((header.rate, header.scale), steps, timing)
        };
        let warning =
            |timing: IvfTiming| timing.warning(Path::new("dir/out.ivf")).unwrap_or_default();

        // 40 ms apart, then 33 and 34 in turn, then one 500 ms on. 25 fps
        // holds the frames up to 200 ms, and 233 ms lies between its steps
        let millis = [0, 40, 80, 120, 160, 200, 233, 267, 300, 334, 834];
        let nanos: Vec<u64> = millis.iter().map(|ms| ms * 1_000_000).collect();
        let (rate, steps, timing) = retimed(&nanos);
        assert_eq!(rate, (1000, 1));
        assert_eq!(steps, millis);
        assert_eq!(
            timing,
            IvfTiming::OwnTimes {
                unsteady_from: 233_000_000
            }
        );
        assert_eq!(
            warning(timing),
            "the frames of out.ivf lie at no steady frame rate from 0:00:00.233 on: the file \
             holds each frame's own time, which a mkvmerge mux of it does not read"
        );

        // 40 ms apart, then 1001/30 ms apart, then one 500 ms on
        let nanos = [
            0,
            40_000_000,
            80_000_000,
            113_366_667,
            146_733_333,
            646_733_333,
        ];
        let (rate, steps, timing) = retimed(&nanos);
        assert_eq!(rate, (1_000_000_000, 1));
        assert_eq!(steps, nanos);
        assert_eq!(
            timing,
            IvfTiming::OwnTimes {
                unsteady_from: 113_366_667
            }
        );
        assert!(warning(timing).contains("from 0:00:00.113 on"));

        // 25 fps, the fourth of twelve frames left out
        let pal: Vec<u64> = (0..12)
            .filter(|&frame| frame != 3)
            .map(|frame| frame * 40_000_000)
            .collect();
        let (rate, steps, timing) = retimed(&pal);
        assert_eq!(rate, (25, 1));
        assert_eq!(steps, [0, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(
            warning(timing),
            "out.ivf lacks 1 frame, the first at 0:00:00.120: a mkvmerge mux of it puts its last \
             frames 40 ms early"
        );
        let (_, _, timing) = retimed(&pal[..3]);
        assert_eq!(timing, IvfTiming::Regular);
        assert_eq!(timing.warning(Path::new("out.ivf")), None);
    }

    /// An IVF file that ffmpeg writes keeps the time base of its input, and
    /// each frame's time in it. Its frames then take the rate of their
    /// times: 23.976 fps of a Matroska input's milliseconds, and a time base
    /// of a nanosecond for frames 3003 ticks of 1/90000 s apart, with the
    /// warning
    #[test]
    fn an_ivf_file_that_ffmpeg_writes_takes_the_rate_of_its_frames_times() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ivf");
        let retimed = |rate: u32, steps: &[u64], declared| {
            let header = IvfHeader {
                rate,
                scale: 1,
                ..UHD_23_976
            };
            write_ivf_file(&path, header, steps.iter().copied());
            let ivf = FfmpegIvf {
                path: path.clone(),
                declared,
            };
            let warning = ivf.retime().unwrap();
            let (header, steps) = ivf_frame_times(&path).unwrap();
            ((header.rate, header.scale), steps, warning)
        };

        let film = [0, 42, 83, 125, 167];
        assert_eq!(
            retimed(1000, &film, Some((24000, 1001))),
            ((24000, 1001), vec![0, 1, 2, 3, 4], None)
        );

        // 40 ms apart, then 3003 ticks
        let ticks = [0, 3600, 7200, 10203, 13206];
        let (rate, steps, warning) = retimed(90000, &ticks, Some((25, 1)));
        assert_eq!(rate, (1_000_000_000, 1));
        assert_eq!(steps, [0, 40_000_000, 80_000_000, 113_366_667, 146_733_333]);
        assert!(warning.unwrap().contains("from 0:00:00.113 on"));
    }

    #[test]
    fn a_file_that_is_not_av1_ivf_or_ends_early_fails() {
        let file = written(&[(0, &BLOCK)]);
        let is_stream_failure = |file: &[u8]| matches!(read(file), Err(Failure::Stream(_)));

        let mut vp9 = file.clone();
        vp9[8..12].copy_from_slice(b"VP90");
        assert!(is_stream_failure(&vp9));
        let mut unsigned = file.clone();
        unsigned[0] = b'R';
        assert!(is_stream_failure(&unsigned));
        // in the file header, in a frame's size, in its time, in its unit
        for end in [20, 32 + 2, 32 + 5, file.len() - 1] {
            assert!(is_stream_failure(&file[..end]), "cut at {end}");
        }
    }
}
