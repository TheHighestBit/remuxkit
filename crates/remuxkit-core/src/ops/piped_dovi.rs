use dolby_vision::rpu::rpu_data_header::RpuDataHeader;
use muxkit::BlockAdditionMapping;

use super::remux_refusals::PipedFileRefusal;
use crate::dovi::ConfigurationRecord;
use crate::probe::{ContainerInfo, FfprobeValue, MediaInfo, Mismatch, Track, VideoTrack, member};
use crate::spec::{RemuxSpec, VideoCodec};

/// The side data in which ffprobe prints what the RPU of a frame says
const RPU_SIDE_DATA: &str = "Dolby Vision Metadata";

/// The codec ffprobe names HEVC by
const HEVC: &str = "hevc";

/// The profiles of the records made of a track's first RPU. Each holds a
/// base layer and its RPUs in one track. A record of profile 4 or 7 names
/// an enhancement layer too. mkvmerge writes that layer's configuration
/// beside such a record, from the layer's own parameter sets [measured]
const ONE_LAYER_PROFILES: [u8; 2] = [5, 8];

/// The profile the first RPU of `video` names, as ffprobe printed the RPU
/// of the track's first frame. The profile follows from the RPU's header,
/// as mkvmerge names it [measured]. `None` where ffprobe printed no RPU, or
/// one without a field the profile follows from
pub(super) fn first_rpu_profile(video: &VideoTrack) -> Option<u8> {
    let frame = video.bitstream.as_ref()?.ffprobe_frame.as_deref()?;
    let scalar = |members, key| match member(members, key)? {
        FfprobeValue::Scalar(value) => Some(value),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => None,
    };
    let FfprobeValue::Array(side_data) = member(frame, "side_data_list")? else {
        return None;
    };
    let rpu = side_data.iter().find_map(|side_data| match side_data {
        FfprobeValue::Object(members) => {
            let kind = scalar(members, "side_data_type")?.as_str()?;
            (kind == RPU_SIDE_DATA).then_some(members)
        }
        FfprobeValue::Scalar(_) | FfprobeValue::Array(_) => None,
    })?;
    let number = |key| scalar(rpu, key)?.as_u64();
    let header = RpuDataHeader {
        vdr_rpu_profile: u8::try_from(number("vdr_rpu_profile")?).ok()?,
        bl_video_full_range_flag: number("bl_video_full_range_flag")? != 0,
        vdr_bit_depth_minus8: number("vdr_bit_depth")?.checked_sub(8)?,
        el_spatial_resampling_filter_flag: number("el_spatial_resampling_filter_flag")? != 0,
        disable_residual_flag: number("disable_residual_flag")? != 0,
        ..RpuDataHeader::default()
    };

    Some(header.get_dovi_profile()).filter(|profile| *profile != 0)
}

/// Whether the probe found Dolby Vision RPUs in the frames of `video`, a
/// track of the file of `container`, and the file declares no record of
/// them
fn rpus_without_a_record(video: &VideoTrack, container: &ContainerInfo) -> bool {
    let mismatches = video.mismatches(container);

    mismatches.contains(&Mismatch::RpuWithoutConfigRecord)
}

/// The record mkvmerge makes of the first RPU of `video`, a track of HEVC
/// whose RPUs the file of `container` declares no record of. `None` for a
/// track that needs none, and for one whose first RPU names no profile of
/// one layer
fn record_made_of_rpus(
    video: &VideoTrack,
    container: &ContainerInfo,
) -> Option<ConfigurationRecord> {
    let hevc = video.common.codec == HEVC;
    if !hevc || !rpus_without_a_record(video, container) {
        return None;
    }

    let profile = first_rpu_profile(video).filter(|profile| ONE_LAYER_PROFILES.contains(profile));

    profile.map(|profile| ConfigurationRecord::new(profile, VideoCodec::Hevc, video))
}

/// Why ffmpeg's pipe does not carry the file of `container`, `kind` in
/// words, for `video`, one of its picture tracks: the track's RPUs need a
/// record that the file does not declare and that is not made of its first
/// RPU. `None` for a track whose RPUs need none, or have one
pub(super) fn record_refusal(
    video: &VideoTrack,
    container: &ContainerInfo,
    kind: &'static str,
) -> Option<PipedFileRefusal> {
    let not_made =
        rpus_without_a_record(video, container) && record_made_of_rpus(video, container).is_none();

    not_made.then(|| PipedFileRefusal::DolbyVisionWithoutRecord {
        kind,
        profile: first_rpu_profile(video),
    })
}

/// The record mkvmerge makes of the first RPU of each picture track that
/// `spec` keeps of `source`, the file of `probe`, where the file declares
/// none. By the track's stream index
pub(super) fn records_made_of_rpus(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
) -> Vec<(u64, BlockAdditionMapping)> {
    let kept = spec.tracks.iter().filter(|track| track.source == source);
    let of_picture = |id: u64| {
        probe.tracks.iter().find_map(|track| match track {
            Track::Video(video) if u64::from(video.common.index) == id => Some(video.as_ref()),
            _ => None,
        })
    };
    let made = kept.filter_map(|track| {
        let record = record_made_of_rpus(of_picture(track.id)?, &probe.container)?;
        Some((track.id, record.mapping()))
    });

    made.collect()
}
