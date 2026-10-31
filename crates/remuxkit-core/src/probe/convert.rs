use super::types::*;
use crate::spec::VideoCodec;

impl From<RawFormat> for ContainerInfo {
    fn from(raw: RawFormat) -> Self {
        ContainerInfo {
            format: raw.format_name,
            start_secs: raw.start_time,
            duration_secs: raw.duration,
            size_bytes: raw.size,
            bit_rate: raw.bit_rate,
            title: raw.tags.get("title").cloned(),
            // from mkvmerge, attached later
            mkvmerge_reads: None,
        }
    }
}

impl From<RawFrame> for BitstreamInfo {
    fn from(f: RawFrame) -> Self {
        let has = |tag: &str| {
            f.side_data_list
                .iter()
                .any(|sd| sd.side_data_type.as_deref() == Some(tag))
        };

        // ffprobe's label is "HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"
        let hdr10plus = f.side_data_list.iter().find(|sd| {
            sd.side_data_type
                .as_deref()
                .is_some_and(|t| t.contains("SMPTE2094-40"))
        });

        BitstreamInfo {
            hdr10plus: hdr10plus.is_some(),
            dv_rpu: has("Dolby Vision RPU Data") || has("Dolby Vision Metadata"),
            hdr10: frame_hdr10(&f),
            hdr10plus_version: hdr10plus.and_then(|sd| sd.application_version),
            interlaced: f.interlaced_frame.unwrap_or(0) != 0,
            color: ColorInfo {
                primaries: f.color_primaries,
                transfer: f.color_transfer,
                matrix: f.color_space,
                range: f.color_range,
            },
            chroma_location: f.chroma_location,
        }
    }
}

/// Static HDR10 metadata carried as SEI on this frame
fn frame_hdr10(f: &RawFrame) -> Option<Hdr10Info> {
    let mut info = Hdr10Info::default();
    let mut present = false;

    for sd in &f.side_data_list {
        match sd.side_data_type.as_deref() {
            Some("Content light level metadata") => {
                present = true;
                info.max_cll = sd.max_content;
                info.max_fall = sd.max_average;
            }
            Some("Mastering display metadata") => {
                present = true;
                let m = &sd.mastering;
                info.min_luminance = m.min_luminance.and_then(Rational::to_f64);
                info.max_luminance = m.max_luminance.and_then(Rational::to_f64);
                info.mastering_primaries = mastering_primaries(m);
            }
            _ => {}
        }
    }

    present.then_some(info)
}

/// The primaries of the mastering display `m`. `None` when `m` leaves
/// out one of them
fn mastering_primaries(m: &RawMasteringDisplay) -> Option<MasteringPrimaries> {
    let coordinate = |value: Option<Rational>| value.and_then(Rational::to_f64);

    Some(MasteringPrimaries {
        red: (coordinate(m.red_x)?, coordinate(m.red_y)?),
        green: (coordinate(m.green_x)?, coordinate(m.green_y)?),
        blue: (coordinate(m.blue_x)?, coordinate(m.blue_y)?),
        white_point: (coordinate(m.white_point_x)?, coordinate(m.white_point_y)?),
    })
}

/// Merges container-native data from `mkvmerge -J`: track enrichment and
/// the attachment collection. An entry without an id cannot be addressed
/// and is dropped
pub(crate) fn attach_mkv_ident(info: &mut MediaInfo, ident: RawMkvIdent) {
    let container = &ident.container;
    info.container.mkvmerge_reads = (container.recognized)
        .zip(container.supported)
        .map(|(recognized, supported)| recognized && supported);

    info.attachments = ident
        .attachments
        .into_iter()
        .filter_map(|a| {
            Some(Attachment {
                id: a.id?,
                filename: a.file_name,
                mimetype: a.content_type,
                size: a.size,
                description: a.description.filter(|d| !d.is_empty()),
                uid: a.properties.uid,
            })
        })
        .collect();

    for mt in ident.tracks {
        let Some(id) = mt.id else { continue };
        let Some(track) = info.tracks.get_mut(id as usize) else {
            continue;
        };

        let type_ok = matches!(
            (&*track, mt.track_type.as_deref()),
            (Track::Video(_), Some("video"))
                | (Track::Audio(_), Some("audio"))
                | (Track::Subtitle(_), Some("subtitles"))
        );
        if !type_ok {
            continue;
        }

        let Some(c) = track.common_mut() else {
            continue;
        };
        let p = mt.properties;
        c.codec_id = p.codec_id;
        c.language_ietf = p.language_ietf;
        c.uid = p.uid;
        c.number = p.number;
        c.content_encoding_algorithms = p.content_encoding_algorithms;
        if let Track::Video(v) = track {
            v.header = Some(TrackHeader {
                default_duration: p.default_duration,
                color_primaries: p.color_primaries,
                color_transfer_characteristics: p.color_transfer_characteristics,
                color_matrix_coefficients: p.color_matrix_coefficients,
                color_range: p.color_range,
                chroma_siting: p.chroma_siting,
                max_content_light: p.max_content_light,
                max_frame_light: p.max_frame_light,
                min_luminance: p.min_luminance,
                max_luminance: p.max_luminance,
                chromaticity_coordinates: p.chromaticity_coordinates,
                white_color_coordinates: p.white_color_coordinates,
            });
        }
    }
}

