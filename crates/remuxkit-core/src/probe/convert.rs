use super::types::*;

impl From<RawFormat> for ContainerInfo {
    fn from(raw: RawFormat) -> Self {
        ContainerInfo {
            format: raw.format_name,
            duration_secs: raw.duration,
            size_bytes: raw.size,
            bit_rate: raw.bit_rate,
            title: raw.tags.get("title").cloned(),
        }
    }
}

impl From<RawStream> for Track {
    fn from(raw: RawStream) -> Self {
        match raw.codec_type.as_str() {
            "video" => match (raw.width, raw.height) {
                (Some(w), Some(h)) => Track::Video(VideoTrack {
                    width: w,
                    height: h,
                    pix_fmt: raw.pix_fmt.clone(),
                    bit_depth: raw
                        .bits_per_raw_sample
                        .map(|b| b as u8)
                        .or_else(|| raw.pix_fmt.as_deref().map(pix_fmt_bit_depth)),
                    frame_rate: raw.r_frame_rate.filter(|r| r.den != 0 && r.num != 0),
                    color: ColorInfo {
                        primaries: raw.color_primaries.clone(),
                        transfer: raw.color_transfer.clone(),
                        matrix: raw.color_space.clone(),
                        range: raw.color_range.clone(),
                    },
                    dovi: dovi_info(&raw),
                    hdr: hdr_format(&raw),
                    hdr10: hdr10_info(&raw),
                    attached_pic: raw.disposition.attached_pic != 0,
                    common: common(&raw),
                }),
                _ => other(raw),
            },
            "audio" => Track::Audio(AudioTrack {
                channels: raw.channels,
                channel_layout: raw.channel_layout.clone(),
                sample_rate: raw.sample_rate.map(|r| r as u32),
                profile: raw.profile.clone(),
                common: common(&raw),
            }),
            "subtitle" => Track::Subtitle(SubtitleTrack {
                kind: subtitle_kind(raw.codec_name.as_deref()),
                hearing_impaired: raw.disposition.hearing_impaired != 0,
                common: common(&raw),
            }),
            "attachment" => Track::Attachment(AttachmentTrack {
                index: raw.index,
                filename: raw.tags.get("filename").cloned(),
                mimetype: raw.tags.get("mimetype").cloned(),
            }),
            _ => other(raw),
        }
    }
}

fn common(raw: &RawStream) -> TrackCommon {
    TrackCommon {
        index: raw.index,
        codec: raw.codec_name.clone().unwrap_or_else(|| "unknown".into()),
        language: tag(raw, "language").map(|s| s.to_ascii_lowercase()),
        title: tag(raw, "title"),
        default: raw.disposition.default != 0,
        forced: raw.disposition.forced != 0,
        duration_secs: raw.duration.or_else(|| {
            tag(raw, "DURATION").and_then(|s| s.parse::<TagDuration>().ok().map(|d| d.0))
        }),
        bit_rate: raw
            .bit_rate
            .or_else(|| tag(raw, "BPS").and_then(|s| s.parse().ok())),
    }
}

fn tag(raw: &RawStream, key: &str) -> Option<String> {
    raw.tags.get(key).cloned().or_else(|| {
        raw.tags
            .iter()
            .find(|(k, _)| {
                k.strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with('-'))
            })
            .map(|(_, v)| v.clone())
    })
}

fn other(raw: RawStream) -> Track {
    Track::Other {
        index: raw.index,
        codec_type: raw.codec_type,
    }
}

fn dovi_info(raw: &RawStream) -> Option<DoviInfo> {
    raw.side_data_list.iter().find_map(|sd| match sd {
        SideData::Dovi(c) => Some(DoviInfo {
            profile: c.dv_profile,
            level: c.dv_level,
            rpu_present: c.rpu_present_flag != 0,
            el_present: c.el_present_flag != 0,
            bl_present: c.bl_present_flag != 0,
            compat_id: c.dv_bl_signal_compatibility_id,
        }),
        _ => None,
    })
}

