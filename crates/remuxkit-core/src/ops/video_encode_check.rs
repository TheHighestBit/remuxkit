use super::encode::{LENGTH_SLACK_SECS, START_SLACK_SECS, length_bounds};
use crate::backends::ffmpeg::MOST_REORDERED_FRAMES;
use crate::job::Divergence;
use crate::probe::{Hdr10Info, Rational, VideoTrack};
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

/// One step of a mastering display's floor in AV1, in nits. A written
/// floor may be one step off its source's, however low it is. AV1 stores
/// a floor of 0.0001 nits as two steps, 0.000122 nits
const AV1_FLOOR_STEP: f64 = 1.0 / 16384.0;

/// One step of a mastering display's peak in AV1, in nits
const AV1_PEAK_STEP: f64 = 1.0 / 256.0;

/// What is wrong with `written`, the track ffmpeg made of `source` for
/// `encode`. The codec, the picture, its colour and its static HDR values
/// are checked. A track in a container also has its frame rate, its frame
/// count, its length and its start checked. `moved_secs` is given for
/// such a track. It is how far mkvmerge moves the times of the source
/// file, in seconds. A bare stream has no times and no frame count. A
/// value the probe does not know on either side is not checked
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

    if let (Some(expected), Some(actual)) = (static_values(source), static_values(written)) {
        push_if_different(&mut out, "MaxCLL", expected.max_cll, actual.max_cll);
        push_if_different(&mut out, "MaxFALL", expected.max_fall, actual.max_fall);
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
            if let (Some(expected), Some(actual)) = (expected, actual)
                && (actual - expected).abs() > (LUMINANCE_SLACK * expected.abs()).max(step)
            {
                let nits = |nits: f64| format!("{nits} nits");
                out.push(diverged(field, nits(expected), nits(actual)));
            }
        }
    }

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

/// The static HDR values of `video`. These are the first frame's values
/// when the probe read them, and the container's otherwise
fn static_values(video: &VideoTrack) -> Option<Hdr10Info> {
    let first_frame = video
        .bitstream
        .as_ref()
        .and_then(|bitstream| bitstream.hdr10);

    first_frame.or(video.hdr10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Track};
    use crate::spec::{PictureCrop, Preset, ScaleToFit, VideoCodec};
    use crate::testing::{hdr10, x265_encode};

    /// A probed 3840 by 2160 PQ picture of 1000 frames at 23.976 frames a
    /// second, with its static values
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
        video.hdr10 = Some(Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            min_luminance: Some(0.005),
            max_luminance: Some(1000.0),
            mastering_primaries: None,
        });
        video.common.frames = Some(1000);
        video.common.duration_secs = Some(41.7);
        video.common.start_secs = Some(0.083);

        *video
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

        // a value the probe does not know is not checked
        let mut unknown = source();
        unknown.pix_fmt = None;
        unknown.sample_aspect = None;
        unknown.hdr10 = None;
        unknown.common.frames = None;
        unknown.common.start_secs = None;
        assert_eq!(kept(x265_encode(), &unknown), Vec::<String>::new());
    }

    #[test]
    fn a_track_of_another_codec_is_reported_alone() {
        let mut written = source();
        written.common.codec = "vorbis".to_owned();
        written.width = 1;
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            preset: Preset::SvtAv1(4),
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
        let depth = divergence_of(|v| v.bit_depth = Some(8));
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

        // AV1 stores 0.005 nits as 82/16384, and may write no luminance
        let mut written = source();
        written.hdr10.as_mut().unwrap().min_luminance = Some(0.005_004_882_812_5);
        written.hdr10.as_mut().unwrap().max_luminance = None;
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
            ..BitstreamInfo::default()
        });
        assert_eq!(
            kept(x265_encode(), &written),
            ["MaxCLL: expected 1000, got 300"]
        );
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

        bare.bit_depth = Some(8);
        assert_eq!(
            lines(x265_encode(), &source(), &bare, None),
            ["bit depth: expected 10, got 8"]
        );
    }
}
