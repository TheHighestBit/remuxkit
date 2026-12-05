use std::collections::BTreeMap;
use std::path::Path;

use crate::dovi::ConfigurationRecord;
use crate::mux::{BareHevc, UNTIMED_FRAME_NANOS};
use crate::probe::{MediaInfo, Track, TrackHeader, VideoTrack};
use crate::spec::VideoCodec;

/// The name ffprobe gives HEVC
const HEVC: &str = "hevc";

/// The Dolby Vision profiles whose record the framer writes as mkvmerge
/// writes it [measured]. Profiles 5 and 8 hold one layer. Profile 7 holds
/// its enhancement layer in units of type 63
const RECORDED_PROFILES: [u8; 3] = [5, 7, 8];

/// The one track of `probe`, where it is a picture of HEVC
fn hevc_track(probe: &MediaInfo) -> Option<&VideoTrack> {
    match &probe.tracks[..] {
        [Track::Video(video)] if video.common.codec == HEVC => Some(video),
        _ => None,
    }
}

/// Whether remuxkit's framer reads the file of `probe`: a bare HEVC stream
/// of one track of HEVC. A stream whose first RPU names a profile of
/// Dolby Vision that the framer writes no record of keeps mkvmerge
pub(super) fn reads_file(probe: &MediaInfo) -> bool {
    let video = hevc_track(probe).filter(|_| probe.container.is_hevc_stream());
    let recorded = |video: &VideoTrack| {
        let profile = video.rpu.map(|rpu| rpu.profile);
        profile.is_none_or(|profile| RECORDED_PROFILES.contains(&profile))
    };

    video.is_some_and(recorded)
}

/// `video`, the track of a bare HEVC stream, with the frame duration the
/// framer times it by: the one the probe reads of the first SPS's timing,
/// or 40 ms. ffprobe gives a stream that states no timing a frame rate of
/// 1200000
pub(super) fn timed_as_framed(video: &VideoTrack) -> VideoTrack {
    let header = video.header.clone().unwrap_or_default();
    let frame_nanos = header.default_duration.unwrap_or(UNTIMED_FRAME_NANOS);

    VideoTrack {
        header: Some(TrackHeader {
            default_duration: Some(frame_nanos),
            ..header
        }),
        ..video.clone()
    }
}

/// The bare HEVC stream at `path`, the file of `probe`, as the mux reads it.
/// The stream gets the record mkvmerge makes of RPUs of each profile the
/// framer writes, whether the probe read an RPU or not. The framer takes
/// the one its first RPU names. A record's level counts the frames by the
/// duration the framer times them by (`timed_as_framed`)
pub(super) fn bare_hevc(probe: &MediaInfo, path: &Path) -> BareHevc {
    let records = hevc_track(probe).map(|video| {
        let timed = timed_as_framed(video);
        let record = |profile| ConfigurationRecord::new(profile, VideoCodec::Hevc, &timed);
        let records = RECORDED_PROFILES.map(|profile| (profile, record(profile).mapping()));

        BTreeMap::from(records)
    });

    BareHevc {
        path: path.to_owned(),
        dolby_vision_records: records.unwrap_or_default(),
        times: None,
    }
}
