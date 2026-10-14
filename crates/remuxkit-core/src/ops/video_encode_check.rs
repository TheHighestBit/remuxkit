use super::encode::{LENGTH_SLACK_SECS, START_SLACK_SECS, length_bounds};
use crate::backends::ffmpeg::{MOST_REORDERED_FRAMES, encode_siting, is_known_siting};
use crate::job::Divergence;
use crate::probe::{ColourValue, Hdr10Info, MasteringPrimaries, Rational, VideoTrack};
use crate::spec::VideoEncode;

/// How far the display aspect of an encoded picture may be from its
/// source's, as a share of it. A scaled side is rounded to an even
/// number, and mkvmerge stores a display size in whole pixels
const DISPLAY_ASPECT_SLACK: f64 = 0.01;

/// How far an encoded track's frame rate may be from its source's, in
/// frames a second
const FRAME_RATE_SLACK: f64 = 0.005;

/// How far a mastering display's luminance may be from its source's, as
/// a share of it. AV1 stores the two luminances in other units than HEVC
const LUMINANCE_SLACK: f64 = 0.01;

/// One step of a chromaticity coordinate in HEVC
const HEVC_CHROMATICITY_STEP: f64 = 0.00002;

/// How far a written chromaticity coordinate may be from its source's.
/// A written coordinate may be one HEVC step off. AMF truncates it. The
/// rest is room for the float it is read as
const CHROMATICITY_SLACK: f64 = HEVC_CHROMATICITY_STEP + 0.000001;

/// One step of a mastering display's floor in AV1, in nits. A written
/// floor may be one step off its source's, however low it is. AV1 stores
/// a floor of 0.0001 nits as two steps, 0.000122 nits
const AV1_FLOOR_STEP: f64 = 1.0 / 16384.0;

/// One step of a mastering display's peak in AV1, in nits
const AV1_PEAK_STEP: f64 = 1.0 / 256.0;

