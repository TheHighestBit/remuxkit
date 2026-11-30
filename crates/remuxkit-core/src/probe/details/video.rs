use super::compared::{SOURCES, colour_section, decimal_text, point_pair, static_hdr10_rows};
use super::ffprobe::ffprobe_section;
use super::{FieldValue, Fields, Section, SectionBody, common_section, mp4_section, yes_no};
use crate::probe::convert::declared_hdr10;
use crate::probe::display::format_fps;
use crate::probe::{
    Av1InBand, BitstreamInfo, ContainerCrop, ContainerInfo, DoviInfo, Enhancement, Hdr10Info,
    Level6, MasteringPrimaries, ProjectionPose, RpuInfo, TrackHeader, VideoLevel, VideoTrack,
};

pub(super) fn video_sections(video: &VideoTrack, container: &ContainerInfo) -> Vec<Section> {
    let VideoTrack {
        common,
        width,
        height,
        cropping,
        sample_aspect,
        turned_by_container,
        pose,
        display_size,
        pix_fmt,
        bit_depth,
        profile,
        level,
        frame_rate,
        average_frame_rate,
        color,
        chroma_location,
        hdr,
        hdr10,
        dovi,
        bitstream,
        rpu,
        coded,
        header,
        av1_in_band,
        av1_scalable,
    } = video;
    let empty_header = TrackHeader::default();
    let header = header.as_ref().unwrap_or(&empty_header);
    let empty_frame = BitstreamInfo::default();
    let frame = bitstream.as_ref().unwrap_or(&empty_frame);
    let BitstreamInfo {
        hdr10plus,
        dv_rpu,
        hdr10: frame_hdr10,
        hdr10plus_version,
        color: frame_color,
        chroma_location: frame_chroma_location,
        interlaced,
        ffprobe_frame,
    } = frame;
    let read = bitstream.is_some();
    // the probe reads the start of an HEVC or an AV1 stream it can open,
    // for its coded headers and its first RPU alike
    let stream_read = coded.is_some();
    // PICTURE shows the frame duration, COLOUR the colour and STATIC HDR10
    // the light values. A new field fails here until a section shows it
    let TrackHeader {
        default_duration: _,
        color_primaries: _,
        color_transfer_characteristics: _,
        color_matrix_coefficients: _,
        color_range: _,
        chroma_siting: _,
        max_content_light: _,
        max_frame_light: _,
        min_luminance: _,
        max_luminance: _,
        chromaticity_coordinates: _,
        white_color_coordinates: _,
    } = header;

    let mut sections = vec![common_section(common)];
    sections.extend(common.reader_facts_as_planned().as_ref().map(mp4_section));

    let mut picture = Fields::default();
    picture.text("stored size", format!("{width}×{height}"));
    picture.maybe("container crop", cropping.map(crop_text));
    let (shown_width, shown_height) = video.shown_size();
    picture.text("shown size", format!("{shown_width}×{shown_height}"));
    if let Some((width, height)) = display_size {
        picture.text("display size", format!("{width}×{height}"));
    }
    picture.maybe(
        "pixel aspect",
        sample_aspect.map(|r| format!("{}:{}", r.num, r.den)),
    );
    picture.yes_no("turned by container", *turned_by_container);
    if let Some(ProjectionPose { yaw, roll }) = pose {
        picture.text("pose", format!("yaw {yaw}° · roll {roll}°"));
    }
    picture.maybe("pixel format", pix_fmt.as_deref());
    picture.maybe("bit depth", bit_depth.map(|depth| depth.to_string()));
    picture.maybe("profile", profile.as_deref());
    level_fields(&mut picture, level.as_ref());
    picture.maybe(
        "frame rate",
        frame_rate.map(|r| format!("{} fps ({r})", format_fps(r))),
    );
    // a track of a constant frame rate has one rate
    let average = average_frame_rate.filter(|average| Some(average) != frame_rate.as_ref());
    if let Some(average) = average {
        let fps = format_fps(average);
        picture.text("average frame rate", format!("{fps} fps ({average})"));
    }
    picture.maybe(
        "frame duration",
        header.default_duration.map(|ns| format!("{ns} ns")),
    );
    picture.maybe("interlaced", read.then(|| yes_no(*interlaced)));
    sections.push(picture.section("PICTURE"));

    sections.push(colour_section(
        header,
        (color, chroma_location.as_deref()),
        coded.as_ref(),
        (frame_color, frame_chroma_location.as_deref()),
    ));

    let mut hdr_fields = Fields::default();
    hdr_fields.text("format", hdr.to_string());
    let hdr10plus = match (read, hdr10plus_version) {
        (false, _) => None,
        (true, Some(version)) => Some(format!("yes, version {version}")),
        (true, None) => Some(yes_no(*hdr10plus).to_owned()),
    };
    hdr_fields.maybe("HDR10+ in the first frame", hdr10plus);
    // the track's `hdr10` holds the frame's values when the stream
    // declares none, so the object ffprobe printed says what it declares
    let stream_hdr10 = match common.ffprobe.as_deref() {
        Some(stream) => declared_hdr10(stream),
        None => *hdr10,
    };
    let coded_hdr10 = coded.as_ref().and_then(|coded| coded.hdr10.as_ref());
    let static_hdr10 = static_hdr10_rows(
        header,
        stream_hdr10.as_ref(),
        coded_hdr10,
        frame_hdr10.as_ref(),
    );
    if static_hdr10
        .iter()
        .all(|row| row.values.iter().all(Option::is_none))
    {
        hdr_fields.text("static HDR10", "none");
    }
    sections.push(hdr_fields.section("HDR"));
    if static_hdr10
        .iter()
        .any(|row| row.values.iter().any(Option::is_some))
    {
        sections.push(Section {
            title: "STATIC HDR10",
            body: SectionBody::Compared {
                sources: SOURCES,
                rows: static_hdr10,
            },
        });
    }

    sections.push(dolby_vision_section(
        dovi.as_ref(),
        read.then_some(*dv_rpu),
        rpu.as_ref(),
        stream_read,
    ));

    let is_av1 = common.codec == "av1";
    if is_av1 || av1_in_band.is_some() || *av1_scalable {
        let mut av1 = Fields::default();
        match av1_in_band {
            Some(in_band) => av1_in_band_fields(&mut av1, in_band),
            None => av1.text("own stream", "not read"),
        }
        av1.yes_no("scalable", *av1_scalable);
        sections.push(av1.section("AV1"));
    }

    let mismatches = video.mismatches(container);
    if !mismatches.is_empty() {
        sections.push(Section {
            title: "WARNINGS",
            body: SectionBody::Notes(mismatches.iter().map(ToString::to_string).collect()),
        });
    }

    sections.extend(ffprobe_section("FFPROBE STREAM", common.ffprobe.as_deref()));
    sections.extend(ffprobe_section(
        "FFPROBE FIRST FRAME",
        ffprobe_frame.as_deref(),
    ));
    sections
}

