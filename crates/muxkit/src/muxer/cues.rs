use crate::ebml::{write_element, write_uint};
use crate::id;

/// One cue point: a block a player can seek to
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cue {
    /// The block's time, in ticks
    pub(super) time: u64,
    pub(super) track: u64,
    /// Where the block's cluster starts, from the start of the Segment's
    /// data
    pub(super) cluster: u64,
    /// Where the block starts, from the start of its cluster's data
    pub(super) relative: u64,
    /// CueDuration, in ticks
    pub(super) duration: Option<u64>,
    /// Where the block's CodecState starts, from the start of the
    /// Segment's data
    pub(super) codec_state: Option<u64>,
}

/// The Cues of `cues`: one CuePoint a cue, by time and then by track.
/// Writes nothing for no cue, since Cues holds one CuePoint at least (RFC
/// 9559, 5.1.5.1). Returns whether it wrote
pub(super) fn write_cues(out: &mut Vec<u8>, cues: &mut [Cue]) -> bool {
    if cues.is_empty() {
        return false;
    }

    // cue points come in file order, which is close to the order of their
    // times
    cues.sort_by_key(|cue| (cue.time, cue.track));
    let mut points = Vec::with_capacity(cues.len() * 24);
    let mut positions = Vec::with_capacity(32);
    let mut point = Vec::with_capacity(40);
    for cue in cues.iter() {
        positions.clear();
        write_uint(&mut positions, id::CUE_TRACK, cue.track);
        write_uint(&mut positions, id::CUE_CLUSTER_POSITION, cue.cluster);
        write_uint(&mut positions, id::CUE_RELATIVE_POSITION, cue.relative);
        if let Some(duration) = cue.duration {
            write_uint(&mut positions, id::CUE_DURATION, duration);
        }
        if let Some(state) = cue.codec_state {
            write_uint(&mut positions, id::CUE_CODEC_STATE, state);
        }

        point.clear();
        write_uint(&mut point, id::CUE_TIME, cue.time);
        write_element(&mut point, id::CUE_TRACK_POSITIONS, &positions);
        write_element(&mut points, id::CUE_POINT, &point);
    }
    write_element(out, id::CUES, &points);

    true
}