/// What is wrong with `written`, the track ffmpeg made of `source` for
/// `encode`. The codec, the picture, its colour, its profile and its
/// static HDR values are checked. A track in a container also has its
/// frame rate, its frame count, its length and its start checked.
/// `moved_secs` is given for such a track. It is how far mkvmerge moves
/// the times of the source file, in seconds. A bare stream has no times
/// and no frame count. A static HDR value that `source` has and
/// `written` lacks is reported lost when the probe could have read it.
/// Any other value the probe does not know on either side is not checked
pub(super) fn check(
    encode: &VideoEncode,
    source: &VideoTrack,
    written: &VideoTrack,
    moved_secs: Option<f64>,
) -> Vec<Divergence> {
    // a track of another codec is not the encode, and every other check
    // would only say so again
    let codec = encode.codec.probe_name();
    if written.common.codec != codec {
        let actual = written.common.codec.clone();
        return vec![diverged("codec", codec.to_owned(), actual)];
    }

    let mut out = Vec::new();
    let (shown_width, shown_height) = source.shown_size();
    let expected_size = encode.picture_size(shown_width, shown_height);
    let written_size = written.shown_size();
    if written_size != expected_size {
        let size = |(width, height): (u32, u32)| format!("{width}x{height}");
        out.push(diverged(
            "picture size",
            size(expected_size),
            size(written_size),
        ));
    }

    // a crop changes the picture's shape, and a scale keeps it
    let cropped_size = match encode.crop {
        Some(crop) => crop.cropped_size(shown_width, shown_height),
        None => (shown_width, shown_height),
    };
    let expected = display_aspect(source.sample_aspect, cropped_size);
    let actual = display_aspect(written.sample_aspect, written_size);
    if let (Some(expected), Some(actual)) = (expected, actual)
        && (actual / expected - 1.0).abs() > DISPLAY_ASPECT_SLACK
    {
        let ratio = |aspect: f64| format!("{aspect:.3}");
        out.push(diverged("display aspect", ratio(expected), ratio(actual)));
    }

    // some decoders name a full-range picture `yuvj420p`. Others name it
    // `yuv420p` and give it the range `pc`. The range is checked on its
    // own
    let layout = |video: &VideoTrack| Some(video.pix_fmt.as_deref()?.replace("yuvj", "yuv"));
    push_if_different(&mut out, "pixel format", layout(source), layout(written));
    push_if_different(&mut out, "bit depth", source.bit_depth, written.bit_depth);

    let (colour, written_colour) = (&source.color, &written.color);
    let colours = [
        ("colour range", &colour.range, &written_colour.range),
        ("colour matrix", &colour.matrix, &written_colour.matrix),
        (
            "colour transfer",
            &colour.transfer,
            &written_colour.transfer,
        ),
        (
            "colour primaries",
            &colour.primaries,
            &written_colour.primaries,
        ),
        (
            "chroma siting",
            &source.chroma_location,
            &written.chroma_location,
        ),
    ];
    for (field, expected, actual) in colours {
        push_if_different(&mut out, field, expected.as_ref(), actual.as_ref());
    }

    // an encoder may declare colour the source leaves undeclared. AMF
    // wrote PQ and BT.2020 into the stream of such a 10-bit picture
    let values: [(&str, ColourValue); 3] = [
        ("colour primaries", |colour| &colour.primaries),
        ("colour transfer", |colour| &colour.transfer),
        ("colour matrix", |colour| &colour.matrix),
    ];
    for (field, value) in values {
        if source.declared_colour(value).is_none()
            && let Some(actual) = written.declared_colour(value)
        {
            out.push(diverged(field, "unknown".to_owned(), actual.to_owned()));
        }
    }

    // a first frame without a known siting has lost the source's. An AV1
    // stream that lost it declares no siting at all
    if let (Some(expected), Some(frame)) = (encode_siting(*encode, source), &written.bitstream) {
        let actual = (frame.chroma_location.as_deref())
            .filter(|siting| is_known_siting(siting))
            .unwrap_or("unspecified");
        if actual != expected {
            let field = "chroma siting in the stream";
            out.push(diverged(field, expected.to_owned(), actual.to_owned()));
        }
    }

    push_if_different(
        &mut out,
        "HEVC profile",
        hevc_profile_for_depth(written),
        written.profile.as_deref(),
    );

    out.extend(static_value_divergences(source, written));

    let Some(moved_secs) = moved_secs else {
        return out;
    };

    if let (Some(expected), Some(actual)) = (source.frame_rate, written.frame_rate)
        && let (Some(expected_fps), Some(actual_fps)) = (expected.to_f64(), actual.to_f64())
        && (actual_fps - expected_fps).abs() > FRAME_RATE_SLACK
    {
        out.push(diverged(
            "frame rate",
            expected.to_string(),
            actual.to_string(),
        ));
    }

    // a stream that starts on an open GOP has leading frames no decoder
    // can show, and the encode leaves them out
    if let (Some(expected), Some(actual)) = (source.common.frames, written.common.frames)
        && (actual > expected || expected - actual > MOST_REORDERED_FRAMES)
    {
        out.push(diverged("frames", expected.to_string(), actual.to_string()));
    }

    let length = written.common.duration_secs;
    if let (Some((shortest, longest)), Some(actual)) = (length_bounds(&source.common), length)
        && (actual < shortest - LENGTH_SLACK_SECS || actual > longest + LENGTH_SLACK_SECS)
    {
        let secs = |secs: f64| format!("{secs:.1} s");
        out.push(diverged("length", secs(longest), secs(actual)));
    }

    // the start is measured against the track's own source, not against
    // the first video track as an audio track's is. This track may be
    // that first video track
    let start = source.common.start_secs.map(|start| start + moved_secs);
    let late_by = START_SLACK_SECS + left_out_secs(source, written);
    if let (Some(expected), Some(actual)) = (start, written.common.start_secs)
        && (actual < expected - START_SLACK_SECS || actual > expected + late_by)
    {
        let secs = |secs: f64| format!("{secs:.3} s");
        out.push(diverged("start", secs(expected), secs(actual)));
    }

    out
}

/// How long the frames last that `written` has fewer than `source`, in
/// seconds. The encode leaves out the frames before a cut's first
/// keyframe, and the track then starts that much later at most. 0 when a
/// frame count or the frame rate is unknown
fn left_out_secs(source: &VideoTrack, written: &VideoTrack) -> f64 {
    let frames = (source.common.frames.zip(written.common.frames))
        .map_or(0, |(source, written)| source.saturating_sub(written));
    let frame_secs = (source.frame_rate.and_then(Rational::to_f64))
        .filter(|fps| *fps > 0.0)
        .map_or(0.0, |fps| 1.0 / fps);

    frames as f64 * frame_secs
}

