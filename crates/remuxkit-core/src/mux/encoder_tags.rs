use muxkit::ebml::{write_element, write_uint};
use muxkit::{Tags, id};

/// The tag that holds the settings a track was encoded with
/// (`matroska-tags`, 2.3.6)
const ENCODER_SETTINGS: &str = "ENCODER_SETTINGS";

/// The tags that describe what encoded a track. On a track the job
/// encodes, the source's describe the stream the encode read
pub(super) const OF_THE_ENCODER: [&str; 2] = ["ENCODER", ENCODER_SETTINGS];

/// The TargetTypeValue of the Tag that muxkit writes a track's statistics
/// into
const STATISTICS_TARGET_TYPE_VALUE: u64 = 50;

/// A Tag of the track whose TrackUID is `uid`, with `settings` as its
/// ENCODER_SETTINGS. Its Targets are those of a track's statistics, so
/// the muxer writes the statistics into the same Tag
pub(super) fn settings_tag(uid: u64, settings: &str) -> Result<Tags, muxkit::Error> {
    let mut targets = Vec::new();
    write_uint(
        &mut targets,
        id::TARGET_TYPE_VALUE,
        STATISTICS_TARGET_TYPE_VALUE,
    );
    write_uint(&mut targets, id::TAG_TRACK_UID, uid);
    let mut simple_tag = Vec::new();
    write_element(&mut simple_tag, id::TAG_NAME, ENCODER_SETTINGS.as_bytes());
    write_element(&mut simple_tag, id::TAG_STRING, settings.as_bytes());
    let mut tag = Vec::new();
    write_element(&mut tag, id::TARGETS, &targets);
    write_element(&mut tag, id::SIMPLE_TAG, &simple_tag);
    let mut tags = Vec::new();
    write_element(&mut tags, id::TAG, &tag);

    Tags::from_source(&tags)
}
