use std::time::Duration;

use muxkit::{Packet, TrackEntry};

use super::MuxError;

/// A reader of remuxkit's own of a file that holds one track. The mux takes
/// the track by the number 0
pub(super) trait OneTrackFile {
    fn entry(&self) -> &TrackEntry;

    fn file_length(&self) -> u64;

    /// The time of the packet `next_packet` gives next. `None` at the
    /// file's end
    fn next_time(&mut self) -> Result<Option<Duration>, MuxError>;

    /// `None` at the file's end
    fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError>;

    /// What the read met and went on from
    fn take_warnings(&mut self) -> Vec<String>;

    /// The frames of the file that the reader leaves out ahead of every
    /// frame it gives, all shown ahead of those it gives
    fn frames_left_out_at_its_start(&self) -> u64 {
        0
    }

    /// The frame rate of an IVF file's header, a numerator and a
    /// denominator. `None` for a file of another kind
    fn ivf_rate(&self) -> Option<(u32, u32)> {
        None
    }

    /// Whether the reader left a frame out past the file's start, where the
    /// file ends inside it. A frame left out at the file's end may be shown
    /// ahead of others
    fn left_a_frame_out_past_its_start(&self) -> bool {
        false
    }
}