fn level_fields(fields: &mut Fields, level: Option<&VideoLevel>) {
    let Some(VideoLevel { name, code, tier }) = level else {
        fields.push("level", FieldValue::Unknown);
        fields.push("tier", FieldValue::Unknown);
        return;
    };

    fields.text("level", format!("{name} ({code})"));
    fields.maybe("tier", tier.map(|tier| tier.to_string()));
}

/// `left 0 · right 0 · top 280 · bottom 280`
fn crop_text(crop: ContainerCrop) -> String {
    let ContainerCrop {
        left,
        right,
        top,
        bottom,
    } = crop;

    format!("left {left} · right {right} · top {top} · bottom {bottom}")
}

/// The Dolby Vision section. `rpus_in_frame` is `None` when the first frame
/// was not decoded. `stream_read` says whether the probe read the stream's
/// start, where it looks for the first RPU
fn dolby_vision_section(
    record: Option<&DoviInfo>,
    rpus_in_frame: Option<bool>,
    rpu: Option<&RpuInfo>,
    stream_read: bool,
) -> Section {
    let mut fields = Fields::default();
    match record {
        Some(DoviInfo {
            profile,
            level,
            rpu_present,
            el_present,
            bl_present,
            compat_id,
        }) => {
            fields.open("configuration record");
            fields.text("profile", profile.to_string());
            fields.text("level", level.to_string());
            fields.text("compatibility id", compat_id.to_string());
            fields.yes_no("RPU present", *rpu_present);
            fields.yes_no("base layer present", *bl_present);
            fields.yes_no("enhancement layer present", *el_present);
            fields.close();
        }
        None => fields.text("configuration record", "none"),
    }
    fields.maybe("RPUs in the first frame", rpus_in_frame.map(yes_no));

    match rpu {
        Some(RpuInfo {
            profile,
            enhancement,
            dm_version,
            active_area,
            level6,
            mapped,
            el_units,
            rpus_in_access_unit,
        }) => {
            fields.open("first RPU");
            fields.text("profile", profile.to_string());
            fields.text(
                "enhancement layer",
                match enhancement {
                    Some(Enhancement::Fel) => "FEL",
                    Some(Enhancement::Mel) => "MEL",
                    None => "none",
                },
            );
            let display_management = match dm_version {
                1 => format!("CM v2.9 ({dm_version})"),
                2 => format!("CM v4.0 ({dm_version})"),
                other => other.to_string(),
            };
            fields.text("display management", display_management);
            fields.maybe(
                "L5 active area",
                active_area.map(|[left, right, top, bottom]| {
                    format!("left {left} · right {right} · top {top} · bottom {bottom}")
                }),
            );
            match level6 {
                Some(Level6 {
                    max_display_mastering_luminance,
                    min_display_mastering_luminance,
                    max_content_light_level,
                    max_frame_average_light_level,
                }) => {
                    fields.open("L6");
                    fields.text(
                        "mastering peak (nits)",
                        max_display_mastering_luminance.to_string(),
                    );
                    fields.text(
                        "mastering floor (0.0001 nits)",
                        min_display_mastering_luminance.to_string(),
                    );
                    fields.text("MaxCLL (nits)", max_content_light_level.to_string());
                    fields.text("MaxFALL (nits)", max_frame_average_light_level.to_string());
                    fields.close();
                }
                None => fields.text("L6", "none"),
            }
            fields.yes_no("mapping changes the picture", *mapped);
            fields.yes_no("enhancement layer units beside it", *el_units);
            fields.text("RPUs in its access unit", rpus_in_access_unit.to_string());
            fields.close();
        }
        None if stream_read => fields.text("first RPU", "none"),
        None => fields.text("first RPU", "not read"),
    }

    fields.section("DOLBY VISION")
}

