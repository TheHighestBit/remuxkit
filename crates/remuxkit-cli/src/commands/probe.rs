use std::path::Path;

use anstyle::Style;
use remuxkit_core::probe::display::{
    format_bitrate, format_duration, format_fps, format_khz, format_size,
};
use remuxkit_core::probe::{
    self, Attachment, HdrFormat, MediaInfo, Mismatch, SpatialAudio, SubtitleKind, Track,
    TrackCommon,
};
use remuxkit_core::remux::TrackFlag;
use remuxkit_core::tools::Tools;

use crate::theme::{
    BOLD, DIM, DV, FLAGS, HDR, KIND_AUDIO, KIND_OTHER, KIND_SUBTITLE, KIND_VIDEO, Theme, WARN,
};

/// Probe `path` and print its track table (or the `--json` document)
pub(crate) async fn run(tools: &Tools, path: &Path, json: bool) -> anyhow::Result<()> {
    let info = probe::probe_with(tools, path).await?;

    if json {
        println!("{}", serde_json::to_string_pretty(&json_report(&info))?);
    } else {
        anstream::print!("{}", render(&info, &Theme::detect()));
    }

    Ok(())
}

/// The `--json` document
#[derive(serde::Serialize)]
struct JsonReport<'a> {
    #[serde(flatten)]
    info: &'a MediaInfo,
    mismatches: Vec<TrackMismatches>,
}

#[derive(serde::Serialize)]
struct TrackMismatches {
    track: u32,
    mismatches: Vec<Mismatch>,
}

fn json_report(info: &MediaInfo) -> JsonReport<'_> {
    let mismatches = info
        .tracks
        .iter()
        .filter_map(|t| match t {
            Track::Video(v) => {
                let m = v.mismatches();
                (!m.is_empty()).then_some(TrackMismatches {
                    track: v.common.index,
                    mismatches: m,
                })
            }
            _ => None,
        })
        .collect();

    JsonReport { info, mismatches }
}

fn render(info: &MediaInfo, th: &Theme) -> String {
    let mut out = String::new();
    let c = &info.container;

    if let Some(f) = &c.format {
        out.push_str(&header_line(th, "Container", f));
    }

    if let Some(t) = &c.title {
        out.push_str(&header_line(th, "Title", &th.paint(BOLD, format!("{t:?}"))));
    }

    let duration = c.duration_secs.or_else(|| {
        info.tracks
            .iter()
            .filter_map(|t| t.common().and_then(|c| c.duration_secs))
            .reduce(f64::max)
    });
    if let Some(d) = duration {
        out.push_str(&header_line(th, "Duration", &format_duration(d)));
    }

    if let Some(s) = c.size_bytes {
        let mut value = format_size(s);
        if let Some(b) = c.bit_rate {
            value.push_str(&format!(" ({} overall)", format_bitrate(b)));
        }
        out.push_str(&header_line(th, "Size", &value));
    }

    if !out.is_empty() {
        out.push('\n');
    }

    if info.tracks.is_empty() {
        out.push_str("no streams found\n");
        return out;
    }

    for t in &info.tracks {
        out.push_str(&render_track(t, th));
        out.push('\n');
        if let Track::Video(v) = t {
            for m in v.mismatches() {
                out.push_str(&format!("    {}\n", th.paint(WARN, format!("! {m}"))));
            }
        }
    }

    if !info.attachments.is_empty() {
        out.push('\n');
        for a in &info.attachments {
            out.push_str(&render_attachment(a, th));
            out.push('\n');
        }
    }

    out
}

fn render_attachment(a: &Attachment, th: &Theme) -> String {
    let mut f: Vec<String> = Vec::new();
    head(&mut f, th, a.id, "attachment", KIND_OTHER);
    if let Some(name) = &a.filename {
        f.push(th.paint(BOLD, name.clone()));
    }
    if let Some(mime) = &a.mimetype {
        f.push(mime.clone());
    }
    if let Some(size) = a.size {
        f.push(format_size(size));
    }
    if let Some(d) = &a.description {
        f.push(th.paint(DIM, format!("{d:?}")));
    }

    f.join("  ")
}

fn header_line(th: &Theme, label: &str, value: &str) -> String {
    format!("{}  {value}\n", th.paint(DIM, format!("{label:<9}")))
}