/// Merges audio format intelligence from MediaInfo into the tracks
pub(crate) fn attach_mediainfo(tracks: &mut [Track], mi: RawMediaInfo) {
    // MediaInfo gives a bare stream's track no StreamOrder. It is the
    // file's only track
    let only = (tracks.len() == 1).then_some(0);
    for mt in mi.media.tracks {
        if mt.track_type.as_deref() != Some("Audio") {
            continue;
        }
        let Some(order) = mt.stream_order.or(only) else {
            continue;
        };
        let Some(Track::Audio(a)) = tracks.get_mut(order as usize) else {
            continue;
        };

        a.spatial = spatial_audio(&mt);
        a.extended_surround = extended_surround(&mt);
        a.dialnorm = mt.extra.dialnorm;
        a.commercial = mt.format_commercial;
    }
}

/// DTS-ES is signalled by the "ES" token in the additional features
/// ("ES XLL"). Surround EX is signalled by the settings mode "Dolby
/// Surround EX". A 2.0 track's "Dolby Surround" mode is a different flag
fn extended_surround(mt: &RawMediaInfoTrack) -> Option<ExtendedSurround> {
    let features = mt.format_additional_features.as_deref().unwrap_or("");

    if features.split_whitespace().any(|f| f == "ES") {
        Some(ExtendedSurround::DtsEs)
    } else if mt.format_settings_mode.as_deref() == Some("Dolby Surround EX") {
        Some(ExtendedSurround::SurroundEx)
    } else {
        None
    }
}

/// DTS:X is signalled by the "X" extension token in the additional
/// features ("XLL X"); Atmos by the commercial format name
fn spatial_audio(mt: &RawMediaInfoTrack) -> SpatialAudio {
    let commercial = mt.format_commercial.as_deref().unwrap_or("");
    let features = mt.format_additional_features.as_deref().unwrap_or("");

    if commercial.contains("DTS:X") || features.split_whitespace().any(|f| f == "X") {
        SpatialAudio::DtsX
    } else if commercial.contains("Atmos") {
        SpatialAudio::Atmos {
            objects: mt.extra.dynamic_objects,
            bed: mt.extra.bed_channels.clone(),
        }
    } else {
        SpatialAudio::None
    }
}

/// Adds first-frame analysis data to the `nth` video track
pub(crate) fn attach_bitstream(tracks: &mut [Track], nth: usize, frame: RawFrame) {
    let Some(v) = video_mut(tracks, nth) else {
        return;
    };

    let bs = BitstreamInfo::from(frame);
    if v.hdr == HdrFormat::Sdr
        && v.color.transfer.is_none()
        && matches!(
            bs.color.transfer.as_deref(),
            Some("smpte2084" | "arib-std-b67")
        )
    {
        v.hdr = HdrFormat::Hdr10;
    }
    if bs.hdr10plus && v.hdr == HdrFormat::Hdr10 {
        v.hdr = HdrFormat::Hdr10Plus;
    }
    // Remuxes often carry HDR10 metadata only as SEI
    if v.hdr10.is_none() {
        v.hdr10 = bs.hdr10;
    }
    v.bitstream = Some(bs);
}

/// Attaches what the `nth` video track's first RPU says.
/// Without a DOVI record, as on a bare stream, the RPU is the only word
/// on the profile
pub(crate) fn attach_rpu(tracks: &mut [Track], nth: usize, rpu: RpuInfo) {
    let Some(v) = video_mut(tracks, nth) else {
        return;
    };

    if v.dovi.is_none() {
        v.hdr = HdrFormat::DolbyVision(profile_without_record(rpu, v));
    }
    v.rpu = Some(rpu);
}

/// Attaches what the `nth` video track carries in its own AV1 stream
pub(crate) fn attach_av1_in_band(tracks: &mut [Track], nth: usize, in_band: Av1InBand) {
    if let Some(video) = video_mut(tracks, nth) {
        video.av1_in_band = Some(in_band);
    }
}

/// Marks the `nth` video track as a scalable AV1 stream
pub(crate) fn mark_av1_scalable(tracks: &mut [Track], nth: usize) {
    if let Some(video) = video_mut(tracks, nth) {
        video.av1_scalable = true;
    }
}

/// The profile of `video` by its first RPU, `rpu`, alone. An AV1 track is
/// profile 10, whatever its RPUs say. Only a record names a compatibility
/// id
pub(crate) fn profile_without_record(rpu: RpuInfo, video: &VideoTrack) -> DvProfile {
    if VideoCodec::of(video) == Some(VideoCodec::Av1) {
        return DvProfile::Other(10);
    }

    match rpu.profile {
        5 => DvProfile::P5,
        7 => DvProfile::P7,
        // the summary names no compatibility id
        p => DvProfile::Other(p),
    }
}

fn video_mut(tracks: &mut [Track], nth: usize) -> Option<&mut VideoTrack> {
    tracks
        .iter_mut()
        .filter_map(|t| match t {
            Track::Video(v) => Some(v.as_mut()),
            _ => None,
        })
        .nth(nth)
}

impl VideoTrack {
    /// Disagreements between declared metadata and the decoded bitstream
    pub fn mismatches(&self, container: &ContainerInfo) -> Vec<Mismatch> {
        let Some(bs) = &self.bitstream else {
            return Vec::new();
        };
        let mut out = Vec::new();

        match (self.dovi.is_some(), bs.dv_rpu) {
            (true, false) => out.push(Mismatch::DvDeclaredButNoRpu),
            // a bare stream has no container to declare one in
            (false, true) if !container.is_bare_stream() => {
                out.push(Mismatch::RpuWithoutConfigRecord);
            }
            _ => {}
        }

        if self.hdr10.is_some() && bs.hdr10.is_none() {
            out.push(Mismatch::Hdr10MetadataOnlyInContainer);
        }

        for (field, declared, bitstream) in [
            ("primaries", &self.color.primaries, &bs.color.primaries),
            ("transfer", &self.color.transfer, &bs.color.transfer),
            ("matrix", &self.color.matrix, &bs.color.matrix),
            ("range", &self.color.range, &bs.color.range),
        ] {
            if let (Some(d), Some(b)) = (declared, bitstream)
                && d != b
            {
                out.push(Mismatch::ColorDisagrees {
                    field,
                    declared: d.clone(),
                    bitstream: b.clone(),
                });
            }
        }

        out
    }
}

