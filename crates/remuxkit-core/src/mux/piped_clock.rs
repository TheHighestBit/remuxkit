use std::time::Duration;

use muxkit::ebml::read_uint;
use muxkit::{TrackEntry, id};

use super::MuxError;

/// The longest step ahead between two packets of a track of sound or
/// picture that the read of a program stream keeps. A file with a gap of a
/// second or less keeps its own times, which hold the tracks in sync. A
/// longer step is closed
const LONGEST_KEPT_STEP: Duration = Duration::from_secs(1);

/// The TrackType of video (RFC 9559, 5.1.4.1.3)
const VIDEO: u64 = 1;

/// The TrackType of audio
const AUDIO: u64 = 2;

/// The clock of the times of a file that ffmpeg reads
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipedClock {
    /// A clock whose times libavformat does not wrap
    Own,
    /// A transport stream's clock of 33 bits, whose times libavformat wraps
    TransportStream,
    /// A program stream's clock of 33 bits, whose times libavformat wraps.
    /// mkvmerge counts the frames of a program stream, and so closes a step
    /// of its clock ahead (`StepsAhead`)
    ProgramStream,
    /// An Ogg file's granule positions. ffmpeg times the packets of a page
    /// from the granule position of the page before it
    OggGranules,
}

impl PipedClock {
    /// Whether libavformat wraps the file's times. A time that lies more
    /// than 60 s below the file's first time is moved a period later
    /// (`wrap_timestamp`, `libavformat/demux.c`)
    pub(super) fn wraps(self) -> bool {
        matches!(
            self,
            PipedClock::TransportStream | PipedClock::ProgramStream
        )
    }
}

/// The steps of a program stream's clock ahead. A step of more than a
/// second is closed. The track that shows it first gives its length. Each
/// track is moved back by that length from its own first packet after it.
/// mkvmerge counts the frames of a program stream, and so has no step
pub(super) struct StepsAhead {
    /// Whether a step ahead is closed on each track of the pipe
    held: Vec<bool>,
    /// The latest time of each track of the pipe, in ffmpeg's stream.
    /// `None` ahead of the track's first packet
    latest: Vec<Option<Duration>>,
    /// The DefaultDuration of each track of the pipe, a frame's length
    frames: Vec<Option<Duration>>,
    /// How far the steps of two tracks may differ. It is a frame of the
    /// first picture track, or else the longest frame of the tracks held
    tolerance: Duration,
    /// The nanoseconds each time of the pipe is moved by, ahead of a step
    moved_nanos: i64,
    /// The length of each step the file's tracks showed, in the file's order
    steps: Vec<Duration>,
    /// How many of `steps` each track of the pipe showed
    shown: Vec<usize>,
    /// How far each track of the pipe is moved back. It is the sum of the
    /// steps the track showed
    closed: Vec<Duration>,
    warnings: Vec<String>,
}

impl StepsAhead {
    /// The steps of the tracks of `entries`, the tracks of the pipe of a
    /// file on `clock`, whose times are moved by `moved_nanos`. The tracks
    /// of sound and picture of a program stream are held to them. A frame
    /// of a track is its entry's DefaultDuration
    pub(super) fn new(clock: PipedClock, entries: &[TrackEntry], moved_nanos: i64) -> StepsAhead {
        let track_type = |entry: &TrackEntry| {
            let track_type = entry.child(id::TRACK_TYPE);
            track_type.and_then(|data| read_uint(data).ok())
        };
        let held: Vec<bool> = (entries.iter())
            .map(|entry| {
                clock == PipedClock::ProgramStream
                    && matches!(track_type(entry), Some(VIDEO | AUDIO))
            })
            .collect();
        let frames: Vec<Option<Duration>> =
            entries.iter().map(TrackEntry::default_duration).collect();
        let of_held = (frames.iter().zip(&held)).filter(|(_, held)| **held);
        let longest = of_held.filter_map(|(frame, _)| *frame).max();
        let picture = (entries.iter().zip(&frames))
            .find(|(entry, _)| track_type(entry) == Some(VIDEO))
            .and_then(|(_, frame)| *frame);

        StepsAhead {
            latest: vec![None; held.len()],
            frames,
            tolerance: picture.or(longest).unwrap_or_default(),
            moved_nanos,
            steps: Vec::new(),
            shown: vec![0; held.len()],
            closed: vec![Duration::ZERO; held.len()],
            warnings: Vec::new(),
            held,
        }
    }

