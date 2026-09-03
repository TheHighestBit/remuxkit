use remuxkit_core::probe::{AudioTrack, DvProfile, HdrFormat, SpatialAudio, VideoTrack};

use crate::widgets::Chip;

pub(super) fn hdr_chip(v: &VideoTrack) -> Option<Chip> {
    let chip = match v.hdr {
        HdrFormat::Sdr => return None,
        HdrFormat::Hdr10 => Chip::new("HDR10", |t| t.video),
        HdrFormat::Hdr10Plus => Chip::new("HDR10+", |t| t.video),
        HdrFormat::DolbyVision(p) => {
            let label = match p {
                DvProfile::P5 => "DV P5".to_owned(),
                DvProfile::P7 => "DV P7".to_owned(),
                DvProfile::P8 { compat_id } => format!("DV P8.{compat_id}"),
                DvProfile::Other(p) => format!("DV P{p}"),
            };
            Chip::new(label, |t| t.dolby_vision)
        }
    };
    Some(chip.tip(hdr_tip(v)))
}

/// In-depth HDR information
pub(super) fn hdr_tip(v: &VideoTrack) -> Option<String> {
    let mut lines = Vec::new();

    if let Some(d) = &v.dovi {
        let profile = match d.compat_id {
            0 => d.profile.to_string(),
            c => format!("{}.{c}", d.profile),
        };
        let layers: Vec<&str> = [
            (d.bl_present, "BL"),
            (d.el_present, "EL"),
            (d.rpu_present, "RPU"),
        ]
        .into_iter()
        .filter(|(present, _)| *present)
        .map(|(_, layer)| layer)
        .collect();

        lines.push(format!(
            "Dolby Vision {profile} · level {} · {}",
            d.level,
            layers.join(" + ")
        ));
    }

    if let Some(h) = v.hdr10 {
        let mut facts = Vec::new();
        facts.extend(h.max_cll.map(|n| format!("MaxCLL {n}")));
        facts.extend(h.max_fall.map(|n| format!("MaxFALL {n}")));
        if let Some(max) = h.max_luminance {
            facts.push(match h.min_luminance {
                Some(min) => format!("mastered {}–{} nits", nits(min), nits(max)),
                None => format!("mastered {} nits", nits(max)),
            });
        }

        if !facts.is_empty() {
            lines.push(facts.join(" · "));
        }
    }

    let c = &v.color;
    let color: Vec<String> = [
        ("primaries", &c.primaries),
        ("transfer", &c.transfer),
        ("matrix", &c.matrix),
    ]
    .into_iter()
    .filter_map(|(label, value)| value.as_ref().map(|v| format!("{label} {v}")))
    .collect();

    if !color.is_empty() {
        lines.push(color.join(" · "));
    }

    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Mastering display luminance
fn nits(n: f64) -> String {
    if n >= 1.0 {
        format!("{n:.0}")
    } else {
        let s = format!("{n:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Behind the Atmos chip
pub(super) fn spatial_tip(a: &AudioTrack) -> Option<String> {
    match a.spatial {
        SpatialAudio::Atmos { objects: Some(n) } => Some(format!("{n} audio objects")),
        _ => None,
    }
}

/// "DTS-HD MA", "TrueHD"
pub(super) fn audio_format(a: &AudioTrack) -> &str {
    match (a.common.codec.as_str(), a.profile.as_deref()) {
        ("dts", Some(profile)) => profile,
        (codec, _) => codec_label(codec),
    }
}

/// "5.1(side)", or "6ch" when ffprobe only counted
pub(super) fn layout(a: &AudioTrack) -> Option<String> {
    match (&a.channel_layout, a.channels) {
        (Some(l), _) => Some(l.clone()),
        (None, Some(n)) => Some(format!("{n}ch")),
        (None, None) => None,
    }
}

/// "5.1(side)" → "5.1"
pub(super) fn short_layout(layout: &str) -> String {
    match layout.split('(').next().unwrap_or(layout) {
        "stereo" => "2.0".to_owned(),
        "mono" => "1.0".to_owned(),
        short => short.to_owned(),
    }
}

/// ffprobe codec names as people write them; unknown ones pass through
pub(super) fn codec_label(codec: &str) -> &str {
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
    use remuxkit_core::probe::{ColorInfo, DoviInfo, Hdr10Info, TrackCommon};

    use super::*;

    fn common() -> TrackCommon {
        TrackCommon {
            index: 0,
            codec: "ac3".to_owned(),
            codec_id: None,
            language: Some("eng".to_owned()),
            language_ietf: Some("en".to_owned()),
            title: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            commentary: false,
            original: false,
            text_descriptions: false,
            duration_secs: None,
            bit_rate: None,
            size_bytes: None,
            uid: None,
        }
    }

    #[test]
    fn hdr_tip_says_what_the_row_no_longer_does() {
        let mut v = VideoTrack {
            common: common(),
            width: 3840,
            height: 2160,
            pix_fmt: None,
            bit_depth: Some(10),
            frame_rate: None,
            color: ColorInfo {
                primaries: Some("bt2020".to_owned()),
                transfer: Some("smpte2084".to_owned()),
                matrix: None,
                range: Some("tv".to_owned()),
            },
            hdr: HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }),
            hdr10: Some(Hdr10Info {
                max_cll: Some(1114),
                max_fall: Some(109),
                min_luminance: Some(0.004_999_999_888),
                max_luminance: Some(4000.0),
            }),
            dovi: Some(DoviInfo {
                profile: 8,
                level: 6,
                rpu_present: true,
                el_present: false,
                bl_present: true,
                compat_id: 1,
            }),
            bitstream: None,
        };
        assert_eq!(
            hdr_tip(&v).as_deref(),
            Some(
                "Dolby Vision 8.1 · level 6 · BL + RPU\n\
                 MaxCLL 1114 · MaxFALL 109 · mastered 0.005–4000 nits\n\
                 primaries bt2020 · transfer smpte2084"
            )
        );

        v.hdr = HdrFormat::Sdr;
        v.hdr10 = None;
        v.dovi = None;
        v.color = ColorInfo::default();
        assert_eq!(hdr_tip(&v), None, "nothing to say, no tooltip");
    }
}
