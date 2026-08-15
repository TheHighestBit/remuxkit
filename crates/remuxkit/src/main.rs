use std::path::PathBuf;

use anstyle::{AnsiColor, Style};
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

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,

        /// Print the probe result as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse() {
        Cli::Probe {
            path,
            ffprobe,
            mkvmerge,
            mediainfo,
            color,
            json,
        } => {
            match color {
                ColorMode::Auto => {}
                ColorMode::Always => anstream::ColorChoice::Always.write_global(),
                ColorMode::Never => anstream::ColorChoice::Never.write_global(),
            }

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

            if json {
                println!("{}", serde_json::to_string_pretty(&json_report(&info))?);
            } else {
                anstream::print!("{}", render(&info, &Theme::detect()));
            }
        }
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

const DIM: Style = Style::new().dimmed();
const BOLD: Style = Style::new().bold();
const KIND_VIDEO: Style = AnsiColor::Cyan.on_default().bold();
const KIND_AUDIO: Style = AnsiColor::Green.on_default().bold();
const KIND_SUBTITLE: Style = AnsiColor::Yellow.on_default().bold();
const KIND_OTHER: Style = AnsiColor::Blue.on_default().bold();
const DV: Style = AnsiColor::Magenta.on_default();
const HDR: Style = AnsiColor::Cyan.on_default();
const FLAGS: Style = AnsiColor::Yellow.on_default();
const WARN: Style = AnsiColor::Red.on_default().bold();

/// Whether to emit ANSI styling
#[derive(Clone, Copy)]
struct Theme {
    enabled: bool,
}

impl Theme {
    fn detect() -> Self {
        Theme {
            enabled: !matches!(
                anstream::AutoStream::choice(&std::io::stdout()),
                anstream::ColorChoice::Never
            ),
        }
    }

    #[cfg(test)]
    fn plain() -> Self {
        Theme { enabled: false }
    }

    fn paint(&self, style: Style, s: impl Into<String>) -> String {
        let s = s.into();
        if self.enabled {
            format!("{style}{s}{style:#}")
        } else {
            s
        }
    }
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
                out.push_str(&format!(
                    "    {}\n",
                    th.paint(WARN, format!("! {}", mismatch_label(&m)))
                ));
            }
        }
    }

    out
}

fn header_line(th: &Theme, label: &str, value: &str) -> String {
    format!("{}  {value}\n", th.paint(DIM, format!("{label:<9}")))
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
            f.push(th.paint(hdr_style, hdr_label(v.hdr)));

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
                th,
                &v.common,
                &[("interlaced", interlaced), ("cover", v.attached_pic)],
            );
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
            tail(&mut f, th, &s.common, &[("sdh", s.hearing_impaired)]);
        }
        Track::Attachment(a) => {
            head(&mut f, th, a.index, "attachment", KIND_OTHER);
            f.push(a.filename.clone().unwrap_or_else(|| "<unnamed>".to_owned()));

            if let Some(m) = &a.mimetype {
                f.push(format!("({m})"));
            }
        }
        Track::Other { index, codec_type } => {
            head(&mut f, th, *index, codec_type, KIND_OTHER);
            f.push("(unsupported)".to_owned());
        }
    }

    f.join("  ")
}

fn head(f: &mut Vec<String>, th: &Theme, index: u32, kind: &str, style: Style) {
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

    let flags: Vec<&str> = [("default", c.default), ("forced", c.forced)]
        .iter()
        .chain(extra_flags)
        .filter(|(_, set)| *set)
        .map(|(name, _)| *name)
        .collect();
    if !flags.is_empty() {
        f.push(th.paint(FLAGS, format!("[{}]", flags.join(", "))));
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
    if hz.is_multiple_of(1000) {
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
        format!("{} kb/s", (bps + 500) / 1000)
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
            attached_pic: false,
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
            attached_pic: false,
        }));
        let info = MediaInfo {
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
    fn duration_falls_back_to_track_max() {
        let mut c = common(0, "ac3");
        c.duration_secs = Some(11371.463);
        let info = MediaInfo {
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

    fn fixture(name: &str) -> MediaInfo {
        let load = |doc: &str| {
            let path = format!(
                "{}/../remuxkit-core/tests/fixtures/{name}/{doc}.json",
                env!("CARGO_MANIFEST_DIR")
            );
            std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
        };

        probe::assemble(
            &load("metadata"),
            Some(&load("frames")),
            Some(&load("mkvmerge")),
            Some(&load("mediainfo")),
        )
        .expect("fixture assembles")
    }

    #[test]
    fn fixture_snapshots() {
        for name in ["green-mile", "pianist", "expanse-s02e01", "fireflies"] {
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
            attached_pic: false,
        }));
        let info = MediaInfo {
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
    fn formats_bitrates() {
        assert_eq!(format_bitrate(24_189_987), "24.2 Mb/s");
        assert_eq!(format_bitrate(448_000), "448 kb/s");
        assert_eq!(format_bitrate(447_999), "448 kb/s", "rounds, not truncates");
        assert_eq!(format_bitrate(999_999), "1000 kb/s");
        assert_eq!(format_bitrate(386), "386 b/s");
    }

    #[test]
    fn three_digit_index_keeps_separator() {
        let mut c = common(100, "dts");
        c.language = None;
        let out = render_track(&audio(c), &Theme::plain());
        assert!(out.starts_with("#100 audio"), "got: {out:?}");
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
            render_track(&t, &Theme::plain()),
            "#3  subtitle    subrip  text  eng  [forced, sdh]"
        );
    }
}