    /// Takes `time` as a time of track `place` of the pipe, which the job
    /// names `label`.
    ///
    /// A step of more than a second after the track's latest time closes.
    /// The track's own count puts the packet a frame after its latest. The
    /// first track that shows a step gives its length: the time less where
    /// the count puts the packet. Each later track that shows it is moved by
    /// that length. A step of a second or less is kept, since there the
    /// file's own times hold the tracks in sync.
    ///
    /// A later track's first packet after the step lies off its own count
    /// by its own step less the file's. Where its own step is the shorter,
    /// the packet starts before the block ahead of it ends. It does so by
    /// less than the track's own frame, and by `tolerance` at the most.
    ///
    /// Fails where the track's frame is not known, and where its step
    /// differs from the file's by more than `tolerance`. Fails where the
    /// file's step would put the packet at or before the track's latest
    /// one, since the track's times would then step back
    pub(super) fn record_packet_time(
        &mut self,
        place: usize,
        time: Duration,
        label: &str,
    ) -> Result<(), MuxError> {
        if self.held.get(place) != Some(&true) {
            return Ok(());
        }

        let Some(latest) = self.latest[place] else {
            self.latest[place] = Some(time);
            return Ok(());
        };
        if time <= latest + LONGEST_KEPT_STEP {
            self.latest[place] = Some(latest.max(time));
            return Ok(());
        }

        let failed = |why: String| {
            MuxError::Failed(format!(
                "the source's times of track {label} step {:.3} s ahead after {:.3} s, and {why}",
                (time - latest).as_secs_f64(),
                latest.as_secs_f64()
            ))
        };
        let Some(frame) = self.frames[place] else {
            return Err(failed("the length of its frames is not known".to_owned()));
        };
        let counted = latest + frame;
        let step = time.saturating_sub(counted);
        let shown = self.shown[place];
        let length = match self.steps.get(shown) {
            Some(length) if length.abs_diff(step) > self.tolerance => {
                return Err(failed(format!(
                    "another track steps {:.3} s there",
                    length.as_secs_f64()
                )));
            }
            Some(length) if time.saturating_sub(*length) <= latest => {
                return Err(failed(format!(
                    "the step of {:.3} s that another track shows puts its packet at or before \
                     the one ahead of it",
                    length.as_secs_f64()
                )));
            }
            Some(length) => *length,
            None => {
                let closed = i128::try_from(self.closed[place].as_nanos()).unwrap_or(i128::MAX);
                let at = i128::try_from(counted.as_nanos()).unwrap_or(i128::MAX)
                    + i128::from(self.moved_nanos)
                    - closed;
                self.warnings.push(format!(
                    "the source's times step {:.3} s ahead at {:.3} s, and every track is moved \
                     back by the step",
                    step.as_secs_f64(),
                    at as f64 / 1e9
                ));
                self.steps.push(step);
                step
            }
        };
        self.shown[place] += 1;
        self.closed[place] += length;
        self.latest[place] = Some(time);

        Ok(())
    }

    /// How far each time of the pipe's track at `place` is moved back, in
    /// nanoseconds. It is the sum of the steps the track showed
    pub(super) fn closed_nanos(&self, place: usize) -> i64 {
        let closed = self.closed.get(place).copied().unwrap_or_default();

        i64::try_from(closed.as_nanos()).unwrap_or(i64::MAX)
    }

    /// A warning for each step that was closed
    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }
}