fn diverged(field: &str, expected: String, actual: String) -> Divergence {
    Divergence {
        track: None,
        field: field.to_owned(),
        expected,
        actual,
    }
}

/// Adds a divergence of `field` to `out` when both values are known and
/// they differ
fn push_if_different<T: PartialEq + ToString>(
    out: &mut Vec<Divergence>,
    field: &str,
    expected: Option<T>,
    actual: Option<T>,
) {
    if let (Some(expected), Some(actual)) = (expected, actual)
        && expected != actual
    {
        out.push(diverged(field, expected.to_string(), actual.to_string()));
    }
}

/// The shown width over the shown height of a `width` by `height`
/// picture. `sample_aspect` is the shape of one pixel. `None` when it is
/// unknown
fn display_aspect(sample_aspect: Option<Rational>, (width, height): (u32, u32)) -> Option<f64> {
    let pixel = sample_aspect?.to_f64()?;

    (height > 0).then(|| f64::from(width) * pixel / f64::from(height))
}

/// The HEVC profile a 4:2:0 HEVC picture of `video`'s bit depth is
/// labelled with. `None` for another codec, another chroma layout, or
/// another depth
fn hevc_profile_for_depth(video: &VideoTrack) -> Option<&'static str> {
    let four_two_zero = video.pix_fmt.as_deref()?.contains("420");
    if video.common.codec != "hevc" || !four_two_zero {
        return None;
    }

    match video.bit_depth? {
        8 => Some("Main"),
        10 => Some("Main 10"),
        _ => None,
    }
}

/// What is wrong with the static HDR values of `written`, the encode of
/// `source`. A value `source` has and `written` lacks is reported lost
/// when the probe could have read it in `written`. The probe could have
/// read it when it read the first frame of `written`, or when the
/// container holds the light level or the mastering display the value
/// belongs to. A MaxCLL or a MaxFALL of 0 is unknown. A mastering display
/// without its primaries or its peak is never lost
fn static_value_divergences(source: &VideoTrack, written: &VideoTrack) -> Vec<Divergence> {
    let mut out = Vec::new();
    let Some(expected) = source.static_values() else {
        return out;
    };

    let actual = written.static_values().unwrap_or_default();
    let frame_read = written.bitstream.is_some();
    let container = written.hdr10.unwrap_or_default();
    let light_level_known = frame_read || has_light_level(&container);
    let display_known = frame_read || has_mastering_display(&container);
    // ffmpeg leaves an invalid luminance out. No encoder writes a display
    // without its primaries
    let display_complete = has_writable_display(&expected);

    let lights = [
        ("MaxCLL", expected.max_cll, actual.max_cll),
        ("MaxFALL", expected.max_fall, actual.max_fall),
    ];
    for (field, expected, actual) in lights {
        let Some(expected) = known_light(expected) else {
            continue;
        };
        match known_light(actual) {
            Some(actual) if actual != expected => {
                out.push(diverged(field, expected.to_string(), actual.to_string()));
            }
            None if light_level_known => out.push(lost(field, expected.to_string())),
            _ => {}
        }
    }

    let nits = |nits: f64| format!("{nits} nits");
    let luminances = [
        (
            "mastering display floor",
            expected.min_luminance,
            actual.min_luminance,
            AV1_FLOOR_STEP,
        ),
        (
            "mastering display peak",
            expected.max_luminance,
            actual.max_luminance,
            AV1_PEAK_STEP,
        ),
    ];
    for (field, expected, actual, step) in luminances {
        let Some(expected) = expected else {
            continue;
        };
        match actual {
            Some(actual)
                if (actual - expected).abs() > (LUMINANCE_SLACK * expected.abs()).max(step) =>
            {
                out.push(diverged(field, nits(expected), nits(actual)));
            }
            None if display_complete && display_known => out.push(lost(field, nits(expected))),
            _ => {}
        }
    }

    if let Some(expected) = expected.mastering_primaries {
        let field = "mastering display primaries";
        match actual.mastering_primaries {
            Some(actual) if !same_primaries(expected, actual) => {
                out.push(diverged(
                    field,
                    chromaticities(expected),
                    chromaticities(actual),
                ));
            }
            None if display_complete && display_known => {
                out.push(lost(field, chromaticities(expected)));
            }
            _ => {}
        }
    }

    // mkvmerge writes the source's header values into the container on its
    // own. Only the first frame shows a stream that lost them
    let written_frame_bare =
        (written.bitstream.as_ref()).is_some_and(|bitstream| bitstream.hdr10.is_none());
    if written_frame_bare && first_frame_hdr10(source).is_some_and(|values| is_writable(&values)) {
        out.push(lost("static HDR10 in the stream", "present".to_owned()));
    }

    out
}

