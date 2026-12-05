use std::path::Path;

use super::MuxError;
use crate::fel::frame_times::read_frame_times;

/// How far a frame's distance from the next frame may lie from a whole
/// number of frames, and still last those frames. The writer of a times
/// file moves the frames' times onto one grid of frames, as far as each
/// time stays in its millisecond (`write_frame_times`)
const FRAME_SLACK_NANOS: u64 = 1_000_000;

/// The time of each frame of a stream, in the order the frames are shown,
/// as the stream's times file lists them
#[derive(Debug)]
pub(super) struct ListedTimes {
    /// In nanoseconds from the output's start. Each lies later than the one
    /// ahead of it
    times: Vec<u64>,
    /// The nanoseconds one frame of the stream lasts. `None` where the
    /// stream does not say
    frame_nanos: Option<u64>,
}

impl ListedTimes {
    /// The times that the times file at `path` lists. Fails where the file
    /// cannot be read, and where a line of it does not read
    pub(super) fn read(path: &Path) -> Result<ListedTimes, MuxError> {
        let times = read_frame_times(path);
        let times = times.map_err(|error| MuxError::FrameTimes(error.to_string()))?;

        Ok(ListedTimes {
            times,
            frame_nanos: None,
        })
    }

    /// The times, of a stream whose frames last `frame_nanos` each
    pub(super) fn lasting(self, frame_nanos: Option<u64>) -> ListedTimes {
        ListedTimes {
            frame_nanos,
            ..self
        }
    }

    /// The time of the frame at `shown` in the order the frames are shown.
    /// Fails past the last time listed
    pub(super) fn time_of(&self, shown: u64) -> Result<u64, MuxError> {
        let listed = usize::try_from(shown)
            .ok()
            .and_then(|at| self.times.get(at));

        listed.copied().ok_or_else(|| {
            MuxError::FrameTimes(format!(
                "the stream holds more frames than the {} its times file lists",
                self.times.len()
            ))
        })
    }

    /// How long the frame at `shown` in the order shown lasts, in
    /// nanoseconds: until the next frame listed, in whole frames where that
    /// lies within `FRAME_SLACK_NANOS` of a whole count of them. The last
    /// frame listed lasts one frame
    pub(super) fn lasts(&self, shown: u64) -> Option<u64> {
        let at = usize::try_from(shown).ok()?;
        let next = at.checked_add(1).and_then(|next| self.times.get(next));
        match (self.times.get(at), next) {
            (Some(time), Some(next)) => Some(whole_frames_or_apart(
                next.saturating_sub(*time),
                self.frame_nanos,
            )),
            _ => self.frame_nanos,
        }
    }

    /// Fails where the stream holds `frames` frames, and its times file
    /// lists another count
    pub(super) fn check_the_count(&self, frames: u64) -> Result<(), MuxError> {
        let listed = self.times.len() as u64;
        if frames == listed {
            return Ok(());
        }

        Err(MuxError::FrameTimes(format!(
            "the times file lists {listed} frames, and the stream holds {frames}"
        )))
    }
}

/// `apart` nanoseconds in whole frames of `frame_nanos`, where it lies
/// within `FRAME_SLACK_NANOS` of a count of them above 0. `apart` as it is
/// otherwise, and where no frame's length is known
pub(super) fn whole_frames_or_apart(apart: u64, frame_nanos: Option<u64>) -> u64 {
    let Some(frame) = frame_nanos.filter(|frame| *frame > 0) else {
        return apart;
    };
    let frames = apart.saturating_add(frame / 2) / frame;
    let on_frames = frames * frame;

    match frames > 0 && on_frames.abs_diff(apart) < FRAME_SLACK_NANOS {
        true => on_frames,
        false => apart,
    }
}
