use std::path::Path;

use super::types::{
    AudioTrack, DvProfile, ExtendedSurround, HdrFormat, Mismatch, Rational, VideoTrack,
};
use crate::changes;
use crate::spec::default_layout;

impl std::fmt::Display for HdrFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HdrFormat::Sdr => f.write_str("SDR"),
            HdrFormat::Hdr10 => f.write_str("HDR10"),
            HdrFormat::Hdr10Plus => f.write_str("HDR10+"),
            HdrFormat::DolbyVision(p) => write!(f, "Dolby Vision {p}"),
        }
    }
}

impl std::fmt::Display for DvProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DvProfile::P5 => f.write_str("P5"),
            DvProfile::P7 => f.write_str("P7"),
            DvProfile::P8 { compat_id } => {
                write!(f, "P8.{compat_id}{}", compatible_with(*compat_id))
            }
            DvProfile::P10 { compat_id } => {
                write!(f, "P10.{compat_id}{}", compatible_with(*compat_id))
            }
            DvProfile::Other(p) => write!(f, "P{p}"),
        }
    }
}

/// What a base layer of the compatibility id `compat_id` plays as without
/// Dolby Vision, such as ` (HDR10 compatible)`. Empty for an id that
/// names nothing
fn compatible_with(compat_id: u8) -> &'static str {
    match compat_id {
        1 | 6 => " (HDR10 compatible)",
        2 => " (SDR compatible)",
        4 => " (HLG compatible)",
        _ => "",
    }
}

impl std::fmt::Display for ExtendedSurround {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtendedSurround::DtsEs => f.write_str("ES"),
            ExtendedSurround::SurroundEx => f.write_str("EX"),
        }
    }
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mismatch::DvDeclaredButNoRpu => {
                f.write_str("DV config record declared, but no RPUs found in the bitstream")
            }
            Mismatch::RpuWithoutConfigRecord => {
                f.write_str("DV RPUs found in the bitstream, but no config record declared")
            }
            Mismatch::Hdr10MetadataOnlyInContainer => {
                f.write_str("HDR10 metadata exists only at container level; may be lost on remux")
            }
            Mismatch::ColorDisagrees {
                field,
                declared,
                bitstream,
            } => write!(
                f,
                "color {field} declared as {declared}, but bitstream says {bitstream}"
            ),
        }
    }
}

/// "23.976", "25" — trailing zeros trimmed
pub fn format_fps(r: Rational) -> String {
    let fps = format!("{:.3}", r.num as f64 / r.den as f64);
    fps.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// "48 kHz", "44.1 kHz"
pub fn format_khz(hz: u32) -> String {
    if hz.is_multiple_of(1000) {
        format!("{} kHz", hz / 1000)
    } else {
        format!("{:.1} kHz", hz as f64 / 1000.0)
    }
}

/// "11 objects + LFE bed", "11 objects"
pub fn format_atmos_mix(objects: Option<u32>, bed: Option<&str>) -> Option<String> {
    let parts: Vec<String> = [
        objects.map(|n| format!("{n} objects")),
        bed.map(|b| format!("{b} bed")),
    ]
    .into_iter()
    .flatten()
    .collect();

    (!parts.is_empty()).then(|| parts.join(" + "))
}

/// "3:09:31" — rounded to whole seconds
pub fn format_duration(secs: f64) -> String {
    let total = secs.round() as u64;
    format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
}

/// Where a chapter starts, as "1:02:03.456". The time is cut to its
/// millisecond
pub fn format_chapter_time(nanos: u64) -> String {
    let millis = nanos / 1_000_000;
    let seconds = millis / 1000;

    format!(
        "{}:{:02}:{:02}.{:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        millis % 1000
    )
}

/// The file's name, or the whole path when it has none
pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// "31.9 GiB", "4.2 MiB", "29 B"
pub fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    match b {
        _ if b >= 1024f64.powi(3) => format!("{:.1} GiB", b / 1024f64.powi(3)),
        _ if b >= 1024f64.powi(2) => format!("{:.1} MiB", b / 1024f64.powi(2)),
        _ if b >= 1024.0 => format!("{:.1} KiB", b / 1024.0),
        _ => format!("{bytes} B"),
    }
}

/// "14.2–19.0 MiB", "980.0 KiB–1.2 MiB", or "14.2 MiB" for two sizes that
/// read the same
pub fn format_size_range(smallest: u64, largest: u64) -> String {
    let (from, to) = (format_size(smallest), format_size(largest));
    if from == to {
        return to;
    }

    // the unit is said once where both have it
    let unit = |size: &str| size.split_once(' ').map(|(_, unit)| unit.to_owned());
    match from.split_once(' ') {
        Some((number, _)) if unit(&from) == unit(&to) => format!("{number}–{to}"),
        _ => format!("{from}–{to}"),
    }
}

