use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;

use muxkit::{BlockAdditionMapping, TrackEntry};

use super::MuxError;
use super::hevc_access_units::HevcAccessUnits;
use super::hevc_record::{configuration_record, enhancement_layer_mapping, entry_data};
use super::hevc_syntax::SpsFacts;
use super::listed_times::ListedTimes;
use super::nal_stream::{Described, NalStreamTrack};
use crate::watched::Watch;

/// The nanoseconds a frame lasts where its SPS states no timing, as
/// mkvmerge times such a frame
pub(crate) const UNTIMED_FRAME_NANOS: u64 = 40_000_000;

/// A bare HEVC stream that remuxkit's framer reads
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BareHevc {
    pub(crate) path: PathBuf,
    /// The Dolby Vision record of each profile that the framer writes one
    /// of, by the profile. The track takes the one of the profile of the
    /// stream's first RPU that reads
    pub(crate) dolby_vision_records: BTreeMap<u8, BlockAdditionMapping>,
    /// The times file of the stream's frames. `None` times each frame by
    /// its place in the order the frames are shown
    pub(crate) times: Option<PathBuf>,
}

/// The reader of the bare HEVC stream `stream`, whose file is `file`,
/// `file_length` bytes long, which `watch` hears. It holds
/// `most_held_bytes` of the stream at the most. The stream's times file is
/// read whole ahead of the stream
pub(super) fn open_bare_hevc<'w, 'a>(
    file: File,
    file_length: u64,
    watch: &'w Watch<'a>,
    most_held_bytes: u64,
    stream: &BareHevc,
) -> Result<NalStreamTrack<'w, 'a, HevcAccessUnits>, MuxError> {
    let times = stream.times.as_deref().map(ListedTimes::read).transpose()?;
    let rules = HevcAccessUnits::default();
    let described = |rules: &HevcAccessUnits| described(rules, stream);
    let track = NalStreamTrack::open(file, file_length, watch, most_held_bytes, rules, described)?;

    Ok(match times {
        Some(times) => track.timed_by(times),
        None => track,
    })
}

/// The entry and the spacing of the frames of `stream`, of what `rules`
/// read of its first run of frames.
///
/// The SPS of the first keyframe describes the stream, and gives the
/// record's fields. The record holds the latest parameter set of each id
/// read ahead of the second keyframe's first slice. A frame lasts a tick of
/// the SPS's timing, and 40 ms where it states none. That is the
/// DefaultDuration. The frames lie twice half that duration apart, the half
/// cut to a whole nanosecond, as mkvmerge spaces them [measured]. The
/// record of a Dolby Vision enhancement layer goes beside the Dolby Vision
/// record, where the layer's units give one
fn described(rules: &HevcAccessUnits, stream: &BareHevc) -> Result<Described, MuxError> {
    let failed = |why: &str| MuxError::Failed(format!("the stream's {why}"));
    let sps =
        (rules.first_keyframe_sps.as_ref()).ok_or_else(|| failed("first keyframe names no SPS"))?;
    let frame_nanos = frame_lasts(sps);
    let user_data: Vec<_> = rules.user_data.values().collect();
    let record = configuration_record(sps, &rules.sets, &user_data);
    let record =
        record.ok_or_else(|| failed("parameter sets do not fit a configuration record"))?;

    let mut mappings = Vec::new();
    if let Some(profile) = rules.rpu_profile {
        let dolby_vision = stream.dolby_vision_records.get(&profile).ok_or_else(|| {
            failed(&format!(
                "first RPU names Dolby Vision profile {profile}, of which remuxkit writes no \
                 record"
            ))
        })?;
        mappings.push(dolby_vision.clone());
        let user_data: Vec<_> = rules.layer_user_data.values().collect();
        mappings.extend(enhancement_layer_mapping(&rules.layer_sets, &user_data));
    }
    let entry = entry_data(&record, sps, frame_nanos, &mappings);

    Ok(Described {
        entry: TrackEntry::from_source(&entry)?,
        spacing: 2 * (frame_nanos / 2),
        // a times file places each frame, whatever the stream states
        lacks_a_frame_rate: sps.frame_nanos.is_none() && stream.times.is_none(),
    })
}

/// The nanoseconds a frame of `sps` lasts, as mkvmerge times it
pub(super) fn frame_lasts(sps: &SpsFacts) -> u64 {
    sps.frame_nanos.unwrap_or(UNTIMED_FRAME_NANOS)
}