fn render_track(track: &Track, th: &Theme) -> String {
    let mut f: Vec<String> = Vec::new();
    match track {
        Track::Video(v) => {
            head(&mut f, th, v.common.index, "video", KIND_VIDEO);
            f.push(th.paint(BOLD, &*v.common.codec));
            f.push(format!("{}x{}", v.width, v.height));

            if let Some(r) = v.frame_rate {
                f.push(format!("{} fps", format_fps(r)));
            }

            if let Some(d) = v.bit_depth {
                f.push(format!("{d}-bit"));
            }

            if let Some(p) = &v.pix_fmt {
                f.push(p.clone());
            }

            let hdr_style = match v.hdr {
                HdrFormat::Sdr => DIM,
                HdrFormat::Hdr10 | HdrFormat::Hdr10Plus => HDR,
                HdrFormat::DolbyVision(_) => DV,
            };
            f.push(th.paint(hdr_style, v.hdr.to_string()));

            if let Some(h) = v.hdr10 {
                if let Some(cll) = h.max_cll {
                    f.push(format!("MaxCLL {cll}"));
                }

                if let Some(fall) = h.max_fall {
                    f.push(format!("MaxFALL {fall}"));
                }

                if let Some(peak) = h.max_luminance {
                    f.push(format!("{peak:.0}-nit master"));
                }
            }

            let interlaced = v.bitstream.as_ref().is_some_and(|b| b.interlaced);
            tail(&mut f, th, &v.common, &[("interlaced", interlaced)]);
        }
        Track::Audio(a) => {
            head(&mut f, th, a.common.index, "audio", KIND_AUDIO);
            f.push(th.paint(
                BOLD,
                match &a.profile {
                    Some(p) => format!("{} ({p})", a.common.codec),
                    None => a.common.codec.clone(),
                },
            ));

            match a.spatial {
                SpatialAudio::DtsX => f.push(th.paint(BOLD, "DTS:X")),
                SpatialAudio::Atmos { objects: Some(n) } => f.push(format!("{n} objects")),
                _ => {} // objectless Atmos is already covered by the profile
            }

            match (&a.channel_layout, a.channels) {
                (Some(l), _) => f.push(l.clone()),
                (None, Some(n)) => f.push(format!("{n}ch")),
                (None, None) => {}
            }

            if let Some(hz) = a.sample_rate {
                f.push(format_khz(hz));
            }
            tail(&mut f, th, &a.common, &[]);
        }
        Track::Subtitle(s) => {
            head(&mut f, th, s.common.index, "subtitle", KIND_SUBTITLE);
            f.push(th.paint(BOLD, &*s.common.codec));

            match s.kind {
                SubtitleKind::Text => f.push("text".to_owned()),
                SubtitleKind::Bitmap => f.push("bitmap".to_owned()),
                SubtitleKind::Unknown => {}
            }
            tail(&mut f, th, &s.common, &[]);
        }
        Track::Other { index, codec_type } => {
            head(&mut f, th, *index, codec_type, KIND_OTHER);
            f.push("(unsupported)".to_owned());
        }
    }

    f.join("  ")
}

fn head(f: &mut Vec<String>, th: &Theme, index: impl std::fmt::Display, kind: &str, style: Style) {
    // pad before painting: format widths count ANSI codes as characters.
    f.push(format!(
        "{}{}",
        th.paint(DIM, format!("{:<3} ", format!("#{index}"))),
        th.paint(style, format!("{kind:<10}")),
    ));
}