/// "24.2 Mb/s", "448 kb/s" (rounded), "386 b/s"
pub fn format_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1e6)
    } else if bps >= 1000 {
        format!("{} kb/s", (bps + 500) / 1000)
    } else {
        format!("{bps} b/s")
    }
}

/// The size class of the track's picture (`size_class`)
pub fn resolution_class(v: &VideoTrack) -> String {
    size_class(v.width, v.height)
}

/// "4K", "1080p", "720p", or the height of a smaller picture as in "576p"
pub fn size_class(width: u32, height: u32) -> String {
    match (width, height) {
        (w, h) if w >= 3800 || h >= 2100 => "4K".to_owned(),
        (w, h) if w >= 1900 || h >= 1060 => "1080p".to_owned(),
        (w, h) if w >= 1260 || h >= 700 => "720p".to_owned(),
        (_, h) => format!("{h}p"),
    }
}

/// "HDR10", "HDR10+", or "DV P7 FEL" with the enhancement layer the track's
/// first RPU describes. `None` for SDR
pub fn hdr_label(v: &VideoTrack) -> Option<String> {
    match v.hdr {
        HdrFormat::Sdr => None,
        HdrFormat::Hdr10 | HdrFormat::Hdr10Plus => Some(v.hdr.to_string()),
        HdrFormat::DolbyVision(profile) => {
            let layer = v.rpu.and_then(|rpu| rpu.enhancement);
            Some(format!("DV {}", changes::profile_and_layer(profile, layer)))
        }
    }
}

/// "DTS-HD MA", "TrueHD"
pub fn audio_format(a: &AudioTrack) -> &str {
    match (a.common.codec.as_str(), a.profile.as_deref()) {
        ("dts", Some(profile)) => profile,
        (codec, _) => codec_label(codec),
    }
}

/// "5.1(side)", or "6ch" when ffprobe only counted
pub fn layout(a: &AudioTrack) -> Option<String> {
    match (&a.channel_layout, a.channels) {
        (Some(l), _) => Some(l.clone()),
        (None, Some(n)) => Some(format!("{n}ch")),
        (None, None) => None,
    }
}

/// "7.1", "5.1", "2.0", or "9ch" for a count without a usual layout
pub fn channels_label(channels: u32) -> String {
    match default_layout(channels) {
        Some(layout) => short_layout(layout),
        None => format!("{channels}ch"),
    }
}

/// "5.1(side)" → "5.1"
pub fn short_layout(layout: &str) -> String {
    match layout.split('(').next().unwrap_or(layout) {
        "stereo" => "2.0".to_owned(),
        "mono" => "1.0".to_owned(),
        short => short.to_owned(),
    }
}