fn hdr10_info(raw: &RawStream) -> Option<Hdr10Info> {
    let mut info = Hdr10Info::default();
    let mut present = false;

    for sd in &raw.side_data_list {
        match sd {
            SideData::ContentLight(c) => {
                present = true;
                info.max_cll = c.max_content;
                info.max_fall = c.max_average;
            }
            SideData::MasteringDisplay(m) => {
                present = true;
                info.min_luminance = m.min_luminance.and_then(Rational::to_f64);
                info.max_luminance = m.max_luminance.and_then(Rational::to_f64);
            }
            _ => {}
        }
    }

    present.then_some(info)
}

fn hdr_format(raw: &RawStream) -> HdrFormat {
    if let Some(d) = dovi_info(raw) {
        return HdrFormat::DolbyVision(match d.profile {
            5 => DvProfile::P5,
            7 => DvProfile::P7,
            8 => DvProfile::P8 {
                compat_id: d.compat_id,
            },
            p => DvProfile::Other(p),
        });
    }

    match raw.color_transfer.as_deref() {
        Some("smpte2084") | Some("arib-std-b67") => HdrFormat::Hdr10, // TODO split these up
        _ => HdrFormat::Sdr,
    }
}

/// Per-component bit depth derived from the pixel format name, for when
/// ffprobe omits `bits_per_raw_sample` (common for HEVC). Trailing digits
/// after a planar `p` marker are the depth ("yuv420p10le" -> 10)
fn pix_fmt_bit_depth(pix_fmt: &str) -> u8 {
    let s = pix_fmt
        .strip_suffix("le")
        .or_else(|| pix_fmt.strip_suffix("be"))
        .unwrap_or(pix_fmt);
    let run = s.len() - s.bytes().rev().take_while(u8::is_ascii_digit).count();

    match (s[..run].ends_with('p'), s[run..].parse()) {
        (true, Ok(depth)) => depth,
        _ => 8,
    }
}