impl From<RawStream> for Track {
    fn from(raw: RawStream) -> Self {
        match raw.codec_type.as_str() {
            "video" => match (raw.width, raw.height) {
                (Some(w), Some(h)) => Track::Video(Box::new(VideoTrack {
                    width: w,
                    height: h,
                    cropping: container_crop(&raw),
                    sample_aspect: sample_aspect(&raw),
                    turned_by_container: turned_by_container(&raw),
                    pix_fmt: raw.pix_fmt.clone(),
                    bit_depth: raw
                        .bits_per_raw_sample
                        .and_then(|b| u8::try_from(b).ok())
                        .or_else(|| raw.pix_fmt.as_deref().and_then(pix_fmt_bit_depth)),
                    profile: raw.profile.clone(),
                    frame_rate: raw.r_frame_rate.filter(|r| r.den != 0 && r.num != 0),
                    color: ColorInfo {
                        primaries: raw.color_primaries.clone(),
                        transfer: raw.color_transfer.clone(),
                        matrix: raw.color_space.clone(),
                        range: raw.color_range.clone(),
                    },
                    chroma_location: raw.chroma_location.clone(),
                    dovi: dovi_info(&raw),
                    hdr: hdr_format(&raw),
                    hdr10: hdr10_info(&raw),
                    bitstream: None,     // attached later via frame analysis
                    rpu: None,           // attached later from the first RPU
                    header: None,        // attached later from mkvmerge
                    av1_in_band: None,   // attached later from the stream
                    av1_scalable: false, // read later from the stream
                    common: common(&raw),
                })),
                _ => other(raw),
            },
            "audio" => Track::Audio(AudioTrack {
                channels: raw.channels,
                channel_layout: raw.channel_layout.clone(),
                sample_rate: raw.sample_rate.and_then(|r| u32::try_from(r).ok()),
                bit_depth: raw.bits_per_raw_sample.and_then(|b| u8::try_from(b).ok()),
                profile: raw.profile.clone(),
                commercial: None, // from MediaInfo, attached later
                spatial: SpatialAudio::default(),
                extended_surround: None, // from MediaInfo, attached later
                dialnorm: None,          // from MediaInfo, attached later
                common: common(&raw),
            }),
            "subtitle" => Track::Subtitle(SubtitleTrack {
                kind: subtitle_kind(raw.codec_name.as_deref()),
                common: common(&raw),
            }),
            _ => other(raw),
        }
    }
}

/// ffprobe guesses the duration of a Matroska audio track that starts
/// late. The `DURATION` tag holds the track's own
fn duration_secs(raw: &RawStream) -> Option<f64> {
    let tagged = tag(raw, "DURATION").and_then(|s| s.parse::<TagDuration>().ok().map(|d| d.0));
    match raw.codec_type.as_str() {
        "audio" => tagged.or(raw.duration),
        _ => raw.duration.or(tagged),
    }
}

fn common(raw: &RawStream) -> TrackCommon {
    TrackCommon {
        index: raw.index,
        codec: raw.codec_name.clone().unwrap_or_else(|| "unknown".into()),
        codec_id: None,                    // from mkvmerge, attached later
        language_ietf: None,               // from mkvmerge, attached later
        uid: None,                         // from mkvmerge, attached later
        number: None,                      // from mkvmerge, attached later
        content_encoding_algorithms: None, // from mkvmerge, attached later
        language: tag(raw, "language").map(|s| s.to_ascii_lowercase()),
        title: tag(raw, "title"),
        default: raw.disposition.default != 0,
        forced: raw.disposition.forced != 0,
        hearing_impaired: raw.disposition.hearing_impaired != 0,
        visual_impaired: raw.disposition.visual_impaired != 0,
        commentary: raw.disposition.comment != 0,
        original: raw.disposition.original != 0,
        text_descriptions: raw.disposition.descriptions != 0,
        start_secs: raw.start_time,
        duration_secs: duration_secs(raw),
        bit_rate: raw
            .bit_rate
            .or_else(|| tag(raw, "BPS").and_then(|s| s.parse().ok())),
        size_bytes: tag(raw, "NUMBER_OF_BYTES").and_then(|s| s.parse().ok()),
        frames: tag(raw, "NUMBER_OF_FRAMES").and_then(|s| s.parse().ok()),
    }
}

fn tag(raw: &RawStream, key: &str) -> Option<String> {
    raw.tags.get(key).cloned().or_else(|| {
        raw.tags
            .iter()
            .find(|(k, _)| is_tag(k, key))
            .map(|(_, v)| v.clone())
    })
}

