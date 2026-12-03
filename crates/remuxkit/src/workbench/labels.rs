use remuxkit_core::changes;
use remuxkit_core::probe::display::format_atmos_mix;
use remuxkit_core::probe::{AudioTrack, HdrFormat, SpatialAudio, VideoTrack};
use remuxkit_core::spec::default_layout;

use crate::widgets::Chip;

/// The HDR format's chip. A profile 7 chip names the enhancement layer the
/// track's first RPU describes: `DV P7 FEL`. A Dolby Vision track whose
/// frames also carry HDR10+ gets a second chip for it
pub(super) fn hdr_chips(v: &VideoTrack) -> Vec<Chip> {
    let chip = match v.hdr {
        HdrFormat::Sdr => return Vec::new(),
        HdrFormat::Hdr10 => Chip::new("HDR10", |t| t.video),
        HdrFormat::Hdr10Plus => Chip::new("HDR10+", |t| t.video),
        HdrFormat::DolbyVision(p) => {
            let layer = v.rpu.and_then(|rpu| rpu.enhancement);
            let profile = changes::profile_and_layer(p, layer);

            Chip::new(format!("DV {profile}"), |t| t.dolby_vision)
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
    lines.extend(dolby_vision_line(v));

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

/// The tooltip's Dolby Vision line, from the track's record: `Dolby Vision
/// 10.1 · level 6 · BL + RPU`. A track without a record has the profile the
/// probe names, and the layers its stream holds: `Dolby Vision 10 · BL +
/// RPU`. `None` for a track without either
fn dolby_vision_line(v: &VideoTrack) -> Option<String> {
    let (profile, level, layers) = match (&v.dovi, v.rpu) {
        (Some(d), _) => {
            let profile = match (d.profile, d.compat_id) {
                // 10.0 names a profile of its own, as the chip does
                (10, c) => format!("10.{c}"),
                (p, 0) => p.to_string(),
                (p, c) => format!("{p}.{c}"),
            };
            let layers = [
                (d.bl_present, "BL"),
                (d.el_present, "EL"),
                (d.rpu_present, "RPU"),
            ];
            (profile, Some(d.level), layers)
        }
        // the track is the base layer. It holds an enhancement layer when
        // the first RPU's access unit holds NAL units of one
        (None, Some(rpu)) => {
            let profile = v.hdr.dolby_vision_profile()?.number().to_string();
            let layers = [(true, "BL"), (rpu.el_units, "EL"), (true, "RPU")];
            (profile, None, layers)
        }
        (None, None) => return None,
    };
    let layers: Vec<&str> = (layers.into_iter())
        .filter(|(present, _)| *present)
        .map(|(_, layer)| layer)
        .collect();
    let level = level.map_or_else(String::new, |level| format!(" · level {level}"));

    Some(format!(
        "Dolby Vision {profile}{level} · {}",
        layers.join(" + ")
    ))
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

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::{BitstreamInfo, DoviInfo, DvProfile, Enhancement, Track};
    use remuxkit_core::testing::{as_av1_track, wide_pq_dolby_vision};

    use super::*;

    /// An AV1 track with Dolby Vision whose RPUs are of profile 8.
    /// `compat_id` gives it a record of profile 10 at level 6, and the
    /// probe names profile 10 with that compatibility id. A track without a
    /// record, as in an IVF file, probes as `Other(10)`
    fn av1_dolby_vision(compat_id: Option<u8>) -> VideoTrack {
        let profile = compat_id.map_or(DvProfile::Other(10), |compat_id| DvProfile::P10 {
            compat_id,
        });
        let Track::Video(mut video) = wide_pq_dolby_vision(0, profile, 8, None) else {
            unreachable!("a video track");
        };
        as_av1_track(&mut video);
        video.dovi = compat_id.map(|compat_id| DoviInfo {
            profile: 10,
            level: 6,
            rpu_present: true,
            el_present: false,
            bl_present: true,
            compat_id,
        });

        *video
    }

    fn labels(v: &VideoTrack) -> Vec<String> {
        hdr_chips(v)
            .iter()
            .map(|chip| chip.label().to_owned())
            .collect()
    }

    #[test]
    fn an_av1_track_names_profile_10_from_its_record_or_else_from_its_codec() {
        let p10_1 = av1_dolby_vision(Some(1));
        assert_eq!(labels(&p10_1), ["DV P10.1"]);
        let line = "Dolby Vision 10.1 · level 6 · BL + RPU";
        assert_eq!(dolby_vision_line(&p10_1).as_deref(), Some(line));
        let p10_4 = av1_dolby_vision(Some(4));
        assert_eq!(labels(&p10_4), ["DV P10.4"]);
        let line = "Dolby Vision 10.4 · level 6 · BL + RPU";
        assert_eq!(dolby_vision_line(&p10_4).as_deref(), Some(line));

        // an IVF file holds no record, and the stream gives the layers
        let mut ivf = av1_dolby_vision(None);
        assert_eq!(labels(&ivf), ["DV P10"]);
        let line = "Dolby Vision 10 · BL + RPU";
        assert_eq!(dolby_vision_line(&ivf).as_deref(), Some(line));
        assert!(hdr_tip(&ivf).is_some_and(|tip| tip.starts_with(line)));

        // HDR10+ beside the RPUs, and alone
        ivf.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            ..BitstreamInfo::default()
        });
        assert_eq!(labels(&ivf), ["DV P10", "HDR10+"]);
        (ivf.hdr, ivf.rpu) = (HdrFormat::Hdr10Plus, None);
        assert_eq!(labels(&ivf), ["HDR10+"]);
        assert_eq!(dolby_vision_line(&ivf), None);
    }

    /// A bare HEVC stream holds no record. Its first RPU describes a FEL,
    /// and the line names the layer only where the stream holds it. The
    /// chip names the kind of layer the first RPU describes
    #[test]
    fn a_track_without_a_record_names_the_enhancement_layer_its_stream_holds() {
        let fel = Some(Enhancement::Fel);
        let Track::Video(mut p7) = wide_pq_dolby_vision(0, DvProfile::P7, 7, fel) else {
            unreachable!("a video track");
        };
        let line = "Dolby Vision 7 · BL + RPU";
        assert_eq!(dolby_vision_line(&p7).as_deref(), Some(line));
        assert_eq!(labels(&p7), ["DV P7 FEL"]);

        p7.rpu.as_mut().expect("an RPU").el_units = true;
        let line = "Dolby Vision 7 · BL + EL + RPU";
        assert_eq!(dolby_vision_line(&p7).as_deref(), Some(line));

        p7.rpu.as_mut().expect("an RPU").enhancement = Some(Enhancement::Mel);
        assert_eq!(labels(&p7), ["DV P7 MEL"]);
        // an RPU the probe could not read
        p7.rpu = None;
        assert_eq!(labels(&p7), ["DV P7"]);
    }
}
