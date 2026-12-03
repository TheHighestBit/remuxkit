use std::time::Duration;

use muxkit::ebml::read_uint;
use muxkit::{TrackEntry, id};

use super::MuxError;

/// The longest step ahead between two packets of a track of sound or
/// picture that the read of a program stream keeps. A file with a gap of a
/// second or less keeps its own times, which hold the tracks in sync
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
    /// of its clock ahead
    ProgramStream,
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

/// The latest time of each track of a pipe, where a step of the file's
/// clock ahead fails the read
pub(super) struct StepsAhead {
    /// Whether a step ahead fails each track of the pipe
    held: Vec<bool>,
    /// The latest time of each track of the pipe. `None` ahead of the
    /// track's first packet
    latest: Vec<Option<Duration>>,
}

impl StepsAhead {
    /// The steps of the tracks of `entries`, the tracks of the pipe of a
    /// file on `clock`. The tracks of sound and picture of a program stream
    /// are held to them
    pub(super) fn new(clock: PipedClock, entries: &[TrackEntry]) -> StepsAhead {
        let held: Vec<bool> = (entries.iter())
            .map(|entry| {
                let track_type = entry.child(id::TRACK_TYPE);
                let track_type = track_type.and_then(|data| read_uint(data).ok());
                clock == PipedClock::ProgramStream && matches!(track_type, Some(VIDEO | AUDIO))
            })
            .collect();

        StepsAhead {
            latest: vec![None; held.len()],
            held,
        }
    }

    /// Takes `time` as a time of track `place` of the pipe, which the job
    /// names `label`. Fails where the track is held to its steps, and
    /// `time` lies more than a second after the track's latest time
    pub(super) fn record_packet_time(
        &mut self,
        place: usize,
        time: Duration,
        label: &str,
    ) -> Result<(), MuxError> {
        if self.held.get(place) != Some(&true) {
            return Ok(());
        }

        let Some(latest) = self.latest.get_mut(place) else {
            return Ok(());
        };
        // TODO: close a step of a program stream's clock ahead as mkvmerge
        // does, by the count of the track's frames
        if let Some(before) = *latest
            && time > before + LONGEST_KEPT_STEP
        {
            return Err(MuxError::Failed(format!(
                "the source's times of track {label} step {:.3} s ahead after {:.3} s, and the \
                 muxer keeps no step of more than a second",
                (time - before).as_secs_f64(),
                before.as_secs_f64()
            )));
        }

        *latest = Some(latest.map_or(time, |before| before.max(time)));

        Ok(())
    }
}