/// The static HDR values the first frame of `video` carries. `None` when
/// the probe read no frame, or the frame carries none
fn first_frame_hdr10(video: &VideoTrack) -> Option<Hdr10Info> {
    video.bitstream.as_ref()?.hdr10
}

/// A divergence of `field`, which the output lacks
fn lost(field: &str, expected: String) -> Divergence {
    diverged(field, expected, "(none)".to_owned())
}

/// A light level in nits. `None` for 0, the value for unknown
fn known_light(level: Option<u32>) -> Option<u32> {
    level.filter(|level| *level > 0)
}

fn has_light_level(values: &Hdr10Info) -> bool {
    values.max_cll.is_some() || values.max_fall.is_some()
}

fn has_mastering_display(values: &Hdr10Info) -> bool {
    let luminance = values.min_luminance.is_some() || values.max_luminance.is_some();

    luminance || values.mastering_primaries.is_some()
}

/// Whether `values` hold the primaries and the peak of a mastering
/// display. An encoder writes no display without both
fn has_writable_display(values: &Hdr10Info) -> bool {
    values.mastering_primaries.is_some() && values.max_luminance.is_some()
}

/// Whether an encoder writes `values` into the stream. It writes a light
/// level with a known value, and a mastering display with its primaries
/// and its peak
fn is_writable(values: &Hdr10Info) -> bool {
    let light_level =
        known_light(values.max_cll).is_some() || known_light(values.max_fall).is_some();

    light_level || has_writable_display(values)
}

/// Whether two mastering displays have the same primaries and white
/// point. Each coordinate may be one HEVC step off
fn same_primaries(expected: MasteringPrimaries, actual: MasteringPrimaries) -> bool {
    let coordinates = |primaries: MasteringPrimaries| {
        let MasteringPrimaries {
            red,
            green,
            blue,
            white_point,
        } = primaries;
        [red, green, blue, white_point]
            .into_iter()
            .flat_map(|(x, y)| [x, y])
    };

    coordinates(expected)
        .zip(coordinates(actual))
        .all(|(expected, actual)| (actual - expected).abs() <= CHROMATICITY_SLACK)
}