/// Whether `key` is the tag `name`, bare or with a language suffix like
/// `-eng`
fn is_tag(key: &str, name: &str) -> bool {
    key.strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// Whether the track's statistics tags were counted from a longer file.
/// Tags whose `_STATISTICS_WRITING_APP` is the file's `writing_app` were
/// counted from this file. Tags from another app were copied from an
/// earlier file. `NUMBER_OF_BYTES` at `BPS` gives how long a track they
/// were counted from. Copied tags are stale when that is longer than the
/// file's `duration`. Copied tags without both values are stale too
pub(crate) fn statistics_stale(
    raw: &RawStream,
    duration: Option<f64>,
    writing_app: Option<&str>,
) -> bool {
    let app = tag(raw, "_STATISTICS_WRITING_APP");
    if app.is_some_and(|app| Some(app.as_str()) == writing_app) {
        return false;
    }

    let number = |name| tag(raw, name)?.parse::<u64>().ok();
    let (Some(bytes), Some(bps), Some(duration)) =
        (number("NUMBER_OF_BYTES"), number("BPS"), duration)
    else {
        return true;
    };

    // BPS is rounded down, so this is the shortest track the tags fit.
    // The extra second allows for a track that ends just after the file's
    // duration
    let counted = bytes as f64 * 8.0 / (bps + 1) as f64;
    counted > duration + 1.0
}

/// Take the bit rate, byte count and frame count tags out of `raw`, so
/// those values are unknown. `DURATION` is a statistics tag too, but it
/// stays: ffmpeg copies the others from its source and writes its own
/// `DURATION`
pub(crate) fn drop_statistics(raw: &mut RawStream) {
    raw.tags.retain(|key, _| {
        !["BPS", "NUMBER_OF_BYTES", "NUMBER_OF_FRAMES"]
            .iter()
            .any(|name| is_tag(key, name))
    });
}

fn other(raw: RawStream) -> Track {
    Track::Other {
        index: raw.index,
        codec_type: raw.codec_type,
    }
}

fn container_crop(raw: &RawStream) -> Option<ContainerCrop> {
    raw.side_data_list
        .iter()
        .find_map(|sd| match sd {
            SideData::FrameCropping(c) => Some(ContainerCrop {
                left: c.crop_left,
                right: c.crop_right,
                top: c.crop_top,
                bottom: c.crop_bottom,
            }),
            _ => None,
        })
        .filter(|crop| *crop != ContainerCrop::default())
}

/// The shape of one pixel. ffprobe writes it as a ratio like `853:720`.
/// It writes `0:1` when it does not know the shape. That ratio is `None`
fn sample_aspect(raw: &RawStream) -> Option<Rational> {
    let (num, den) = raw.sample_aspect_ratio.as_deref()?.split_once(':')?;
    let (num, den) = (num.parse().ok()?, den.parse().ok()?);

    (num > 0 && den > 0).then_some(Rational { num, den })
}

/// The display matrix that leaves a picture as it is
const IDENTITY_MATRIX: [i64; 9] = [1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30];

/// Whether the stream has a display matrix that turns or flips its
/// picture. A matrix whose numbers cannot be read counts by its rotation
fn turned_by_container(raw: &RawStream) -> bool {
    raw.side_data_list.iter().any(|sd| match sd {
        SideData::DisplayMatrix(matrix) => {
            let numbers = matrix.displaymatrix.as_deref().and_then(matrix_numbers);
            match numbers {
                Some(numbers) => numbers != IDENTITY_MATRIX,
                None => matrix.rotation.is_some_and(|degrees| degrees.abs() >= 1.0),
            }
        }
        _ => false,
    })
}

/// The nine numbers of a display matrix as ffprobe prints it
fn matrix_numbers(printed: &str) -> Option<[i64; 9]> {
    let rows = printed.lines().filter_map(|line| line.split_once(':'));
    let numbers: Option<Vec<i64>> = rows
        .flat_map(|(_, row)| row.split_whitespace())
        .map(|number| number.parse().ok())
        .collect();

    numbers?.try_into().ok()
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
                info.mastering_primaries = mastering_primaries(m);
            }
            _ => {}
        }
    }

    present.then_some(info)
}

fn hdr_format(raw: &RawStream) -> HdrFormat {
    if let Some(d) = dovi_info(raw) {
        return HdrFormat::DolbyVision(DvProfile::of_record(d.profile, d.compat_id));
    }

    match raw.color_transfer.as_deref() {
        Some("smpte2084") | Some("arib-std-b67") => HdrFormat::Hdr10, // TODO split these up
        _ => HdrFormat::Sdr,
    }
}

