use std::fs::File;
use std::io::Read;
use std::path::Path;

use muxkit::TrackEntry;

use super::MuxError;
use super::annex_b::AnnexBUnits;
use super::bare_entry::entry_data;
use super::h264_access_units::H264AccessUnits;
use super::h264_record::configuration_record;
use super::h264_syntax::{
    OrderCountType, SEQUENCE_PARAMETER_SET, frames_alone, order_count_type, read_sps, unit_type,
};
use super::nal_stream::{Described, NalStreamTrack};
use crate::probe::H264FirstSps;
use crate::watched::Watch;

/// The CodecID of a track of H.264
const CODEC_ID: &[u8] = b"V_MPEG4/ISO/AVC";

/// The nanoseconds a field lasts where its SPS states no timing, as
/// mkvmerge times such a field
const UNTIMED_FIELD_NANOS: u64 = 20_000_000;

/// The shortest tick of an SPS's timing that mkvmerge takes as a field's
/// duration. A field of a shorter tick lasts `UNTIMED_FIELD_NANOS`
const SHORTEST_FIELD_NANOS: u64 = 5_000;

/// The durations mkvmerge states as a track's DefaultDuration in place of
/// a frame's own, where the two lie less than `NEAR_NANOS` apart: the
/// whole nanoseconds of a frame at 50, 25, 60 and 30 frames a second, and
/// at 1000/1001 of 48, 24, 60 and 30, in the order it tries them
/// (`src/common/xyzvc/es_parser.cpp`) [measured]
const COMMON_FRAME_NANOS: [u64; 8] = [
    20_000_000, 40_000_000, 16_666_666, 33_333_333, 20_854_166, 41_708_333, 16_683_333, 33_366_666,
];

/// The distance under which one of `COMMON_FRAME_NANOS` takes the place of
/// a frame's duration
const NEAR_NANOS: u64 = 20_000;

/// The bytes of a bare H.264 stream's head that the probe looks for the
/// first SPS in. A stream cut ahead of its first keyframe holds its first
/// SPS after a run of frames, megabytes in
const HEAD_BYTES: u64 = 64 << 20;

/// The reader of the bare H.264 stream whose file is `file`, `file_length`
/// bytes long, which `watch` hears. It holds `most_held_bytes` of the
/// stream at the most
pub(super) fn open_bare_h264<'w, 'a>(
    file: File,
    file_length: u64,
    watch: &'w Watch<'a>,
    most_held_bytes: u64,
) -> Result<NalStreamTrack<'w, 'a, H264AccessUnits>, MuxError> {
    let rules = H264AccessUnits::default();

    NalStreamTrack::open(file, file_length, watch, most_held_bytes, rules, described)
}

/// The entry and the spacing of the frames of the stream, of what `rules`
/// read of its first run of frames.
///
/// The SPS of the first keyframe describes the stream, and gives the
/// record's profile and level. The record holds the latest parameter set of
/// each id read ahead of the first keyframe's first slice. Of an id that
/// first comes after it, the record holds the first set read ahead of the
/// second keyframe's first slice. A frame lasts two fields. The frames lie
/// two fields apart, as mkvmerge spaces them [measured]. The
/// DefaultDuration is that frame, or a duration of `COMMON_FRAME_NANOS`
/// near it
fn described(rules: &H264AccessUnits) -> Result<Described, MuxError> {
    let failed = |why: &str| MuxError::Failed(format!("the stream's {why}"));
    let sps =
        (rules.first_keyframe_sps.as_ref()).ok_or_else(|| failed("first keyframe names no SPS"))?;
    let frame_nanos = 2 * field_lasts(sps.field_nanos);
    let record = configuration_record(sps.profile, &rules.record_sets);
    let record =
        record.ok_or_else(|| failed("parameter sets do not fit a configuration record"))?;
    let size = (u64::from(sps.width), u64::from(sps.height));
    let lasts = default_duration(frame_nanos);
    let entry = entry_data(CODEC_ID, &record, size, sps.sample_aspect_ratio, lasts, &[]);

    Ok(Described {
        entry: TrackEntry::from_source(&entry)?,
        spacing: frame_nanos,
        lacks_a_frame_rate: stated_field_nanos(sps.field_nanos).is_none(),
    })
}

/// The nanoseconds a field lasts by its SPS's timing, a tick of which lasts
/// `tick_nanos`. `None` where the SPS states no timing, and where its tick
/// is shorter than `SHORTEST_FIELD_NANOS`
fn stated_field_nanos(tick_nanos: Option<u64>) -> Option<u64> {
    tick_nanos.filter(|nanos| *nanos >= SHORTEST_FIELD_NANOS)
}

/// The nanoseconds a field lasts, as mkvmerge times it, where a tick of its
/// SPS's timing lasts `tick_nanos`. `tick_nanos` is `None` where the SPS
/// states no timing
pub(super) fn field_lasts(tick_nanos: Option<u64>) -> u64 {
    stated_field_nanos(tick_nanos).unwrap_or(UNTIMED_FIELD_NANOS)
}

/// The DefaultDuration mkvmerge states for frames of `frame_nanos`
pub(super) fn default_duration(frame_nanos: u64) -> u64 {
    let nearest = (COMMON_FRAME_NANOS.into_iter())
        .min_by_key(|common| common.abs_diff(frame_nanos))
        .filter(|common| common.abs_diff(frame_nanos) < NEAR_NANOS);

    nearest.unwrap_or(frame_nanos)
}

/// What the first SPS of the bare H.264 stream at `path` says of its
/// pictures. The SPS is looked for in the first `HEAD_BYTES` of the file.
/// `None` where they hold none that reads
pub(crate) fn read_first_sps(path: &Path) -> Option<H264FirstSps> {
    let file = File::open(path).ok()?;
    let mut units = AnnexBUnits::new(file.take(HEAD_BYTES));
    let mut unit = Vec::new();
    loop {
        unit.clear();
        units.next_unit(&mut unit, HEAD_BYTES as usize).ok()??;
        if !unit.is_empty() && unit_type(&unit) == SEQUENCE_PARAMETER_SET {
            break;
        }
    }
    let sps = read_sps(&unit)?;
    let pic_order_cnt_type = match order_count_type(&sps) {
        Some(OrderCountType::Zero { .. }) => 0,
        None => 1,
        Some(OrderCountType::Two { .. }) => 2,
    };

    Some(H264FirstSps {
        pic_order_cnt_type,
        frames_alone: frames_alone(&sps),
    })
}
