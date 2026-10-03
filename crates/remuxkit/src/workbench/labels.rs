use remuxkit_core::probe::display::format_atmos_mix;
use remuxkit_core::probe::{AudioTrack, DvProfile, HdrFormat, SpatialAudio, VideoTrack};
use remuxkit_core::spec::default_layout;

use crate::widgets::Chip;

/// The HDR format's chip. A Dolby Vision track whose frames also carry
/// HDR10+ gets a second chip for it
pub(super) fn hdr_chips(v: &VideoTrack) -> Vec<Chip> {
    let chip = match v.hdr {
        HdrFormat::Sdr => return Vec::new(),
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
    let mut chips = vec![chip.tip(hdr_tip(v))];
    let hdr10plus = v.bitstream.as_ref().is_some_and(|b| b.hdr10plus);
    if matches!(v.hdr, HdrFormat::DolbyVision(_)) && hdr10plus {
        chips.push(Chip::new("HDR10+", |t| t.video));
    }
    chips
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
    match &a.spatial {
        SpatialAudio::Atmos { objects, bed } => format_atmos_mix(*objects, bed.as_deref()),
        _ => None,
    }
}

/// Behind the ES or EX chip
pub(super) fn extended_surround_tip(a: &AudioTrack) -> Option<String> {
    a.extended_surround.map(|_| "6.1 · back centre".to_owned())
}

/// The DTS-ES or Surround EX chip
pub(super) fn extended_surround_chip(a: &AudioTrack) -> Option<Chip> {
    let extended = a.extended_surround?;
    Some(Chip::new(extended.to_string(), |t| t.audio).tip(extended_surround_tip(a)))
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

/// "7.1", "5.1", "2.0", or "9ch" for a count without a usual layout
pub(super) fn channels_label(channels: u32) -> String {
    match default_layout(channels) {
        Some(layout) => short_layout(layout),
        None => format!("{channels}ch"),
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
