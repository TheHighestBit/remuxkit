use std::path::Path;

use super::types::{DvProfile, ExtendedSurround, HdrFormat, Mismatch, Rational};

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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn formats_bitrates() {
        assert_eq!(format_bitrate(24_189_987), "24.2 Mb/s");
        assert_eq!(format_bitrate(448_000), "448 kb/s");
        assert_eq!(format_bitrate(447_999), "448 kb/s", "rounds, not truncates");
        assert_eq!(format_bitrate(999_999), "1000 kb/s");
        assert_eq!(format_bitrate(386), "386 b/s");
    }
}
