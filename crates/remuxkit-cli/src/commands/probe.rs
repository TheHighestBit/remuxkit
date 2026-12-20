use std::path::Path;

use remuxkit_core::probe::details::{LineKind, TrackDetails};
use remuxkit_core::probe::display::{
    format_atmos_mix, format_bitrate, format_chapter_time, format_duration, format_fps, format_khz,
    format_size,
};
use remuxkit_core::probe::{
    self, Attachment, Enhancement, HdrFormat, MediaInfo, Mismatch, SourceChapters, SpatialAudio,
    SubtitleKind, Track, TrackCommon, TrackKind,
};
use remuxkit_core::span::{Line, Role, Span};
use remuxkit_core::spec::TrackFlag;
use remuxkit_core::tools::Tools;

use crate::theme::{BOLD, Theme, WARN};

/// Probe `path` and print its track table, or the `--json` document. With
/// `details`, everything the probe knows of each track follows the table,
/// and then the file's chapters
pub(crate) async fn run(
    tools: &Tools,
    path: &Path,
    json: bool,
    details: bool,
) -> anyhow::Result<()> {
    let info = probe::probe_with(tools, path).await?;

    if json {
        println!("{}", serde_json::to_string_pretty(&json_report(&info))?);
    } else {
        let th = Theme::detect();
        anstream::print!("{}", render(&info, &th));
        if details {
            anstream::print!("{}", render_details(&info, &th));
        }
    }

    Ok(())
}