fn subtitle_kind(codec: Option<&str>) -> SubtitleKind {
    match codec {
        Some("subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text") => SubtitleKind::Text,
        Some("hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle") => SubtitleKind::Bitmap,
        _ => SubtitleKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(codec_type: &str) -> RawStream {
        RawStream {
            codec_type: codec_type.into(),
            ..Default::default()
        }
    }

    fn dovi(profile: u8, el: u8, compat: u8) -> SideData {
        SideData::Dovi(RawDoviConfig {
            _tag: (),
            dv_profile: profile,
            dv_level: 6,
            rpu_present_flag: 1,
            el_present_flag: el,
            bl_present_flag: 1,
            dv_bl_signal_compatibility_id: compat,
        })
    }

    #[test]
    fn hdr_classification() {
        let cases: &[(Option<&str>, Option<SideData>, HdrFormat)] = &[
            (None, None, HdrFormat::Sdr),
            (Some("bt709"), None, HdrFormat::Sdr),
            (Some("smpte2084"), None, HdrFormat::Hdr10),
            (Some("arib-std-b67"), None, HdrFormat::Hdr10), // HLG lumped, per current design
            (
                Some("smpte2084"),
                Some(dovi(8, 0, 1)),
                HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }),
            ),
            (
                Some("smpte2084"),
                Some(dovi(7, 1, 6)),
                HdrFormat::DolbyVision(DvProfile::P7),
            ),
            (
                None,
                Some(dovi(5, 0, 0)),
                HdrFormat::DolbyVision(DvProfile::P5),
            ),
            (
                Some("smpte2084"),
                Some(dovi(4, 1, 2)),
                HdrFormat::DolbyVision(DvProfile::Other(4)),
            ),
        ];

        for (transfer, sd, expected) in cases {
            let mut r = raw("video");
            r.color_transfer = transfer.map(Into::into);
            r.side_data_list = sd.clone().into_iter().collect();
            assert_eq!(hdr_format(&r), *expected, "transfer: {transfer:?}");
        }
    }

    #[test]
    fn subtitle_kinds() {
        let cases: &[(Option<&str>, SubtitleKind)] = &[
            (Some("subrip"), SubtitleKind::Text),
            (Some("ass"), SubtitleKind::Text),
            (Some("hdmv_pgs_subtitle"), SubtitleKind::Bitmap),
            (Some("dvd_subtitle"), SubtitleKind::Bitmap),
            (Some("weird_future_codec"), SubtitleKind::Unknown),
            (None, SubtitleKind::Unknown),
        ];

        for (codec, expected) in cases {
            assert_eq!(subtitle_kind(*codec), *expected, "codec: {codec:?}");
        }
    }

    #[test]
    fn tag_lookup_suffix_fallback() {
        let mut r = raw("video");
        r.tags
            .insert("DURATION-eng".into(), "00:00:05.000000000".into());
        assert_eq!(tag(&r, "DURATION").as_deref(), Some("00:00:05.000000000"));

        r.tags
            .insert("DURATION".into(), "00:00:07.000000000".into());
        assert_eq!(tag(&r, "DURATION").as_deref(), Some("00:00:07.000000000"));

        let mut r2 = raw("video");
        r2.tags.insert("DURATIONX".into(), "junk".into());
        assert_eq!(tag(&r2, "DURATION"), None);
    }

    #[test]
    fn hdr10_static_metadata() {
        let mut r = raw("video");
        r.width = Some(3840);
        r.height = Some(2160);
        r.side_data_list = vec![
            SideData::ContentLight(RawContentLight {
                max_content: Some(1114),
                max_average: Some(109),
                ..Default::default()
            }),
            SideData::MasteringDisplay(RawMasteringDisplay {
                min_luminance: Some("5368709/1073741824".parse().unwrap()),
                max_luminance: Some("4000/1".parse().unwrap()),
                ..Default::default()
            }),
        ];

        let Track::Video(v) = Track::from(r) else {
            panic!("expected video track")
        };
        let h = v.hdr10.expect("hdr10 info present");
        assert_eq!(h.max_cll, Some(1114));
        assert_eq!(h.max_fall, Some(109));
        assert_eq!(h.max_luminance, Some(4000.0));
        assert!((h.min_luminance.unwrap() - 0.005).abs() < 1e-6);

        let plain = raw("audio");
        assert!(hdr10_info(&plain).is_none(), "no side data, no info");
    }

    #[test]
    fn pix_fmt_bit_depths() {
        let cases: &[(&str, u8)] = &[
            ("yuv420p", 8),
            ("yuvj420p", 8),
            ("yuv420p10le", 10),
            ("yuv444p12be", 12),
            ("yuv420p16le", 16),
            ("p010le", 10),
            ("nv12", 8),
            ("rgb24", 8),
            ("gray", 8),
        ];

        for (input, expected) in cases {
            assert_eq!(pix_fmt_bit_depth(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn bit_depth_prefers_bits_per_raw_sample() {
        let mut r = raw("video");
        r.width = Some(3840);
        r.height = Some(2160);
        r.pix_fmt = Some("yuv420p10le".into());

        let Track::Video(v) = Track::from(r.clone()) else {
            panic!("expected video track")
        };
        assert_eq!(v.bit_depth, Some(10), "derived from pix_fmt");

        r.bits_per_raw_sample = Some(12);
        let Track::Video(v) = Track::from(r) else {
            panic!("expected video track")
        };
        assert_eq!(v.bit_depth, Some(12), "explicit field wins");
    }

    #[test]
    fn video_missing_dimensions_lands_in_other() {
        let t = Track::from(raw("video"));
        assert!(matches!(t, Track::Other { .. }), "got: {t:?}");
    }
}
