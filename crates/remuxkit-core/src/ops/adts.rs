use crate::probe::{MediaInfo, TrackKind};
use crate::spec::RemuxSpec;

/// The name ffprobe gives a bare file of AAC in ADTS. LATM is `loas`
const FORMAT: &str = "aac";

/// The name ffprobe gives AAC in ADTS
const CODEC: &str = "aac";

/// The name ffprobe gives a transport stream
const TRANSPORT_STREAM: &str = "mpegts";

/// Whether remuxkit's ADTS reader reads the file of `probe`: a bare file of
/// one track of AAC in ADTS
pub(super) fn reads_file(probe: &MediaInfo) -> bool {
    let named = probe.container.format.as_deref() == Some(FORMAT);
    let [track] = &probe.tracks[..] else {
        return false;
    };

    named && track.common().is_some_and(|common| common.codec == CODEC)
}

/// Whether ffmpeg writes the tracks `spec` keeps of `source`, the file of
/// `probe`, to a scratch file for the muxer. It does for a transport stream
/// with a kept track of AAC in ADTS. ffmpeg's Matroska muxer takes the
/// track's configuration from its first packet, and writes it into the
/// file's head once it has it. On a pipe that head is gone
pub(super) fn written_through_scratch(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> bool {
    let names = probe.container.format.as_deref().unwrap_or_default();
    let transport_stream = names.split(',').any(|name| name == TRANSPORT_STREAM);
    let kept = spec.tracks.iter().filter(|track| track.source == source);
    let of_adts = |id: u64| {
        let track = probe.track(id);
        track.is_some_and(|(kind, common)| kind == TrackKind::Audio && common.codec == CODEC)
    };

    transport_stream && kept.map(|track| track.id).any(of_adts)
}
