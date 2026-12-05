use std::fs::File;
use std::path::{Path, PathBuf};

use muxkit::{MatroskaFile, ebml, id};

use super::tests::{run_clean, whole_job_tools};
use crate::probe;
use crate::spec::{
    Intents, Preset, RemuxSpec, TrackRef, TrackTransform, VideoCodec, VideoEncode, VideoEncoder,
    VideoIntents, X265Preset,
};
use crate::testing::{ffmpeg_to_file, run_mkvmerge};
use crate::tools::Tools;

/// The width and the height the picture of the Matroska file `file` is
/// shown at: its display size, else its pixel size. The display size is
/// in pixels or an aspect ratio
fn shown_size(file: &Path) -> (u64, u64) {
    let read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let video = read.tracks()[0].child(id::VIDEO).unwrap().to_vec();
    let fields = ebml::children(&video).unwrap();
    let field = |field_id| ebml::uint_child(&fields, field_id).unwrap();
    let pixels = (
        field(id::PIXEL_WIDTH).unwrap(),
        field(id::PIXEL_HEIGHT).unwrap(),
    );

    match (field(id::DISPLAY_WIDTH), field(id::DISPLAY_HEIGHT)) {
        (Some(width), Some(height)) => (width, height),
        _ => pixels,
    }
}

/// The shown width over the shown height of the picture of `file`
fn shown_aspect(file: &Path) -> f64 {
    let (width, height) = shown_size(file);

    width as f64 / height as f64
}

/// QuickTime files of the H.264 fixture `no-b-pictures.h264`, of 64 by 48
/// pixels. The SPS and the `pasp` of the first state the sample aspect
/// ratio 4:3, and those of the second 3:4. The third is the first in
/// fragments. The SPS of the fourth states 4:3, and its `pasp` square
/// pixels. The fifth is HEVC, whose SPS and `pasp` state 4:3. ffmpeg's
/// QuickTime writer gives each a `tkhd` of square pixels
fn sources(dir: &Path) -> Vec<PathBuf> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bare-h264");
    let fixture = fixtures.join("no-b-pictures.h264");
    let fixture = fixture.to_string_lossy();
    let of_ratio = |name: &str, ratio: &str, more: &[&str]| {
        let metadata = format!("h264_metadata=sample_aspect_ratio={ratio}");
        let copy = ["-i", &fixture, "-c", "copy", "-bsf:v", &metadata];
        ffmpeg_to_file(dir, name, &[&copy[..], more].concat())
    };
    let fragments = ["-aspect", "16:9", "-movflags", "frag_keyframe+empty_moov"];
    let hevc = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=25:duration=1",
        "-c:v",
        "libx265",
        "-x265-params",
        "log-level=error",
        "-aspect",
        "16:9",
    ];

    vec![
        of_ratio("wide.mov", "4/3", &["-aspect", "16:9"]),
        of_ratio("narrow.mov", "3/4", &["-aspect", "1:1"]),
        of_ratio("fragmented.mov", "4/3", &fragments),
        of_ratio("sps.mov", "4/3", &[]),
        ffmpeg_to_file(dir, "hevc.mov", &hevc),
    ]
}

/// The job that keeps every track of `source` in `output`
async fn plain(tools: &Tools, source: &Path, output: &Path) -> RemuxSpec {
    let probe = probe::probe_with(tools, source).await.unwrap();

    RemuxSpec::keeping_all(&probe, source, output)
}

/// Runs with MKVToolNix in tools/. The plain remux of a QuickTime file
/// shows its picture at the shape its `pasp` states, which overrides the
/// shape the stream states (ISO/IEC 14496-12, 12.1.4), a whole file and a
/// fragmented one alike. mkvmerge takes the aspect ratio of an H.264 SPS,
/// and not that of `pasp`. It takes no ratio of an HEVC record. The remux
/// shows a picture whose SPS and `pasp` agree as mkvmerge's does. It shows
/// the picture whose SPS states 4:3 and whose `pasp` states square pixels
/// at its pixels' size, and the HEVC picture at 4:3. mkvmerge's shows the
/// first at 4:3 and the second at its pixels' size. Each job verifies
/// clean
#[tokio::test]
async fn the_plain_remux_of_an_mp4_picture_shows_it_at_the_shape_of_its_pasp() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let text = |path: &Path| path.to_string_lossy().into_owned();

    let (mut shown, mut by_mkvmerge) = (Vec::new(), Vec::new());
    for source in sources(dir.path()) {
        let name = source.file_stem().unwrap().to_string_lossy().into_owned();
        let model = dir.path().join(format!("{name}-mkvmerge.mkv"));
        run_mkvmerge(
            &tools.mkvmerge,
            &["-q", "-o", &text(&model), &text(&source)],
        );
        let output = dir.path().join(format!("{name}-out.mkv"));
        run_clean(&tools, &plain(&tools, &source, &output).await).await;

        shown.push(shown_size(&output));
        by_mkvmerge.push(shown_size(&model));
    }

    // 64 by 48 pixels, widened by 4:3 or heightened by 4:3
    assert_eq!(shown, [(85, 48), (64, 64), (85, 48), (64, 48), (85, 48)]);
    assert_eq!(by_mkvmerge[..3], shown[..3]);
    assert_eq!(by_mkvmerge[3..], [(85, 48), (64, 48)]);
}

/// Runs with MKVToolNix in tools/. An encode of a QuickTime picture is
/// shown at the aspect of its plain remux, to within a whole pixel's
/// rounding: where its SPS and `pasp` give its pixels one shape, where
/// they give two, and where its `pasp` alone gives one. Each job verifies
/// clean
#[tokio::test]
async fn an_encode_of_an_mp4_picture_keeps_the_aspect_of_its_plain_remux() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let x265 = VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        quality: 30,
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    };

    let sources = sources(dir.path());
    for source in [&sources[0], &sources[1], &sources[3], &sources[4]] {
        let name = source.file_stem().unwrap().to_string_lossy().into_owned();
        let output = dir.path().join(format!("{name}-plain.mkv"));
        run_clean(&tools, &plain(&tools, source, &output).await).await;
        let encoded = dir.path().join(format!("{name}-encoded.mkv"));
        let mut spec = plain(&tools, source, &encoded).await;
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                encode: Some(x265),
                ..VideoIntents::default()
            }),
        }];
        run_clean(&tools, &spec).await;

        let (plain, encoded) = (shown_aspect(&output), shown_aspect(&encoded));
        // the plain remux rounds its display width to a whole pixel
        let pixel = 1.0 / 48.0;
        assert!(
            (encoded - plain).abs() <= pixel,
            "{name}: {encoded} {plain}"
        );
    }
}