/// `primaries` as `R(x, y) G(x, y) B(x, y) WP(x, y)`
fn chromaticities(primaries: MasteringPrimaries) -> String {
    let point = |(x, y): (f64, f64)| format!("({x}, {y})");
    let MasteringPrimaries {
        red,
        green,
        blue,
        white_point,
    } = primaries;

    format!(
        "R{} G{} B{} WP{}",
        point(red),
        point(green),
        point(blue),
        point(white_point)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Track};
    use crate::spec::{NvencPreset, PictureCrop, Preset, ScaleToFit, VideoCodec, VideoEncoder};
    use crate::testing::{hdr10, x265_encode};

    /// The BT.2020 primaries and the D65 white point
    const BT2020: MasteringPrimaries = MasteringPrimaries {
        red: (0.708, 0.292),
        green: (0.17, 0.797),
        blue: (0.131, 0.046),
        white_point: (0.3127, 0.329),
    };

    /// A probed 3840 by 2160 PQ picture of 1000 frames at 23.976 frames a
    /// second, with its static values in its container
    fn source() -> VideoTrack {
        let Track::Video(mut video) = hdr10(0) else {
            unreachable!()
        };
        (video.width, video.height) = (3840, 2160);
        video.sample_aspect = Some(Rational { num: 1, den: 1 });
        video.pix_fmt = Some("yuv420p10le".to_owned());
        video.bit_depth = Some(10);
        video.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
        video.color = ColorInfo {
            primaries: Some("bt2020".to_owned()),
            transfer: Some("smpte2084".to_owned()),
            matrix: Some("bt2020nc".to_owned()),
            range: Some("tv".to_owned()),
        };
        video.chroma_location = Some("topleft".to_owned());
        video.profile = Some("Main 10".to_owned());
        video.hdr10 = Some(Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            min_luminance: Some(0.005),
            max_luminance: Some(1000.0),
            mastering_primaries: Some(BT2020),
        });
        video.common.frames = Some(1000);
        video.common.duration_secs = Some(41.7);
        video.common.start_secs = Some(0.083);

        *video
    }

    /// The first frame of an encode of `source()`. Every encode writes the
    /// source's siting into its stream
    fn encoded_frame() -> BitstreamInfo {
        BitstreamInfo {
            chroma_location: Some("topleft".to_owned()),
            ..BitstreamInfo::default()
        }
    }

    fn lines(
        encode: VideoEncode,
        source: &VideoTrack,
        written: &VideoTrack,
        moved_secs: Option<f64>,
    ) -> Vec<String> {
        let found = check(&encode, source, written, moved_secs);

        found.iter().map(ToString::to_string).collect()
    }

    /// What `check` reports of `written`, kept in a container as the
    /// encode `encode` makes of `source()`
    fn kept(encode: VideoEncode, written: &VideoTrack) -> Vec<String> {
        lines(encode, &source(), written, Some(0.0))
    }

    /// The one line `check` reports once `edit` has changed the kept x265
    /// encode of `source()`
    fn divergence_of(edit: impl Fn(&mut VideoTrack)) -> String {
        let mut written = source();
        edit(&mut written);
        let mut found = kept(x265_encode(), &written);
        assert_eq!(found.len(), 1, "{found:?}");

        found.remove(0)
    }

    #[test]
    fn an_encode_that_keeps_its_source_s_picture_and_times_is_clean() {
        assert_eq!(kept(x265_encode(), &source()), Vec::<String>::new());

        // a full-range picture is named in two ways
        let mut full_range = source();
        full_range.pix_fmt = Some("yuvj420p".to_owned());
        let mut written = source();
        written.pix_fmt = Some("yuv420p".to_owned());
        assert_eq!(
            lines(x265_encode(), &full_range, &written, Some(0.0)),
            Vec::<String>::new()
        );

        // a value the probe does not know is not checked. Without the first
        // frame, the probe cannot know whether the stream lost the static
        // values
        let mut unknown = source();
        unknown.pix_fmt = None;
        unknown.sample_aspect = None;
        unknown.profile = None;
        unknown.hdr10 = None;
        unknown.common.frames = None;
        unknown.common.start_secs = None;
        assert_eq!(kept(x265_encode(), &unknown), Vec::<String>::new());
    }

    #[test]
    fn the_static_values_the_written_track_lacks_are_lost() {
        let mut bare = source();
        bare.hdr10 = None;
        bare.bitstream = Some(encoded_frame());
        assert_eq!(
            kept(x265_encode(), &bare),
            [
                "MaxCLL: expected 1000, got (none)",
                "MaxFALL: expected 400, got (none)",
                "mastering display floor: expected 0.005 nits, got (none)",
                "mastering display peak: expected 1000 nits, got (none)",
                "mastering display primaries: expected R(0.708, 0.292) G(0.17, 0.797) \
                 B(0.131, 0.046) WP(0.3127, 0.329), got (none)",
            ]
        );

        // the container holds the light level without its MaxFALL
        let mut half_lit = source();
        half_lit.hdr10.as_mut().unwrap().max_fall = None;
        assert_eq!(
            kept(x265_encode(), &half_lit),
            ["MaxFALL: expected 400, got (none)"]
        );

        // 0 is the value for unknown
        let mut unknown_light = source();
        unknown_light.hdr10.as_mut().unwrap().max_cll = Some(0);
        let mut written = source();
        written.hdr10.as_mut().unwrap().max_cll = Some(0);
        assert_eq!(
            lines(x265_encode(), &unknown_light, &written, Some(0.0)),
            Vec::<String>::new()
        );
        assert_eq!(
            kept(x265_encode(), &written),
            ["MaxCLL: expected 1000, got (none)"]
        );
    }

    #[test]
    fn a_mastering_display_without_its_primaries_or_its_peak_is_never_lost() {
        // ffmpeg leaves out the luminances of a display whose floor is above
        // its peak. An encoder then writes no display
        let mut swapped = source();
        let values = swapped.hdr10.as_mut().unwrap();
        (values.min_luminance, values.max_luminance) = (None, None);
        let mut written = source();
        let values = written.hdr10.as_mut().unwrap();
        values.mastering_primaries = None;
        (values.min_luminance, values.max_luminance) = (None, None);
        assert_eq!(
            lines(x265_encode(), &swapped, &written, Some(0.0)),
            Vec::<String>::new()
        );

        // a bake's expectation has an L6 peak, and no primaries when its
        // source had none
        let mut unprimaried = source();
        unprimaried.hdr10.as_mut().unwrap().mastering_primaries = None;
        assert_eq!(
            lines(x265_encode(), &unprimaried, &written, Some(0.0)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_primaries_may_be_one_step_off() {
        // a step is 0.00002. 0.31268 is one step off, 0.31266 two
        let with_white_x = |x: f64| {
            let mut written = source();
            let values = written.hdr10.as_mut().unwrap();
            values.mastering_primaries.as_mut().unwrap().white_point.0 = x;
            kept(x265_encode(), &written)
        };
        assert_eq!(with_white_x(0.31268), Vec::<String>::new());
        assert_eq!(
            with_white_x(0.31266),
            [
                "mastering display primaries: expected R(0.708, 0.292) G(0.17, 0.797) \
                 B(0.131, 0.046) WP(0.3127, 0.329), got R(0.708, 0.292) G(0.17, 0.797) \
                 B(0.131, 0.046) WP(0.31266, 0.329)"
            ]
        );
    }

    #[test]
    fn a_stream_that_lost_the_static_values_is_reported_by_its_first_frame() {
        let mut framed = source();
        framed.bitstream = Some(BitstreamInfo {
            hdr10: framed.hdr10,
            ..BitstreamInfo::default()
        });
        // mkvmerge wrote the values into the container all the same
        let mut written = source();
        written.bitstream = Some(encoded_frame());
        assert_eq!(
            lines(x265_encode(), &framed, &written, Some(0.0)),
            ["static HDR10 in the stream: expected present, got (none)"]
        );

        // the probe did not read the written first frame
        written.bitstream = None;
        assert_eq!(
            lines(x265_encode(), &framed, &written, Some(0.0)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_stream_s_siting_is_the_one_the_encode_gives_its_frames() {
        let sited = |siting: &str| {
            let mut video = source();
            video.bitstream = Some(BitstreamInfo {
                chroma_location: Some(siting.to_owned()),
                ..BitstreamInfo::default()
            });
            video
        };
        assert_eq!(
            lines(x265_encode(), &sited("topleft"), &sited("left"), Some(0.0)),
            ["chroma siting in the stream: expected topleft, got left"]
        );

        // a source whose container says topleft and whose stream says
        // nothing decodes as left. A scaled encode writes the container's
        // siting
        let scaled = VideoEncode {
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            ..x265_encode()
        };
        let mut written = sited("topleft");
        (written.width, written.height) = (1920, 1080);
        assert_eq!(
            lines(scaled, &sited("left"), &written, Some(0.0)),
            Vec::<String>::new()
        );

        // a GPU encode writes the container's siting into its stream
        let nvenc = VideoEncode {
            encoder: VideoEncoder::Nvenc,
            quality: 22,
            preset: Some(Preset::Nvenc(NvencPreset::P7)),
            ..x265_encode()
        };
        assert_eq!(
            lines(nvenc, &sited("left"), &sited("topleft"), Some(0.0)),
            Vec::<String>::new()
        );
        assert_eq!(
            lines(nvenc, &sited("left"), &sited("left"), Some(0.0)),
            ["chroma siting in the stream: expected topleft, got left"]
        );
    }

    #[test]
    fn a_ten_bit_hevc_picture_is_labelled_main_10() {
        let main = divergence_of(|v| v.profile = Some("Main".to_owned()));
        assert_eq!(main, "HEVC profile: expected Main 10, got Main");
    }

    #[test]
    fn a_track_of_another_codec_is_reported_alone() {
        let mut written = source();
        written.common.codec = "vorbis".to_owned();
        written.width = 1;
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            preset: Some(Preset::SvtAv1(4)),
            ..x265_encode()
        };

        assert_eq!(kept(av1, &written), ["codec: expected av1, got vorbis"]);
    }

    #[test]
    fn the_picture_is_the_cropped_and_scaled_one_in_its_source_s_shape() {
        let cropped = VideoEncode {
            crop: Some(PictureCrop {
                left: 0,
                right: 0,
                top: 276,
                bottom: 276,
            }),
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            ..x265_encode()
        };
        let mut written = source();
        (written.width, written.height) = (1920, 804);
        assert_eq!(kept(cropped, &written), Vec::<String>::new());

        (written.width, written.height) = (1920, 800);
        assert_eq!(
            kept(cropped, &written),
            ["picture size: expected 1920x804, got 1920x800"]
        );

        // the right size, shown in another shape
        (written.width, written.height) = (1920, 804);
        written.sample_aspect = Some(Rational { num: 4, den: 3 });
        assert_eq!(
            kept(cropped, &written),
            ["display aspect: expected 2.388, got 3.184"]
        );

        // ffmpeg takes the container's crop off the picture
        let mut letterboxed = source();
        letterboxed.cropping = Some(ContainerCrop {
            left: 0,
            right: 0,
            top: 280,
            bottom: 280,
        });
        let mut written = source();
        (written.width, written.height) = (3840, 1600);
        assert_eq!(
            lines(x265_encode(), &letterboxed, &written, Some(0.0)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_part_of_the_picture_and_its_colour_is_the_source_s() {
        let pix_fmt = divergence_of(|v| v.pix_fmt = Some("yuv420p".to_owned()));
        assert_eq!(pix_fmt, "pixel format: expected yuv420p10le, got yuv420p");
        // an 8-bit HEVC picture is labelled Main
        let depth =
            divergence_of(|v| (v.bit_depth, v.profile) = (Some(8), Some("Main".to_owned())));
        assert_eq!(depth, "bit depth: expected 10, got 8");
        let range = divergence_of(|v| v.color.range = Some("pc".to_owned()));
        assert_eq!(range, "colour range: expected tv, got pc");
        let matrix = divergence_of(|v| v.color.matrix = Some("bt709".to_owned()));
        assert_eq!(matrix, "colour matrix: expected bt2020nc, got bt709");
        let transfer = divergence_of(|v| v.color.transfer = Some("bt709".to_owned()));
        assert_eq!(transfer, "colour transfer: expected smpte2084, got bt709");
        let primaries = divergence_of(|v| v.color.primaries = Some("bt709".to_owned()));
        assert_eq!(primaries, "colour primaries: expected bt2020, got bt709");
        let siting = divergence_of(|v| v.chroma_location = Some("left".to_owned()));
        assert_eq!(siting, "chroma siting: expected topleft, got left");
    }

    #[test]
    fn the_static_values_are_the_ones_the_first_frame_carries() {
        let with =
            |edit: &dyn Fn(&mut Hdr10Info)| divergence_of(|v| edit(v.hdr10.as_mut().unwrap()));
        assert_eq!(
            with(&|values| values.max_cll = Some(4000)),
            "MaxCLL: expected 1000, got 4000"
        );
        assert_eq!(
            with(&|values| values.max_fall = Some(100)),
            "MaxFALL: expected 400, got 100"
        );
        assert_eq!(
            with(&|values| values.max_luminance = Some(4000.0)),
            "mastering display peak: expected 1000 nits, got 4000 nits"
        );
        assert_eq!(
            with(&|values| values.min_luminance = Some(0.05)),
            "mastering display floor: expected 0.005 nits, got 0.05 nits"
        );

        // AV1 stores 0.005 nits as 82/16384
        let mut written = source();
        written.hdr10.as_mut().unwrap().min_luminance = Some(0.005_004_882_812_5);
        assert_eq!(kept(x265_encode(), &written), Vec::<String>::new());

        // a floor of 0.0001 nits is 1.6 of AV1's steps. AV1 stores it as 2
        // steps, which passes. 4 steps are more than one step off
        let mut dark = source();
        dark.hdr10.as_mut().unwrap().min_luminance = Some(0.0001);
        let floor_of = |steps: f64| {
            let mut written = dark.clone();
            written.hdr10.as_mut().unwrap().min_luminance = Some(steps * AV1_FLOOR_STEP);
            lines(x265_encode(), &dark, &written, Some(0.0))
        };

        assert_eq!(floor_of(2.0), Vec::<String>::new());
        assert_eq!(
            floor_of(4.0),
            ["mastering display floor: expected 0.0001 nits, got 0.000244140625 nits"]
        );

        // the first frame's values come before the container's
        let mut written = source();
        written.bitstream = Some(BitstreamInfo {
            hdr10: Some(Hdr10Info {
                max_cll: Some(300),
                ..source().hdr10.unwrap()
            }),
            ..encoded_frame()
        });
        assert_eq!(
            kept(x265_encode(), &written),
            ["MaxCLL: expected 1000, got 300"]
        );

        // a first frame with a light level and no mastering display keeps the
        // container's display
        let mut written = source();
        let light_level = Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            ..Hdr10Info::default()
        };
        written.bitstream = Some(BitstreamInfo {
            hdr10: Some(light_level),
            ..encoded_frame()
        });
        assert_eq!(kept(x265_encode(), &written), Vec::<String>::new());
    }

    #[test]
    fn a_track_in_a_container_keeps_its_frames_and_its_times() {
        let rate = divergence_of(|v| v.frame_rate = Some(Rational { num: 500, den: 21 }));
        assert_eq!(rate, "frame rate: expected 24000/1001, got 500/21");

        // up to 16 leading frames may be left out
        let framed = |frames: u64| {
            let mut written = source();
            written.common.frames = Some(frames);
            kept(x265_encode(), &written)
        };
        assert_eq!(framed(984), Vec::<String>::new());
        assert_eq!(framed(983), ["frames: expected 1000, got 983"]);
        assert_eq!(framed(1001), ["frames: expected 1000, got 1001"]);

        let length = divergence_of(|v| v.common.duration_secs = Some(30.0));
        assert_eq!(length, "length: expected 41.7 s, got 30.0 s");

        // a video that mkvmerge counted from 0
        let start = divergence_of(|v| v.common.start_secs = Some(0.0));
        assert_eq!(start, "start: expected 0.083 s, got 0.000 s");

        // 9 frames left out of a cut: the track may start their length
        // later, 0.375 s, and no later
        let cut = |late_secs: f64| {
            let mut written = source();
            written.common.frames = Some(991);
            written.common.start_secs = Some(0.083 + late_secs);
            kept(x265_encode(), &written)
        };
        assert_eq!(cut(0.292), Vec::<String>::new());
        assert_eq!(cut(0.5), ["start: expected 0.083 s, got 0.583 s"]);
        let late = divergence_of(|v| v.common.start_secs = Some(0.375));
        assert_eq!(
            late, "start: expected 0.083 s, got 0.375 s",
            "no frame left out"
        );

        // mkvmerge moves an MP4's times to start at 0
        let mut moved = source();
        moved.common.start_secs = Some(0.0);
        assert_eq!(
            lines(x265_encode(), &source(), &moved, Some(-0.083)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_bare_stream_has_no_frame_count_and_no_times() {
        let mut bare = source();
        bare.frame_rate = Some(Rational { num: 25, den: 1 });
        bare.common.frames = None;
        bare.common.duration_secs = Some(1.0);
        bare.common.start_secs = Some(5.0);
        assert_eq!(
            lines(x265_encode(), &source(), &bare, None),
            Vec::<String>::new()
        );

        (bare.bit_depth, bare.profile) = (Some(8), Some("Main".to_owned()));
        assert_eq!(
            lines(x265_encode(), &source(), &bare, None),
            ["bit depth: expected 10, got 8"]
        );
    }
}
