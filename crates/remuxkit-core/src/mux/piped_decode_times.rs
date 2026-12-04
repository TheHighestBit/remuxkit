use std::time::Duration;

use muxkit::{TrackEntry, id};

use super::MuxError;

/// The CodecID ffmpeg's Matroska muxer gives a picture that has no CodecID
/// of its own. It writes each block of such a track at the time its frame
/// is decoded at (`write_dts`, `libavformat/matroskaenc.c`). VC-1 is one
const AT_DECODE_TIMES: &[u8] = b"V_MS/VFW/FOURCC";

/// Which tracks of a pipe ffmpeg writes at the times their frames are
/// decoded at, by the track's place in the pipe
pub(super) struct DecodeTimes {
    at_decode_times: Vec<bool>,
    /// The time of the latest packet of each track of the pipe
    latest: Vec<Option<Duration>>,
}

impl DecodeTimes {
    /// The tracks of `entries`, the entries of a pipe's tracks
    pub(super) fn new(entries: &[TrackEntry]) -> DecodeTimes {
        let codec_id = |entry: &TrackEntry| {
            let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
            let end = codec_id.iter().rposition(|byte| *byte != 0);

            codec_id[..end.map_or(0, |end| end + 1)] == *AT_DECODE_TIMES
        };

        DecodeTimes {
            at_decode_times: entries.iter().map(codec_id).collect(),
            latest: vec![None; entries.len()],
        }
    }

    /// `time` of the pipe's track at `place`, moved by `moved_nanos`.
    ///
    /// A time the move puts before 0 is `None`, and the packet is left out.
    /// A track at decode times has its packet at 0 there. mkvmerge writes
    /// each frame of VC-1 at its decode time less the file's earliest
    /// presentation time, and at 0 where that lies before 0 [measured]. A
    /// frame decoded ahead of the file's start is shown after it
    pub(super) fn moved(&self, place: usize, time: Duration, moved_nanos: i64) -> Option<Duration> {
        let nanos = i128::try_from(time.as_nanos()).ok()? + i128::from(moved_nanos);
        let at_decode_times = self.at_decode_times.get(place) == Some(&true);
        let nanos = match at_decode_times {
            true => nanos.max(0),
            false => nanos,
        };

        u64::try_from(nanos).ok().map(Duration::from_nanos)
    }

    /// Takes `time`, the time of the next packet of the pipe's track at
    /// `place` in ffmpeg's stream, which the job names `label`.
    ///
    /// Fails where the track is at decode times and `time` is not after the
    /// time of the packet before it. Each frame is decoded after the one
    /// before (ISO/IEC 13818-1, 2.4.3.7). ffmpeg makes a VC-1 frame's decode
    /// time up where its PES packet states none. It takes the presentation
    /// time of the frame before. The first two frames then lie at one time,
    /// and each later frame one frame before mkvmerge has it [measured]
    // TODO: a VC-1 track whose PES packets state no decode time, once the
    // read has each frame's presentation time
    pub(super) fn record_packet_time(
        &mut self,
        place: usize,
        time: Duration,
        label: &str,
    ) -> Result<(), MuxError> {
        if self.at_decode_times.get(place) != Some(&true) {
            return Ok(());
        }

        let Some(latest) = self.latest.get_mut(place) else {
            return Ok(());
        };
        if let Some(before) = latest.filter(|before| time <= *before) {
            return Err(MuxError::Failed(format!(
                "ffmpeg's stream has two frames of track {label} at one decode time, {:.3} s. \
                 ffmpeg makes a VC-1 frame's decode time up where the source states none",
                before.as_secs_f64()
            )));
        }

        *latest = Some(time);

        Ok(())
    }
}