/// ffprobe codec names as people write them; unknown ones pass through
pub fn codec_label(codec: &str) -> &str {
    match codec {
        "hevc" => "HEVC",
        "h264" => "H.264",
        "av1" => "AV1",
        "vp9" => "VP9",
        "vp8" => "VP8",
        "mpeg2video" => "MPEG-2",
        "mpeg4" => "MPEG-4",
        "vc1" => "VC-1",
        "truehd" => "TrueHD",
        "mlp" => "MLP",
        "dts" => "DTS",
        "eac3" => "E-AC-3",
        "ac3" => "AC-3",
        "aac" => "AAC",
        "flac" => "FLAC",
        "opus" => "Opus",
        "vorbis" => "Vorbis",
        "mp3" => "MP3",
        "mp2" => "MP2",
        pcm if pcm.starts_with("pcm_") => "PCM",
        "hdmv_pgs_subtitle" => "PGS",
        "subrip" => "SRT",
        "ass" => "ASS",
        "ssa" => "SSA",
        "webvtt" => "WebVTT",
        "dvd_subtitle" => "VobSub",
        "dvb_subtitle" => "DVB",
        "mov_text" => "tx3g",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Track;
    use crate::testing::{audio, video};

    #[test]
    fn hdr_labels() {
        let cases: &[(HdrFormat, &str)] = &[
            (HdrFormat::Sdr, "SDR"),
            (HdrFormat::Hdr10, "HDR10"),
            (HdrFormat::Hdr10Plus, "HDR10+"),
            (HdrFormat::DolbyVision(DvProfile::P5), "Dolby Vision P5"),
            (HdrFormat::DolbyVision(DvProfile::P7), "Dolby Vision P7"),
            (
                HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }),
                "Dolby Vision P8.1 (HDR10 compatible)",
            ),
            (
                HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 2 }),
                "Dolby Vision P8.2 (SDR compatible)",
            ),
            (
                HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 3 }),
                "Dolby Vision P8.3",
            ),
            (
                HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 4 }),
                "Dolby Vision P8.4 (HLG compatible)",
            ),
            (
                HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 }),
                "Dolby Vision P10.1 (HDR10 compatible)",
            ),
            (
                HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 0 }),
                "Dolby Vision P10.0",
            ),
            (
                HdrFormat::DolbyVision(DvProfile::Other(4)),
                "Dolby Vision P4",
            ),
        ];

        for (hdr, expected) in cases {
            assert_eq!(hdr.to_string(), *expected);
        }
    }

    #[test]
    fn mismatch_labels() {
        assert_eq!(
            Mismatch::DvDeclaredButNoRpu.to_string(),
            "DV config record declared, but no RPUs found in the bitstream"
        );
        assert_eq!(
            Mismatch::ColorDisagrees {
                field: "transfer",
                declared: "bt709".to_owned(),
                bitstream: "smpte2084".to_owned(),
            }
            .to_string(),
            "color transfer declared as bt709, but bitstream says smpte2084"
        );
    }

    #[test]
    fn formats_fps() {
        assert_eq!(format_fps("24000/1001".parse().unwrap()), "23.976");
        assert_eq!(format_fps("25".parse().unwrap()), "25");
        assert_eq!(format_fps("30000/1001".parse().unwrap()), "29.97");
    }

    #[test]
    fn formats_khz() {
        assert_eq!(format_khz(48_000), "48 kHz");
        assert_eq!(format_khz(44_100), "44.1 kHz");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(11371.463), "3:09:31");
        assert_eq!(format_duration(59.6), "0:01:00");
        assert_eq!(format_duration(0.0), "0:00:00");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(34_215_479_539), "31.9 GiB");
        assert_eq!(format_size(4_400_000), "4.2 MiB");
        assert_eq!(format_size(2_048), "2.0 KiB");
        assert_eq!(format_size(29), "29 B");
    }

    #[test]
    fn formats_size_ranges() {
        let mib = 1 << 20;
        assert_eq!(format_size_range(14 * mib, 19 * mib), "14.0–19.0 MiB");
        assert_eq!(format_size_range(1000 << 10, 2 * mib), "1000.0 KiB–2.0 MiB");
        assert_eq!(format_size_range(14 * mib, 14 * mib + 1), "14.0 MiB");
    }

    #[test]
    fn formats_bitrates() {
        assert_eq!(format_bitrate(24_189_987), "24.2 Mb/s");
        assert_eq!(format_bitrate(448_000), "448 kb/s");
        assert_eq!(format_bitrate(447_999), "448 kb/s", "rounds, not truncates");
        assert_eq!(format_bitrate(999_999), "1000 kb/s");
        assert_eq!(format_bitrate(386), "386 b/s");
    }

    #[test]
    fn a_pictures_size_class_goes_by_its_width_or_its_height() {
        let class = |width, height| {
            let Track::Video(mut track) = video(0) else {
                unreachable!("a video track");
            };
            (track.width, track.height) = (width, height);
            resolution_class(&track)
        };

        // a wide picture has lost its bars, and a narrow one its sides
        for (width, height, name) in [
            (3840, 1600, "4K"),
            (2880, 2160, "4K"),
            (1920, 800, "1080p"),
            (1440, 1080, "1080p"),
            (1280, 536, "720p"),
            (720, 576, "576p"),
        ] {
            assert_eq!(class(width, height), name, "of {width}x{height}");
        }
    }

    #[test]
    fn a_sound_track_is_named_by_its_profile_and_its_layout() {
        let Track::Audio(mut track) = audio(0) else {
            unreachable!("an audio track");
        };
        track.common.codec = "dts".to_owned();
        assert_eq!(audio_format(&track), "DTS");
        track.profile = Some("DTS-HD MA".to_owned());
        assert_eq!(audio_format(&track), "DTS-HD MA");

        track.channels = Some(6);
        assert_eq!(layout(&track).as_deref(), Some("6ch"));
        track.channel_layout = Some("5.1(side)".to_owned());
        assert_eq!(layout(&track).as_deref(), Some("5.1(side)"));
        assert_eq!(short_layout("5.1(side)"), "5.1");
        assert_eq!(short_layout("stereo"), "2.0");
        assert_eq!(channels_label(6), "5.1");
        assert_eq!(channels_label(9), "9ch");
    }
}