/// Per-component bit depth derived from the pixel format name, for when
/// ffprobe omits `bits_per_raw_sample` (common for HEVC). Trailing digits
/// after a planar `p` marker are the depth ("yuv420p10le" -> 10); `None`
/// when the name cannot be interpreted confidently
pub(crate) fn pix_fmt_bit_depth(pix_fmt: &str) -> Option<u8> {
    let s = pix_fmt
        .strip_suffix("le")
        .or_else(|| pix_fmt.strip_suffix("be"))
        .unwrap_or(pix_fmt);

    // semi-planar "pNNN" family (p010, p216, ...): last two digits are the depth
    if let Some(digits) = s.strip_prefix('p')
        && digits.len() == 3
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return digits[1..].parse().ok().filter(|d| (8..=16).contains(d));
    }

    let run = s.len() - s.bytes().rev().take_while(u8::is_ascii_digit).count();
    if run == s.len() {
        return (!s.is_empty()).then_some(8);
    }

    match s[..run].ends_with('p').then(|| s[run..].parse::<u8>()) {
        Some(Ok(depth)) if (8..=16).contains(&depth) => Some(depth),
        _ => None,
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
                Some(dovi(10, 0, 4)),
                HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 4 }),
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
    fn track_size_comes_from_the_statistics_tag() {
        let mut r = raw("audio");
        r.tags
            .insert("NUMBER_OF_BYTES-eng".into(), "4457470172".into());
        r.tags.insert("BPS".into(), "3151000".into());
        r.tags
            .insert("DURATION".into(), "03:08:35.584000000".into());
        let c = common(&r);
        assert_eq!(c.size_bytes, Some(4_457_470_172));
        assert_eq!(c.size_estimate(), Some(4_457_470_172), "the tag wins");

        // no statistics tags: fall back to bit rate × duration
        let mut r = raw("audio");
        r.bit_rate = Some(640_000);
        r.duration = Some(10.0);
        let c = common(&r);
        assert_eq!(c.size_bytes, None);
        assert_eq!(c.size_estimate(), Some(800_000));

        r.duration = None;
        assert_eq!(common(&r).size_estimate(), None, "no duration, no estimate");

        let mut r = raw("audio");
        r.tags.insert("NUMBER_OF_BYTES".into(), "lots".into());
        assert_eq!(common(&r).size_bytes, None, "junk is ignored");
    }

    #[test]
    fn statistics_are_stale_when_another_app_counted_a_longer_file() {
        let stats = |app: &str, bytes: &str, bps: &str| {
            let mut r = raw("video");
            let tags = [
                ("_STATISTICS_WRITING_APP-eng", app),
                ("NUMBER_OF_BYTES-eng", bytes),
                ("NUMBER_OF_FRAMES-eng", "170000"),
                ("BPS-eng", bps),
                ("DURATION-eng", "00:00:10.000000000"),
            ];
            r.tags
                .extend(tags.map(|(key, value)| (key.to_owned(), value.to_owned())));
            r
        };
        let mkvmerge = Some("mkvmerge v101.0");
        let remuxkit = Some("remuxkit 0.0.0");
        let ffmpeg = Some("Lavf62.12.102");
        // 17 GB at 20 Mb/s lasts 6800 s
        let film = stats("mkvmerge v101.0", "17000000000", "20000000");
        let (film_secs, clip_secs) = (Some(6800.0), Some(10.0));

        assert!(
            !statistics_stale(&film, clip_secs, mkvmerge),
            "the file's own"
        );
        assert!(
            !statistics_stale(&film, film_secs, remuxkit),
            "copied with the track's blocks"
        );
        // 45 kB over 5440 s is 66.2 b/s, rounded down to 66
        let subtitles = stats("mkvmerge v101.0", "45000", "66");
        assert!(!statistics_stale(&subtitles, Some(5440.0), remuxkit));
        let mut no_bps = film.clone();
        no_bps.tags.remove("BPS-eng");
        assert!(statistics_stale(&no_bps, film_secs, remuxkit));

        // ffmpeg cut the clip from the film, and kept the film's tags
        let mut cut = film;
        assert!(statistics_stale(&cut, clip_secs, ffmpeg));
        drop_statistics(&mut cut);
        let c = common(&cut);
        assert_eq!((c.bit_rate, c.size_bytes, c.frames), (None, None, None));
        assert_eq!(
            c.duration_secs,
            Some(10.0),
            "ffmpeg writes its own DURATION"
        );
    }

    fn frame(side_data: &[&str]) -> RawFrame {
        RawFrame {
            side_data_list: side_data
                .iter()
                .map(|t| RawFrameSideData {
                    side_data_type: Some((*t).to_owned()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn video(r: RawStream) -> VideoTrack {
        let Track::Video(v) = Track::from(r) else {
            panic!("expected video track")
        };
        *v
    }

    fn raw_video() -> RawStream {
        let mut r = raw("video");
        r.width = Some(3840);
        r.height = Some(2160);
        r
    }

    #[test]
    fn mkv_ident_enriches_tracks() {
        let mut info = MediaInfo {
            container: ContainerInfo::default(),
            tracks: vec![Track::from(raw_video()), Track::from(raw("audio"))],
            attachments: Vec::new(),
        };

        let ident = RawMkvIdent {
            tracks: vec![
                RawMkvTrack {
                    id: Some(0),
                    track_type: Some("video".into()),
                    properties: RawMkvTrackProperties {
                        codec_id: Some("V_MPEGH/ISO/HEVC".into()),
                        language_ietf: Some("und".into()),
                        uid: Some(15_640_654_146_314_211_685),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                RawMkvTrack {
                    id: Some(1),
                    track_type: Some("subtitles".into()), // type mismatch: skipped
                    properties: RawMkvTrackProperties {
                        language_ietf: Some("pt-BR".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                RawMkvTrack {
                    id: Some(9), // out of range: skipped
                    ..Default::default()
                },
            ],
            attachments: vec![
                RawMkvAttachment {
                    id: Some(1),
                    file_name: Some("cover.jpg".into()),
                    content_type: Some("image/jpeg".into()),
                    size: Some(86_513),
                    description: Some(String::new()),
                    properties: RawMkvAttachmentProperties { uid: Some(77) },
                },
                RawMkvAttachment {
                    id: None, // unaddressable: dropped
                    file_name: Some("stray.ttf".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        attach_mkv_ident(&mut info, ident);

        let c = info.tracks[0].common().unwrap();
        assert_eq!(c.codec_id.as_deref(), Some("V_MPEGH/ISO/HEVC"));
        assert_eq!(c.language_ietf.as_deref(), Some("und"));
        assert_eq!(c.uid, Some(15_640_654_146_314_211_685));

        let c = info.tracks[1].common().unwrap();
        assert_eq!(c.language_ietf, None, "type mismatch must not merge");

        let [a] = &info.attachments[..] else {
            panic!("expected one attachment, got {:?}", info.attachments)
        };
        assert_eq!(a.id, 1);
        assert_eq!(a.filename.as_deref(), Some("cover.jpg"));
        assert_eq!(a.mimetype.as_deref(), Some("image/jpeg"));
        assert_eq!(a.size, Some(86_513));
        assert_eq!(
            a.description, None,
            "an empty description is no description"
        );
        assert_eq!(a.uid, Some(77));
    }

    #[test]
    fn mediainfo_enriches_audio() {
        let mut tracks = vec![Track::from(raw_video()), Track::from(raw("audio"))];

        let mi = RawMediaInfo {
            media: RawMediaInfoMedia {
                tracks: vec![
                    RawMediaInfoTrack {
                        track_type: Some("General".into()),
                        ..Default::default()
                    },
                    RawMediaInfoTrack {
                        track_type: Some("Audio".into()),
                        stream_order: Some(1),
                        format_commercial: Some("Dolby TrueHD with Dolby Atmos".into()),
                        format_additional_features: Some("16-ch".into()),
                        extra: RawMediaInfoExtra {
                            dynamic_objects: Some(11),
                            bed_channels: Some("LFE".into()),
                            dialnorm: None,
                        },
                        ..Default::default()
                    },
                    RawMediaInfoTrack {
                        track_type: Some("Audio".into()),
                        stream_order: Some(0), // points at a video track: skipped
                        format_commercial: Some("bogus".into()),
                        ..Default::default()
                    },
                ],
            },
        };

        attach_mediainfo(&mut tracks, mi);

        let Track::Audio(a) = &tracks[1] else {
            panic!("expected audio track")
        };
        assert_eq!(
            a.spatial,
            SpatialAudio::Atmos {
                objects: Some(11),
                bed: Some("LFE".to_owned())
            }
        );
        assert_eq!(
            a.commercial.as_deref(),
            Some("Dolby TrueHD with Dolby Atmos")
        );

        let Track::Video(v) = &tracks[0] else {
            panic!("expected video track")
        };
        assert!(v.common.title.is_none(), "video untouched");
    }

    #[test]
    fn mediainfo_enriches_a_bare_stream_without_a_stream_order() {
        let mut tracks = vec![Track::from(raw("audio"))];
        let mi = RawMediaInfo {
            media: RawMediaInfoMedia {
                tracks: vec![RawMediaInfoTrack {
                    track_type: Some("Audio".into()),
                    extra: RawMediaInfoExtra {
                        dialnorm: Some(-22),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
            },
        };

        attach_mediainfo(&mut tracks, mi);

        let Track::Audio(a) = &tracks[0] else {
            panic!("expected audio track")
        };
        assert_eq!(a.dialnorm, Some(-22));
    }

    #[test]
    fn spatial_audio_classification() {
        let track = |commercial: Option<&str>, features: Option<&str>| RawMediaInfoTrack {
            format_commercial: commercial.map(Into::into),
            format_additional_features: features.map(Into::into),
            ..Default::default()
        };

        let cases: &[(Option<&str>, Option<&str>, SpatialAudio)] = &[
            (None, None, SpatialAudio::None),
            (Some("DTS-HD Master Audio"), Some("XLL"), SpatialAudio::None),
            (
                Some("DTS-HD Master Audio"),
                Some("XLL X"),
                SpatialAudio::DtsX,
            ),
            (Some("DTS:X"), None, SpatialAudio::DtsX),
            (
                Some("Dolby TrueHD with Dolby Atmos"),
                Some("16-ch"), // the "ch" token must not read as an X extension
                SpatialAudio::Atmos {
                    objects: None,
                    bed: None,
                },
            ),
            (
                Some("Dolby Digital Plus with Dolby Atmos"),
                None,
                SpatialAudio::Atmos {
                    objects: None,
                    bed: None,
                },
            ),
        ];

        for (commercial, features, expected) in cases {
            assert_eq!(
                spatial_audio(&track(*commercial, *features)),
                *expected,
                "commercial: {commercial:?}, features: {features:?}"
            );
        }
    }

    #[test]
    fn extended_surround_classification() {
        let track = |features: Option<&str>, mode: Option<&str>| RawMediaInfoTrack {
            format_additional_features: features.map(Into::into),
            format_settings_mode: mode.map(Into::into),
            ..Default::default()
        };

        let cases: &[(Option<&str>, Option<&str>, Option<ExtendedSurround>)] = &[
            (None, None, None),
            (Some("XLL"), Some("16"), None),
            (Some("XLL X"), None, None),
            (Some("ES"), Some("16"), Some(ExtendedSurround::DtsEs)),
            (Some("ES XLL"), None, Some(ExtendedSurround::DtsEs)),
            (
                None,
                Some("Dolby Surround EX"),
                Some(ExtendedSurround::SurroundEx),
            ),
            (None, Some("Dolby Surround"), None),
        ];

        for (features, mode, expected) in cases {
            assert_eq!(
                extended_surround(&track(*features, *mode)),
                *expected,
                "features: {features:?}, mode: {mode:?}"
            );
        }
    }

    #[test]
    fn bitstream_info_from_frame() {
        let mut f = frame(&[
            "H.26[45] User Data Unregistered SEI message",
            "Mastering display metadata",
            "Content light level metadata",
            "Dolby Vision RPU Data",
            "Dolby Vision Metadata",
        ]);
        f.color_transfer = Some("smpte2084".into());
        f.interlaced_frame = Some(0);

        let bs = BitstreamInfo::from(f);
        assert!(bs.dv_rpu);
        assert!(bs.hdr10.is_some());
        assert!(!bs.hdr10plus);
        assert!(!bs.interlaced);
        assert_eq!(bs.color.transfer.as_deref(), Some("smpte2084"));

        let plus = BitstreamInfo::from(frame(&["HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"]));
        assert!(plus.hdr10plus);
        assert!(!plus.dv_rpu);
    }

    #[test]
    fn sei_hdr10_backfills_track() {
        let mut f = frame(&[]);
        f.side_data_list = vec![
            RawFrameSideData {
                side_data_type: Some("Content light level metadata".into()),
                max_content: Some(1114),
                max_average: Some(109),
                ..Default::default()
            },
            RawFrameSideData {
                side_data_type: Some("Mastering display metadata".into()),
                mastering: RawMasteringDisplay {
                    max_luminance: Some("4000/1".parse().unwrap()),
                    ..Default::default()
                },
                ..Default::default()
            },
        ];

        // no stream-level HDR10 side data at all, as remuxes often ship
        let mut tracks = vec![Track::from(raw_video())];
        attach_bitstream(&mut tracks, 0, f);

        let Track::Video(v) = &tracks[0] else {
            panic!("expected video track")
        };
        let h = v.hdr10.expect("backfilled from SEI");
        assert_eq!(h.max_cll, Some(1114));
        assert_eq!(h.max_fall, Some(109));
        assert_eq!(h.max_luminance, Some(4000.0));
        // and the healthy SEI-only direction raises no mismatch
        assert!(v.mismatches(&ContainerInfo::default()).is_empty());
    }

    #[test]
    fn frame_analysis_lands_on_the_nth_video() {
        let mut tracks = vec![
            Track::from(raw_video()),
            Track::from(raw("audio")),
            Track::from(raw_video()),
        ];

        attach_bitstream(&mut tracks, 1, frame(&["Dolby Vision RPU Data"]));

        let Track::Video(v) = &tracks[0] else {
            panic!("expected video track")
        };
        assert!(v.bitstream.is_none(), "not the target");
        let Track::Video(w) = &tracks[2] else {
            panic!("expected video track")
        };
        assert!(w.bitstream.as_ref().is_some_and(|b| b.dv_rpu));

        // beyond the last video track, nothing happens
        attach_bitstream(&mut tracks, 2, frame(&[]));
    }

    #[test]
    fn bitstream_transfer_backfills_classification() {
        // no declared transfer at all -> Sdr before frame analysis
        let mut tracks = vec![Track::from(raw_video())];
        let mut f = frame(&[]);
        f.color_transfer = Some("smpte2084".into());

        attach_bitstream(&mut tracks, 0, f);

        let Track::Video(v) = &tracks[0] else {
            panic!("expected video track")
        };
        assert_eq!(v.hdr, HdrFormat::Hdr10);
    }

    #[test]
    fn hdr10plus_upgrades_classification() {
        let mut r = raw_video();
        r.color_transfer = Some("smpte2084".into());
        let mut tracks = vec![Track::from(r)];

        attach_bitstream(
            &mut tracks,
            0,
            frame(&["HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"]),
        );
        let Track::Video(v) = &tracks[0] else {
            panic!("expected video track")
        };
        assert_eq!(v.hdr, HdrFormat::Hdr10Plus);
        assert!(v.bitstream.as_ref().unwrap().hdr10plus);

        // declared DV is never overwritten by the upgrade
        let mut r = raw_video();
        r.color_transfer = Some("smpte2084".into());
        r.side_data_list = vec![dovi(8, 0, 1)];
        let mut tracks = vec![Track::from(r)];
        attach_bitstream(
            &mut tracks,
            0,
            frame(&["HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"]),
        );
        let Track::Video(v) = &tracks[0] else {
            panic!("expected video track")
        };
        assert!(matches!(v.hdr, HdrFormat::DolbyVision(_)));
    }

    #[test]
    fn mismatch_detection() {
        let mkv = ContainerInfo::default();
        // DV declared, no RPUs in the bitstream
        let mut r = raw_video();
        r.side_data_list = vec![dovi(8, 0, 1)];
        let mut v = video(r);
        v.bitstream = Some(BitstreamInfo::default());
        assert_eq!(v.mismatches(&mkv), vec![Mismatch::DvDeclaredButNoRpu]);

        // RPUs found, nothing declared
        let mut v = video(raw_video());
        v.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            ..Default::default()
        });
        assert_eq!(v.mismatches(&mkv), vec![Mismatch::RpuWithoutConfigRecord]);
        // unless there is no container to declare it in
        for format in ["hevc", "ivf"] {
            let bare = ContainerInfo {
                format: Some(format.into()),
                ..Default::default()
            };
            assert!(bare.is_bare_stream());
            assert!(v.mismatches(&bare).is_empty(), "{:?}", bare.format);
        }
        assert!(!mkv.is_bare_stream());

        // HDR10 metadata only at container level
        let mut r = raw_video();
        r.side_data_list = vec![SideData::ContentLight(RawContentLight {
            max_content: Some(1114),
            ..Default::default()
        })];
        let mut v = video(r);
        v.bitstream = Some(BitstreamInfo::default());
        assert_eq!(
            v.mismatches(&mkv),
            vec![Mismatch::Hdr10MetadataOnlyInContainer]
        );

        // color disagreement, only when both sides are known
        let mut r = raw_video();
        r.color_transfer = Some("bt709".into());
        let mut v = video(r);
        v.bitstream = Some(BitstreamInfo {
            color: ColorInfo {
                transfer: Some("smpte2084".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            v.mismatches(&mkv),
            vec![Mismatch::ColorDisagrees {
                field: "transfer",
                declared: "bt709".into(),
                bitstream: "smpte2084".into(),
            }]
        );

        // no bitstream info, no mismatches; healthy file, no mismatches
        let mut r = raw_video();
        r.side_data_list = vec![dovi(8, 0, 1)];
        let mut v = video(r);
        assert!(v.mismatches(&mkv).is_empty());
        v.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            ..Default::default()
        });
        assert!(v.mismatches(&mkv).is_empty());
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
            }),
            SideData::MasteringDisplay(Box::new(RawMasteringDisplay {
                min_luminance: Some("5368709/1073741824".parse().unwrap()),
                max_luminance: Some("4000/1".parse().unwrap()),
                ..Default::default()
            })),
        ];

        let Track::Video(v) = Track::from(r) else {
            panic!("expected video track")
        };
        let h = v.hdr10.expect("hdr10 info present");
        assert_eq!(h.max_cll, Some(1114));
        assert_eq!(h.max_fall, Some(109));
        assert_eq!(h.max_luminance, Some(4000.0));
        assert!((h.min_luminance.unwrap() - 0.005).abs() < 1e-6);
        assert_eq!(h.mastering_primaries, None, "the record names no primaries");

        // P3 in a BT.2020 container, the white point D65
        let coordinate = |text: &str| Some(text.parse().unwrap());
        let mut display = RawMasteringDisplay {
            red_x: coordinate("34000/50000"),
            red_y: coordinate("16000/50000"),
            green_x: coordinate("13250/50000"),
            green_y: coordinate("34500/50000"),
            blue_x: coordinate("7500/50000"),
            blue_y: coordinate("3000/50000"),
            white_point_x: coordinate("15635/50000"),
            white_point_y: coordinate("16450/50000"),
            ..Default::default()
        };
        let p3 = MasteringPrimaries {
            red: (0.68, 0.32),
            green: (0.265, 0.69),
            blue: (0.15, 0.06),
            white_point: (0.3127, 0.329),
        };
        assert_eq!(mastering_primaries(&display), Some(p3));
        // without the white point's y
        display.white_point_y = None;
        assert_eq!(mastering_primaries(&display), None);

        let plain = raw("audio");
        assert!(hdr10_info(&plain).is_none(), "no side data, no info");
    }

    #[test]
    fn pix_fmt_bit_depths() {
        let cases: &[(&str, Option<u8>)] = &[
            ("yuv420p", Some(8)),
            ("yuvj420p", Some(8)),
            ("yuv420p10le", Some(10)),
            ("yuv444p12be", Some(12)),
            ("yuv420p16le", Some(16)),
            ("p010le", Some(10)),
            ("p216le", Some(16)),
            ("gray", Some(8)),
            // packed/semi-planar names whose digits are not a per-component
            ("nv12", None),
            ("rgb24", None),
            ("rgb48le", None),
            ("gray16le", None),
            ("x2rgb10le", None),
            ("yuyv422", None),
            ("yuv420p20le", None), // out-of-range depth marker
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
    fn a_containers_crop_is_taken_off_the_shown_size() {
        let with_record = |record: Option<RawFrameCropping>| {
            let mut r = raw_video();
            r.side_data_list = record.map(SideData::FrameCropping).into_iter().collect();
            video(r)
        };

        let bars = with_record(Some(RawFrameCropping {
            crop_top: 276,
            crop_bottom: 278,
            crop_left: 2,
            crop_right: 0,
        }));
        let crop = ContainerCrop {
            left: 2,
            right: 0,
            top: 276,
            bottom: 278,
        };
        assert_eq!(bars.cropping, Some(crop));
        assert_eq!((bars.width, bars.height), (3840, 2160));
        assert_eq!(bars.shown_size(), (3838, 1606));

        let no_side_cropped = with_record(Some(RawFrameCropping::default()));
        for uncropped in [with_record(None), no_side_cropped] {
            assert_eq!(uncropped.cropping, None);
            assert_eq!(uncropped.shown_size(), (3840, 2160));
        }
    }

    #[test]
    fn a_display_matrix_that_is_not_the_identity_turns_the_picture() {
        let with_matrix = |displaymatrix: Option<&str>, rotation: Option<f64>| {
            let mut r = raw_video();
            r.side_data_list = vec![SideData::DisplayMatrix(RawDisplayMatrix {
                displaymatrix: displaymatrix.map(str::to_owned),
                rotation,
            })];
            video(r).turned_by_container
        };
        let quarter_turn = "\n00000000:            0       65536           0\n00000001:       -65536           0           0\n00000002:            0           0  1073741824\n";
        let identity = "\n00000000:        65536           0           0\n00000001:            0       65536           0\n00000002:            0           0  1073741824\n";
        // a flip has no rotation, and ffmpeg applies it all the same
        let flip = "\n00000000:        65536           0           0\n00000001:            0      -65536           0\n00000002:            0           0  1073741824\n";

        assert!(with_matrix(Some(quarter_turn), Some(-90.0)));
        assert!(with_matrix(Some(flip), Some(0.0)));
        assert!(!with_matrix(Some(identity), Some(0.0)));
        assert!(with_matrix(None, Some(180.0)), "the rotation alone");
        assert!(!with_matrix(None, None));
        assert!(!video(raw_video()).turned_by_container);
    }

    #[test]
    fn a_pixel_shape_is_none_when_ffprobe_does_not_know_it() {
        let shaped = |ratio: Option<&str>| {
            let mut r = raw_video();
            r.sample_aspect_ratio = ratio.map(str::to_owned);
            video(r).sample_aspect
        };

        assert_eq!(
            shaped(Some("853:720")),
            Some(Rational { num: 853, den: 720 })
        );
        assert_eq!(shaped(Some("1:1")), Some(Rational { num: 1, den: 1 }));
        assert_eq!(shaped(Some("0:1")), None, "ffprobe does not know the shape");
        assert_eq!(shaped(Some("N/A")), None);
        assert_eq!(shaped(None), None);
    }

    #[test]
    fn video_missing_dimensions_lands_in_other() {
        let t = Track::from(raw("video"));
        assert!(matches!(t, Track::Other { .. }), "got: {t:?}");
    }
}