fn tail(f: &mut Vec<String>, th: &Theme, c: &TrackCommon, extra_flags: &[(&str, bool)]) {
    if let Some(b) = c.bit_rate {
        f.push(format_bitrate(b));
    }

    let language = c
        .language_ietf
        .as_deref()
        .filter(|l| *l != "und")
        .or(c.language.as_deref());
    if let Some(l) = language {
        f.push(l.to_owned());
    }

    if let Some(t) = &c.title {
        f.push(th.paint(DIM, format!("{t:?}")));
    }

    let flags: Vec<String> = TrackFlag::ALL
        .into_iter()
        .filter(|flag| flag.of(c))
        .map(|flag| flag.to_string())
        .chain(
            extra_flags
                .iter()
                .filter(|(_, set)| *set)
                .map(|(name, _)| (*name).to_owned()),
        )
        .collect();
    if !flags.is_empty() {
        f.push(th.paint(FLAGS, format!("[{}]", flags.join(", "))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::fixture;
    use remuxkit_core::probe::{
        AudioTrack, BitstreamInfo, ColorInfo, ContainerInfo, DvProfile, Hdr10Info, SubtitleTrack,
        VideoTrack,
    };

    fn common(index: u32, codec: &str) -> TrackCommon {
        TrackCommon {
            index,
            codec: codec.to_owned(),
            codec_id: None,
            language: Some("eng".to_owned()),
            language_ietf: None,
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
    fn renders_video_line() {
        let t = Track::Video(Box::new(VideoTrack {
            common: common(0, "hevc"),
            width: 3840,
            height: 2160,
            pix_fmt: Some("yuv420p10le".to_owned()),
            bit_depth: Some(10),
            frame_rate: Some("24000/1001".parse().unwrap()),
            color: ColorInfo::default(),
            hdr: HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }),
            hdr10: Some(Hdr10Info {
                max_cll: Some(1114),
                max_fall: Some(109),
                min_luminance: Some(0.005),
                max_luminance: Some(4000.0),
            }),
            dovi: None,
            bitstream: None,
        }));

        assert_eq!(
            render_track(&t, &Theme::plain()),
            "#0  video       hevc  3840x2160  23.976 fps  10-bit  yuv420p10le  Dolby Vision P8.1 (HDR10 compatible)  MaxCLL 1114  MaxFALL 109  4000-nit master  eng  [default]"
        );
    }

    #[test]
    fn renders_audio_line() {
        let mut c = common(1, "truehd");
        c.bit_rate = Some(3_200_000);
        c.title = Some("TrueHD Atmos 7.1".to_owned());
        let t = Track::Audio(AudioTrack {
            common: c,
            channels: Some(8),
            channel_layout: Some("7.1".to_owned()),
            sample_rate: Some(48_000),
            profile: Some("Dolby TrueHD + Dolby Atmos".to_owned()),
            commercial: Some("Dolby TrueHD with Dolby Atmos".to_owned()),
            spatial: SpatialAudio::Atmos { objects: Some(11) },
        });

        assert_eq!(
            render_track(&t, &Theme::plain()),
            "#1  audio       truehd (Dolby TrueHD + Dolby Atmos)  11 objects  7.1  48 kHz  3.2 Mb/s  eng  \"TrueHD Atmos 7.1\"  [default]"
        );
    }

    fn audio(c: TrackCommon) -> Track {
        Track::Audio(AudioTrack {
            common: c,
            channels: None,
            channel_layout: None,
            sample_rate: None,
            profile: None,
            commercial: None,
            spatial: SpatialAudio::None,
        })
    }

    #[test]
    fn renders_mismatch_warning() {
        let t = Track::Video(Box::new(VideoTrack {
            common: common(0, "hevc"),
            width: 1920,
            height: 1080,
            pix_fmt: None,
            bit_depth: None,
            frame_rate: None,
            color: ColorInfo::default(),
            hdr: HdrFormat::Sdr,
            hdr10: None,
            dovi: None,
            bitstream: Some(BitstreamInfo {
                dv_rpu: true,
                ..Default::default()
            }),
        }));
        let info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![t],
        };

        let out = render(&info, &Theme::plain());
        assert!(
            out.contains("\n    ! DV RPUs found in the bitstream, but no config record declared\n"),
            "got: {out:?}"
        );
    }

    #[test]
    fn renders_container_header() {
        let info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                duration_secs: Some(11315.584),
                size_bytes: Some(34_215_479_539),
                bit_rate: Some(24_189_987),
                title: Some("The Green Mile (1999)".to_owned()),
            },
            tracks: vec![audio(common(0, "ac3"))],
        };

        let out = render(&info, &Theme::plain());
        assert!(
            out.starts_with(concat!(
                "Container  matroska,webm\n",
                "Title      \"The Green Mile (1999)\"\n",
                "Duration   3:08:36\n",
                "Size       31.9 GiB (24.2 Mb/s overall)\n",
                "\n",
                "#0  audio",
            )),
            "got: {out:?}"
        );
    }

    #[test]
    fn renders_attachments_after_the_tracks() {
        let info = MediaInfo {
            attachments: vec![
                Attachment {
                    id: 1,
                    filename: Some("cover.jpg".to_owned()),
                    mimetype: Some("image/jpeg".to_owned()),
                    size: Some(86_513),
                    description: Some("front".to_owned()),
                    uid: None,
                },
                Attachment {
                    id: 2,
                    filename: None,
                    mimetype: None,
                    size: None,
                    description: None,
                    uid: None,
                },
            ],
            container: ContainerInfo::default(),
            tracks: vec![audio(common(0, "ac3"))],
        };

        let out = render(&info, &Theme::plain());
        assert!(
            out.ends_with(concat!(
                "#0  audio       ac3  eng  [default]\n",
                "\n",
                "#1  attachment  cover.jpg  image/jpeg  84.5 KiB  \"front\"\n",
                "#2  attachment\n",
            )),
            "got: {out:?}"
        );
    }

    #[test]
    fn duration_falls_back_to_track_max() {
        let mut c = common(0, "ac3");
        c.duration_secs = Some(11371.463);
        let info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(c)],
        };

        let out = render(&info, &Theme::plain());
        assert!(
            out.starts_with("Duration   3:09:31\n\n#0  audio"),
            "got: {out:?}"
        );
    }

    #[test]
    fn prefers_ietf_language() {
        let mut c = common(1, "dts");
        c.language_ietf = Some("pt-BR".to_owned());
        let out = render_track(&audio(c), &Theme::plain());
        assert!(out.contains("  pt-BR  "), "got: {out:?}");

        let mut c = common(1, "dts");
        c.language_ietf = Some("und".to_owned());
        let out = render_track(&audio(c), &Theme::plain());
        assert!(
            out.contains("  eng  "),
            "und falls back to 639-2, got: {out:?}"
        );
    }

    #[test]
    fn fixture_snapshots() {
        for name in [
            "green-mile",
            "pianist",
            "expanse-s02e01",
            "fireflies",
            "lantern",
        ] {
            let info = fixture(name);
            insta::assert_snapshot!(format!("render-{name}"), render(&info, &Theme::plain()));
            insta::assert_json_snapshot!(format!("json-{name}"), json_report(&info));
        }
    }

    #[test]
    fn json_report_serializes() {
        let t = Track::Video(Box::new(VideoTrack {
            common: common(0, "hevc"),
            width: 1920,
            height: 1080,
            pix_fmt: None,
            bit_depth: None,
            frame_rate: None,
            color: ColorInfo::default(),
            hdr: HdrFormat::Sdr,
            hdr10: None,
            dovi: None,
            bitstream: Some(BitstreamInfo {
                dv_rpu: true,
                ..Default::default()
            }),
        }));
        let info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo {
                title: Some("Some Movie".to_owned()),
                ..Default::default()
            },
            tracks: vec![t, audio(common(1, "dts"))],
        };

        let v = serde_json::to_value(json_report(&info)).unwrap();
        assert_eq!(v["container"]["title"], "Some Movie");
        assert_eq!(v["tracks"][0]["Video"]["width"], 1920);
        assert_eq!(v["tracks"][1]["Audio"]["common"]["codec"], "dts");
        assert_eq!(v["mismatches"][0]["track"], 0);
        assert_eq!(
            v["mismatches"][0]["mismatches"][0],
            "RpuWithoutConfigRecord"
        );
    }

    #[test]
    fn colored_theme_emits_ansi() {
        let out = render_track(&audio(common(0, "dts")), &Theme { enabled: true });
        assert!(out.contains('\u{1b}'), "got: {out:?}");

        let plain = render_track(&audio(common(0, "dts")), &Theme::plain());
        assert!(!plain.contains('\u{1b}'), "got: {plain:?}");
    }

    #[test]
    fn three_digit_index_keeps_separator() {
        let mut c = common(100, "dts");
        c.language = None;
        let out = render_track(&audio(c), &Theme::plain());
        assert!(out.starts_with("#100 audio"), "got: {out:?}");
    }

    #[test]
    fn renders_subtitle_flags() {
        let mut c = common(3, "subrip");
        c.default = false;
        c.forced = true;
        c.hearing_impaired = true;
        let t = Track::Subtitle(SubtitleTrack {
            common: c,
            kind: SubtitleKind::Text,
        });

        assert_eq!(
            render_track(&t, &Theme::plain()),
            "#3  subtitle    subrip  text  eng  [forced, sdh]"
        );
    }
}
