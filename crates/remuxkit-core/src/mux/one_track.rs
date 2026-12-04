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
}