fn av1_in_band_fields(fields: &mut Fields, in_band: &Av1InBand) {
    let Av1InBand {
        chroma_sample_position,
        hdr10,
        dynamic_metadata_in_av1c,
    } = in_band;
    let siting = match chroma_sample_position {
        0 => "unknown (0)".to_owned(),
        1 => "left (1)".to_owned(),
        2 => "topleft (2)".to_owned(),
        other => other.to_string(),
    };
    fields.text("av1C siting", siting);
    fields.yes_no("dynamic metadata in the av1C", *dynamic_metadata_in_av1c);

    let Hdr10Info {
        max_cll,
        max_fall,
        min_luminance,
        max_luminance,
        mastering_primaries,
    } = hdr10;
    fields.open("static HDR10 of the first block");
    fields.maybe("MaxCLL (nits)", max_cll.map(|v| v.to_string()));
    fields.maybe("MaxFALL (nits)", max_fall.map(|v| v.to_string()));
    fields.maybe("mastering floor (nits)", min_luminance.map(decimal_text));
    fields.maybe("mastering peak (nits)", max_luminance.map(decimal_text));
    match mastering_primaries {
        Some(MasteringPrimaries {
            red,
            green,
            blue,
            white_point,
        }) => {
            for (name, xy) in [
                ("red", red),
                ("green", green),
                ("blue", blue),
                ("white point", white_point),
            ] {
                fields.text(name, point_pair(*xy).0);
            }
        }
        None => fields.push("mastering primaries", FieldValue::Unknown),
    }
    fields.close();
}
