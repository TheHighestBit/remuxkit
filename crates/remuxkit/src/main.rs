use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use remuxkit_core::probe::{
    self, DvProfile, HdrFormat, MediaInfo, Mismatch, Rational, SpatialAudio, SubtitleKind, Track,
    TrackCommon,
};
use remuxkit_core::tools::Tools;

#[derive(Parser)]
#[command(version, about = "A toolkit for working with video files")]
enum Cli {
    /// Inspect a media file and print its tracks
    Probe {
        /// The media file to inspect
        path: PathBuf,

        /// The ffprobe executable to use
        #[arg(long)]
        ffprobe: Option<PathBuf>,

        /// The mkvmerge executable to use
        #[arg(long)]
        mkvmerge: Option<PathBuf>,

        /// The mediainfo executable to use
        #[arg(long)]
        mediainfo: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse() {
        Cli::Probe {
            path,
            ffprobe,
            mkvmerge,
            mediainfo,
        } => {
            let mut tools = Tools::discover();

            // Override discovered tools with user-provided paths
            if let Some(p) = ffprobe {
                tools.ffprobe = p;
            }
            if let Some(p) = mkvmerge {
                tools.mkvmerge = p;
            }
            if let Some(p) = mediainfo {
                tools.mediainfo = p;
            }
            tools.verify().await?;

            let info = probe::probe_with(&tools, &path)
                .await
                .with_context(|| format!("failed to probe {}", path.display()))?;
            print!("{}", render(&info));
        }
    }

    Ok(())
}

fn render(info: &MediaInfo) -> String {
    let mut out = String::new();
    let c = &info.container;

    if let Some(f) = &c.format {
        out.push_str(&header_line("Container", f));
    }

    if let Some(t) = &c.title {
        out.push_str(&header_line("Title", &format!("{t:?}")));
    }

    let duration = c.duration_secs.or_else(|| {
        info.tracks
            .iter()
            .filter_map(|t| t.common().and_then(|c| c.duration_secs))
            .reduce(f64::max)
    });
    if let Some(d) = duration {
        out.push_str(&header_line("Duration", &format_duration(d)));
    }

    if let Some(s) = c.size_bytes {
        let mut value = format_size(s);
        if let Some(b) = c.bit_rate {
            value.push_str(&format!(" ({} overall)", format_bitrate(b)));
        }
        out.push_str(&header_line("Size", &value));
    }

    if !out.is_empty() {
        out.push('\n');
    }

    if info.tracks.is_empty() {
        out.push_str("no streams found\n");
        return out;
    }

    for t in &info.tracks {
        out.push_str(&render_track(t));
        out.push('\n');
        if let Track::Video(v) = t {
            for m in v.mismatches() {
                out.push_str(&format!("    ! {}\n", mismatch_label(&m)));
            }
        }
    }

    out
}

fn header_line(label: &str, value: &str) -> String {
    format!("{label:<9}  {value}\n")
}

fn mismatch_label(m: &Mismatch) -> String {
    match m {
        Mismatch::DvDeclaredButNoRpu => {
            "DV config record declared, but no RPUs found in the bitstream".to_owned()
        }
        Mismatch::RpuWithoutConfigRecord => {
            "DV RPUs found in the bitstream, but no config record declared".to_owned()
        }
        Mismatch::Hdr10MetadataOnlyInContainer => {
            "HDR10 metadata exists only at container level; may be lost on remux".to_owned()
        }
        Mismatch::ColorDisagrees {
            field,
            declared,
            bitstream,
        } => format!("color {field} declared as {declared}, but bitstream says {bitstream}"),
    }
}

fn render_track(track: &Track) -> String {
    let mut f: Vec<String> = Vec::new();
    match track {
        Track::Video(v) => {
            head(&mut f, v.common.index, "video");
            f.push(v.common.codec.clone());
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

            f.push(hdr_label(v.hdr));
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
            tail(
                &mut f,
                &v.common,
                &[("interlaced", interlaced), ("cover", v.attached_pic)],
            );
        }
        Track::Audio(a) => {
            head(&mut f, a.common.index, "audio");
            f.push(match &a.profile {
                Some(p) => format!("{} ({p})", a.common.codec),
                None => a.common.codec.clone(),
            });

            match a.spatial {
                SpatialAudio::DtsX => f.push("DTS:X".to_owned()),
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
            tail(&mut f, &a.common, &[]);
        }
        Track::Subtitle(s) => {
            head(&mut f, s.common.index, "subtitle");
            f.push(s.common.codec.clone());

            match s.kind {
                SubtitleKind::Text => f.push("text".to_owned()),
                SubtitleKind::Bitmap => f.push("bitmap".to_owned()),
                SubtitleKind::Unknown => {}
            }
            tail(&mut f, &s.common, &[("sdh", s.hearing_impaired)]);
        }
        Track::Attachment(a) => {
            head(&mut f, a.index, "attachment");
            f.push(a.filename.clone().unwrap_or_else(|| "<unnamed>".to_owned()));

            if let Some(m) = &a.mimetype {
                f.push(format!("({m})"));
            }
        }
        Track::Other { index, codec_type } => {
            head(&mut f, *index, codec_type);
            f.push("(unsupported)".to_owned());
        }
    }

    f.join("  ")
}

fn head(f: &mut Vec<String>, index: u32, kind: &str) {
    f.push(format!("{:<4}{kind:<10}", format!("#{index}")));
}

fn tail(f: &mut Vec<String>, c: &TrackCommon, extra_flags: &[(&str, bool)]) {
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
        f.push(format!("{t:?}"));
    }

    let flags: Vec<&str> = [("default", c.default), ("forced", c.forced)]
        .iter()
        .chain(extra_flags)
        .filter(|(_, set)| *set)
        .map(|(name, _)| *name)
        .collect();
    if !flags.is_empty() {
        f.push(format!("[{}]", flags.join(", ")));
    }
}

fn hdr_label(hdr: HdrFormat) -> String {
    match hdr {
        HdrFormat::Sdr => "SDR".to_owned(),
        HdrFormat::Hdr10 => "HDR10".to_owned(),
        HdrFormat::Hdr10Plus => "HDR10+".to_owned(),
        HdrFormat::DolbyVision(p) => match p {
            DvProfile::P5 => "Dolby Vision P5".to_owned(),
            DvProfile::P7 => "Dolby Vision P7".to_owned(),
            DvProfile::P8 { compat_id } => {
                let compat = match compat_id {
                    1 | 6 => " (HDR10 compatible)",
                    2 => " (SDR compatible)",
                    4 => " (HLG compatible)",
                    _ => "",
                };
                format!("Dolby Vision P8.{compat_id}{compat}")
            }
            DvProfile::Other(p) => format!("Dolby Vision P{p}"),
        },
    }
}

fn format_fps(r: Rational) -> String {
    let fps = format!("{:.3}", r.num as f64 / r.den as f64);
    fps.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn format_khz(hz: u32) -> String {
    if hz % 1000 == 0 {
        format!("{} kHz", hz / 1000)
    } else {
        format!("{:.1} kHz", hz as f64 / 1000.0)
    }
}

fn format_duration(secs: f64) -> String {
    let total = secs.round() as u64;
    format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
}

fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    match b {
        _ if b >= 1024f64.powi(3) => format!("{:.1} GiB", b / 1024f64.powi(3)),
        _ if b >= 1024f64.powi(2) => format!("{:.1} MiB", b / 1024f64.powi(2)),
        _ => format!("{:.1} KiB", b / 1024.0),
    }
}

fn format_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1e6)
    } else if bps >= 1000 {
        format!("{} kb/s", bps / 1000)
    } else {
        format!("{bps} b/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remuxkit_core::probe::{
        AudioTrack, BitstreamInfo, ColorInfo, ContainerInfo, Hdr10Info, SubtitleTrack, VideoTrack,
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
            duration_secs: None,
            bit_rate: None,
            uid: None,
        }
    }

    #[test]
    fn renders_video_line() {
        let t = Track::Video(VideoTrack {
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
            attached_pic: false,
        });

        assert_eq!(
            render_track(&t),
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
            render_track(&t),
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
        let t = Track::Video(VideoTrack {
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
            attached_pic: false,
        });
        let info = MediaInfo {
            container: ContainerInfo::default(),
            tracks: vec![t],
        };

        let out = render(&info);
        assert!(
            out.contains("\n    ! DV RPUs found in the bitstream, but no config record declared\n"),
            "got: {out:?}"
        );
    }

    #[test]
    fn renders_container_header() {
        let info = MediaInfo {
            container: ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                duration_secs: Some(11315.584),
                size_bytes: Some(34_215_479_539),
                bit_rate: Some(24_189_987),
                title: Some("The Green Mile (1999)".to_owned()),
            },
            tracks: vec![audio(common(0, "ac3"))],
        };

        let out = render(&info);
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
    fn duration_falls_back_to_track_max() {
        let mut c = common(0, "ac3");
        c.duration_secs = Some(11371.463);
        let info = MediaInfo {
            container: ContainerInfo::default(),
            tracks: vec![audio(c)],
        };

        let out = render(&info);
        assert!(
            out.starts_with("Duration   3:09:31\n\n#0  audio"),
            "got: {out:?}"
        );
    }

    #[test]
    fn prefers_ietf_language() {
        let mut c = common(1, "dts");
        c.language_ietf = Some("pt-BR".to_owned());
        let out = render_track(&audio(c));
        assert!(out.contains("  pt-BR  "), "got: {out:?}");

        let mut c = common(1, "dts");
        c.language_ietf = Some("und".to_owned());
        let out = render_track(&audio(c));
        assert!(
            out.contains("  eng  "),
            "und falls back to 639-2, got: {out:?}"
        );
    }

    #[test]
    fn formats_bitrates() {
        assert_eq!(format_bitrate(24_189_987), "24.2 Mb/s");
        assert_eq!(format_bitrate(448_000), "448 kb/s");
        assert_eq!(format_bitrate(386), "386 b/s");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(11371.463), "3:09:31");
        assert_eq!(format_duration(59.6), "0:01:00");
        assert_eq!(format_duration(0.0), "0:00:00");
    }

    #[test]
    fn renders_subtitle_flags() {
        let mut c = common(3, "subrip");
        c.default = false;
        c.forced = true;
        let t = Track::Subtitle(SubtitleTrack {
            common: c,
            kind: SubtitleKind::Text,
            hearing_impaired: true,
        });

        assert_eq!(
            render_track(&t),
            "#3  subtitle    subrip  text  eng  [forced, sdh]"
        );
    }
}