/// Everything the probe knows of each track, under the track's id and
/// kind. Then each chapter of a list of times and names
fn render_details(info: &MediaInfo, th: &Theme) -> String {
    let mut out = String::new();
    for track in &info.tracks {
        let (index, kind, class) = match track {
            Track::Video(v) => (v.common.index, "video", Some(TrackKind::Video)),
            Track::Audio(a) => (a.common.index, "audio", Some(TrackKind::Audio)),
            Track::Subtitle(s) => (s.common.index, "subtitle", Some(TrackKind::Subtitle)),
            Track::Other { index, codec_type } => (*index, codec_type.as_str(), None),
        };
        let head = Line::new()
            .quiet(format!("#{index}"))
            .joiner(" ")
            .span(Role::Kind(class), kind)
            .finish();
        out.push_str(&format!("\n{}\n\n", th.render(&head)));

        for (kind, line) in TrackDetails::of(track, &info.container).text_lines() {
            let line = match kind {
                _ if line.is_empty() => line,
                LineKind::Heading => format!("  {}", th.paint(BOLD, line)),
                LineKind::Differs | LineKind::Note => format!("  {}", th.paint(WARN, line)),
                LineKind::Field => format!("  {line}"),
            };
            out.push_str(&line);
            out.push('\n');
        }
    }

    if let SourceChapters::Plain(chapters) = &info.chapters {
        let head = Line::new().span(Role::Kind(None), "chapters").finish();
        out.push_str(&format!("\n{}\n\n", th.render(&head)));
        for chapter in chapters {
            let line = Line::new()
                .field(Role::Text, format_chapter_time(chapter.nanos))
                .maybe(
                    Some(&chapter.name).filter(|name| !name.is_empty()),
                    |l, name| l.field(Role::Strong, name.as_str()),
                );
            out.push_str(&format!("  {}\n", th.render(&line.finish())));
        }
    }

    out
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
                let m = v.mismatches(&info.container);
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
        out.push_str(&header_line(th, "Container", Span::text(f)));
    }

    if let Some(t) = &c.title {
        out.push_str(&header_line(
            th,
            "Title",
            Span::new(Role::Strong, format!("{t:?}")),
        ));
    }

    let duration = c.duration_secs.or_else(|| {
        info.tracks
            .iter()
            .filter_map(|t| t.common().and_then(|c| c.duration_secs))
            .reduce(f64::max)
    });
    if let Some(d) = duration {
        out.push_str(&header_line(th, "Duration", Span::text(format_duration(d))));
    }

    if let Some(s) = c.size_bytes {
        let mut value = format_size(s);
        if let Some(b) = c.bit_rate {
            value.push_str(&format!(" ({} overall)", format_bitrate(b)));
        }
        out.push_str(&header_line(th, "Size", Span::text(value)));
    }

    if let Some(chapters) = info.chapters.summary() {
        out.push_str(&header_line(th, "Chapters", Span::text(chapters)));
    }

    if let Some(note) = c.mp4_reader_note() {
        out.push_str(&format!("{}\n", th.paint(WARN, format!("! {note}"))));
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
            for m in v.mismatches(&info.container) {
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
    let line = Line::new()
        .head(a.id, "attachment", None)
        .maybe(a.filename.as_deref(), |l, name| l.field(Role::Strong, name))
        .maybe(a.mimetype.as_deref(), |l, mime| l.field(Role::Text, mime))
        .maybe(a.size, |l, size| l.field(Role::Text, format_size(size)))
        .maybe(a.description.as_deref(), |l, d| {
            l.field(Role::Quiet, format!("{d:?}"))
        });

    th.render(&line.finish())
}

fn header_line(th: &Theme, label: &str, value: Span) -> String {
    let line = Line::new()
        .quiet(format!("{label:<9}"))
        .joiner("  ")
        .push(value);
    format!("{}\n", th.render(&line.finish()))
}

fn render_track(track: &Track, th: &Theme) -> String {
    let line = Line::new();
    let line = match track {
        Track::Video(v) => {
            let hdr = match v.hdr {
                HdrFormat::Sdr => Role::Quiet,
                HdrFormat::Hdr10 | HdrFormat::Hdr10Plus => Role::Hdr,
                HdrFormat::DolbyVision(_) => Role::DolbyVision,
            };
            let interlaced = v.bitstream.as_ref().is_some_and(|b| b.interlaced);
            let mut format = v.hdr.to_string();
            match v.rpu.and_then(|rpu| rpu.enhancement) {
                Some(Enhancement::Fel) => format.push_str(" FEL"),
                Some(Enhancement::Mel) => format.push_str(" MEL"),
                None => {}
            }

            // the format names one kind; a Dolby Vision track can carry both
            let hdr10plus = v.bitstream.as_ref().is_some_and(|b| b.hdr10plus);
            if matches!(v.hdr, HdrFormat::DolbyVision(_)) && hdr10plus {
                format.push_str(" + HDR10+");
            }

            line.head(v.common.index, "video", Some(TrackKind::Video))
                .field(Role::Strong, v.common.codec.as_str())
                .field(Role::Text, format!("{}x{}", v.width, v.height))
                .maybe(v.frame_rate, |l, r| {
                    l.field(Role::Text, format!("{} fps", format_fps(r)))
                })
                .maybe(v.bit_depth, |l, d| l.field(Role::Text, format!("{d}-bit")))
                .maybe(v.pix_fmt.as_deref(), |l, p| l.field(Role::Text, p))
                .field(hdr, format)
                .maybe(v.hdr10, |l, h| {
                    l.maybe(h.max_cll, |l, cll| {
                        l.field(Role::Text, format!("MaxCLL {cll}"))
                    })
                    .maybe(h.max_fall, |l, fall| {
                        l.field(Role::Text, format!("MaxFALL {fall}"))
                    })
                    .maybe(h.max_luminance, |l, peak| {
                        l.field(Role::Text, format!("{peak:.0}-nit master"))
                    })
                })
                .tail(&v.common, &[("interlaced", interlaced)])
        }
        Track::Audio(a) => {
            let codec = match &a.profile {
                Some(p) => format!("{} ({p})", a.common.codec),
                None => a.common.codec.clone(),
            };
            let line = line
                .head(a.common.index, "audio", Some(TrackKind::Audio))
                .field(Role::Strong, codec);
            let line = match &a.spatial {
                SpatialAudio::DtsX => line.field(Role::Strong, "DTS:X"),
                SpatialAudio::Atmos { objects, bed } => line
                    .maybe(format_atmos_mix(*objects, bed.as_deref()), |l, mix| {
                        l.field(Role::Text, mix)
                    }),
                SpatialAudio::None => line,
            };
            let line = line.maybe(a.extended_surround, |l, extended| {
                l.field(Role::Strong, extended.to_string())
            });
            let line = match (&a.channel_layout, a.channels) {
                (Some(l), _) => line.field(Role::Text, l.as_str()),
                (None, Some(n)) => line.field(Role::Text, format!("{n}ch")),
                (None, None) => line,
            };
            line.maybe(a.bit_depth, |l, d| l.field(Role::Text, format!("{d}-bit")))
                .maybe(a.sample_rate, |l, hz| l.field(Role::Text, format_khz(hz)))
                .tail(&a.common, &[])
        }
        Track::Subtitle(s) => {
            let line = line
                .head(s.common.index, "subtitle", Some(TrackKind::Subtitle))
                .field(Role::Strong, s.common.codec.as_str());
            let line = match s.kind {
                SubtitleKind::Text => line.field(Role::Text, "text"),
                SubtitleKind::Bitmap => line.field(Role::Text, "bitmap"),
                SubtitleKind::Unknown => line,
            };
            line.tail(&s.common, &[])
        }
        Track::Other { index, codec_type } => line
            .head(*index, codec_type, None)
            .field(Role::Text, "(unsupported)"),
    };

    th.render(&line.finish())
}

/// The table's line: fields two spaces apart
trait Table: Sized {
    fn field(self, role: Role, text: impl Into<String>) -> Self;
    fn head(self, index: impl std::fmt::Display, kind: &str, class: Option<TrackKind>) -> Self;
    fn tail(self, c: &TrackCommon, extra_flags: &[(&str, bool)]) -> Self;
}

impl Table for Line {
    fn field(self, role: Role, text: impl Into<String>) -> Line {
        let line = if self.is_empty() {
            self
        } else {
            self.joiner("  ")
        };
        line.span(role, text)
    }

    /// `#0  video     `: padded before styling, since format widths would
    /// count the codes as characters
    fn head(self, index: impl std::fmt::Display, kind: &str, class: Option<TrackKind>) -> Line {
        self.quiet(format!("{:<3} ", format!("#{index}")))
            .span(Role::Kind(class), format!("{kind:<10}"))
    }

    fn tail(self, c: &TrackCommon, extra_flags: &[(&str, bool)]) -> Line {
        let language = c
            .language_ietf
            .as_deref()
            .filter(|l| *l != "und")
            .or(c.language.as_deref());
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
        let flags = (!flags.is_empty()).then(|| format!("[{}]", flags.join(", ")));

        self.maybe(c.bit_rate, |l, b| l.field(Role::Text, format_bitrate(b)))
            .maybe(language, |l, lang| l.field(Role::Text, lang))
            .maybe(c.title.as_deref(), |l, t| {
                l.field(Role::Quiet, format!("{t:?}"))
            })
            .maybe(flags, |l, f| l.field(Role::Flags, f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remuxkit_core::probe::{
        AudioTrack, BitstreamInfo, ColorInfo, ContainerInfo, DvProfile, Hdr10Info, SubtitleTrack,
        VideoTrack,
    };
    use remuxkit_core::testing::{fixture, info, numbered_chapters};

    fn common(index: u32, codec: &str) -> TrackCommon {
        let mut c = remuxkit_core::testing::common(index);
        c.codec = codec.to_owned();
        c.language = Some("eng".to_owned());
        c.default = true;
        c
    }

    #[test]
    fn renders_video_line() {
        let t = Track::Video(Box::new(VideoTrack {
            common: common(0, "hevc"),
            width: 3840,
            height: 2160,
            cropping: None,
            sample_aspect: None,
            turned_by_container: false,
            pose: None,
            display_size: None,
            pix_fmt: Some("yuv420p10le".to_owned()),
            bit_depth: Some(10),
            profile: None,
            level: None,
            frame_rate: Some("24000/1001".parse().unwrap()),
            average_frame_rate: Some("24000/1001".parse().unwrap()),
            color: ColorInfo::default(),
            chroma_location: None,
            hdr: HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }),
            hdr10: Some(Hdr10Info {
                max_cll: Some(1114),
                max_fall: Some(109),
                min_luminance: Some(0.005),
                max_luminance: Some(4000.0),
                mastering_primaries: None,
            }),
            dovi: None,
            bitstream: None,
            rpu: None,
            coded: None,
            header: None,
            av1_in_band: None,
            av1_scalable: false,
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
            bit_depth: Some(24),
            profile: Some("Dolby TrueHD + Dolby Atmos".to_owned()),
            spatial: SpatialAudio::Atmos {
                objects: Some(11),
                bed: Some("LFE".to_owned()),
            },
            extended_surround: None,
            dialnorm: None,
            first_frame: None,
            starts_with_a_frame: None,
            bytes_ahead_of_a_frame: None,
        });

        assert_eq!(
            render_track(&t, &Theme::plain()),
            "#1  audio       truehd (Dolby TrueHD + Dolby Atmos)  11 objects + LFE bed  7.1  24-bit  48 kHz  3.2 Mb/s  eng  \"TrueHD Atmos 7.1\"  [default]"
        );
    }

    fn audio(c: TrackCommon) -> Track {
        Track::Audio(AudioTrack {
            common: c,
            channels: None,
            channel_layout: None,
            sample_rate: None,
            bit_depth: None,
            profile: None,
            spatial: SpatialAudio::None,
            extended_surround: None,
            dialnorm: None,
            first_frame: None,
            starts_with_a_frame: None,
            bytes_ahead_of_a_frame: None,
        })
    }

    #[test]
    fn renders_mismatch_warning() {
        let t = Track::Video(Box::new(VideoTrack {
            common: common(0, "hevc"),
            width: 1920,
            height: 1080,
            cropping: None,
            sample_aspect: None,
            turned_by_container: false,
            pose: None,
            display_size: None,
            pix_fmt: None,
            bit_depth: None,
            profile: None,
            level: None,
            frame_rate: None,
            average_frame_rate: None,
            color: ColorInfo::default(),
            chroma_location: None,
            hdr: HdrFormat::Sdr,
            hdr10: None,
            dovi: None,
            bitstream: Some(BitstreamInfo {
                dv_rpu: true,
                ..Default::default()
            }),
            rpu: None,
            coded: None,
            header: None,
            av1_in_band: None,
            av1_scalable: false,
        }));
        let info = info(vec![t]);

        let out = render(&info, &Theme::plain());
        assert!(
            out.contains("\n    ! DV RPUs found in the bitstream, but no config record declared\n"),
            "got: {out:?}"
        );
    }

    #[test]
    fn renders_container_header() {
        let info = MediaInfo {
            chapters: SourceChapters::None,
            attachments: Vec::new(),
            container: ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                format_long_name: Some("Matroska / WebM".to_owned()),
                start_secs: Some(0.0),
                duration_secs: Some(11315.584),
                size_bytes: Some(34_215_479_539),
                bit_rate: Some(24_189_987),
                title: Some("The Green Mile (1999)".to_owned()),
                mp4_reader_failure: None,
                mp4_fragmented: false,
                text_encoding: None,
                text_read_from_a_copy: false,
                irregular_text_line: None,
                end_tag: None,
                end_tag_bytes: None,
                truehd_with_ac3: false,
                correction_file: false,
                h264_first_sps: None,
                avi_streams: None,
                flac_rate_unstated: false,
                attached_pictures: false,
                ogg: None,
                mpeg_video_starts_at_an_i_picture: false,
                ivf_frames_untimed: None,
                ivf_frame_out_of_order: None,
                ivf_frame_time_too_large: None,
                ivf_size_unstated: false,
                matroska_entries_unread: false,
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
    fn the_mp4_readers_reason_shows_once_under_the_header() {
        let info = MediaInfo {
            chapters: SourceChapters::None,
            attachments: Vec::new(),
            container: ContainerInfo {
                format: Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
                duration_secs: Some(60.0),
                mp4_reader_failure: Some("the file has no moov box".to_owned()),
                ..ContainerInfo::default()
            },
            tracks: vec![audio(common(0, "aac")), audio(common(1, "aac"))],
        };

        let out = render(&info, &Theme::plain());
        let note = info.container.mp4_reader_note().unwrap();
        assert!(
            out.starts_with(&format!(
                "Container  mov,mp4,m4a,3gp,3g2,mj2\nDuration   0:01:00\n! {note}\n\n#0  audio"
            )),
            "got: {out:?}"
        );

        // a fragmented file is read, for a remux alone
        let mut fragmented = info;
        fragmented.container.mp4_reader_failure = None;
        fragmented.container.mp4_fragmented = true;
        let out = render(&fragmented, &Theme::plain());
        let note = "! fragmented MP4: no extraction, no Dolby Vision or HDR10+ changes\n";
        assert!(out.contains(note), "got: {out:?}");
        assert_eq!(out.matches(&note).count(), 1);
    }

    #[test]
    fn the_chapters_are_counted_in_the_header_listed_under_details_and_held_in_the_json() {
        let mut info = info(vec![audio(common(0, "ac3"))]);
        info.chapters = numbered_chapters(2);

        let out = render(&info, &Theme::plain());
        assert!(
            out.starts_with("Chapters   2, numbered names\n\n#0  audio"),
            "got: {out:?}"
        );
        let details = render_details(&info, &Theme::plain());
        let list = "\nchapters\n\n  0:00:00.000  Chapter 01\n  0:01:00.000  Chapter 02\n";
        assert!(details.ends_with(list), "got: {details:?}");
        let json = serde_json::to_value(json_report(&info)).unwrap();
        assert_eq!(json["chapters"]["Plain"][1]["nanos"], 60_000_000_000u64);
        assert_eq!(json["chapters"]["Plain"][1]["name"], "Chapter 02");
    }

    #[test]
    fn renders_attachments_after_the_tracks() {
        let info = MediaInfo {
            chapters: SourceChapters::None,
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
        let info = info(vec![audio(c)]);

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
            cropping: None,
            sample_aspect: None,
            turned_by_container: false,
            pose: None,
            display_size: None,
            pix_fmt: None,
            bit_depth: None,
            profile: None,
            level: None,
            frame_rate: None,
            average_frame_rate: None,
            color: ColorInfo::default(),
            chroma_location: None,
            hdr: HdrFormat::Sdr,
            hdr10: None,
            dovi: None,
            bitstream: Some(BitstreamInfo {
                dv_rpu: true,
                ..Default::default()
            }),
            rpu: None,
            coded: None,
            header: None,
            av1_in_band: None,
            av1_scalable: false,
        }));
        let info = MediaInfo {
            chapters: SourceChapters::None,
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
            "#3  subtitle    subrip  text  eng  [forced, SDH]"
        );
    }
}
