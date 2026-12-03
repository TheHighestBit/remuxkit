use muxkit::{BlockAdditionMapping, TrackEntry};

/// `entry`, the entry of the stream at index `stream` in ffmpeg's stream,
/// with the record that `made` holds for the stream, where it holds one.
/// The file declares no record of such a stream, so ffmpeg's entry has
/// none
pub(super) fn with_made_record(
    entry: &mut TrackEntry,
    made: &[(u64, BlockAdditionMapping)],
    stream: u64,
) {
    if let Some((_, record)) = made.iter().find(|(of, _)| *of == stream) {
        entry.add_mapping(record);
    }
}
