use std::fs::File;
use std::path::Path;

use muxkit::{MatroskaFile, TrackEntry, id};

use super::tests::{run_clean, whole_job_tools};
use crate::probe;
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Intents, Preset, RemuxSpec, TrackRef, TrackTransform,
    VideoCodec, VideoEncode, VideoEncoder, VideoIntents, X265Preset,
};
use crate::testing::ffmpeg_to_file;
use crate::tools::Tools;

/// The entry of the track numbered `number` in the Matroska file `file`
fn entry_of(file: &Path, number: u64) -> TrackEntry {
    let read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let mut entries = read.tracks().iter();

    entries
        .find(|entry| entry.number() == Some(number))
        .unwrap()
        .clone()
}

/// The job that keeps every track of `source` in `output`, the track
/// `track` encoded by `intents`
async fn encoding(
    tools: &Tools,
    source: &Path,
    output: &Path,
    track: u64,
    intents: Intents,
) -> RemuxSpec {
    let probe = probe::probe_with(tools, source).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&probe, source, output);
    spec.transforms = vec![TrackTransform {
        track: TrackRef::input(track),
        intents,
    }];

    spec
}

/// A FLAC encode of a sound
fn flac() -> Intents {
    Intents::Audio(AudioIntents {
        sync: None,
        encode: Some(AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
            downmix: None,
        }),
    })
}

/// Runs with MKVToolNix in tools/. ffmpeg's QuickTime file states the
/// languages of its tracks in Macintosh codes, which remuxkit's MP4 reader
/// does not read. The probe reads English. An encode of the sound states
/// the probe's language, as every track of an MP4 file does whose entry
/// states none, and the job verifies clean
#[tokio::test]
async fn an_encode_of_a_quicktime_tracks_sound_states_the_language_the_probe_reads() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let tone = ["-f", "lavfi", "-i", "sine=duration=2", "-c:a", "aac"];
    let english = ["-metadata:s:a:0", "language=eng"];
    let source = ffmpeg_to_file(dir.path(), "in.mov", &[&tone[..], &english].concat());
    let output = dir.path().join("out.mkv");
    let spec = encoding(&tools, &source, &output, 0, flac()).await;
    run_clean(&tools, &spec).await;

    let written = probe::probe_with(&tools, &output).await.unwrap();
    let language = written
        .audio(0)
        .and_then(|sound| sound.common.language.clone());
    assert_eq!(language.as_deref(), Some("eng"));
}

/// Runs with MKVToolNix in tools/. A QuickTime file's picture of 320 by
/// 240 is shown at 16:9 by its `pasp`. ffmpeg writes its `tkhd` at the
/// pixel size for HEVC. The MP4 reader's entry then holds the display size
/// the `pasp` gives, 426.67, so 427, by 240. The encode keeps that size,
/// which shows the picture at 16:9 to within a pixel, and the job verifies
/// clean
#[tokio::test]
async fn an_encode_of_a_quicktime_picture_is_shown_at_the_aspect_of_its_pasp() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x240:rate=25:duration=1",
    ];
    let anamorphic = [
        "-c:v",
        "libx265",
        "-pix_fmt",
        "yuv420p",
        "-x265-params",
        "log-level=error",
        "-aspect",
        "16:9",
    ];
    let source = ffmpeg_to_file(dir.path(), "in.mov", &[&picture[..], &anamorphic].concat());
    let output = dir.path().join("out.mkv");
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
    let intents = Intents::Video(VideoIntents {
        encode: Some(x265),
        ..VideoIntents::default()
    });
    let spec = encoding(&tools, &source, &output, 0, intents).await;
    run_clean(&tools, &spec).await;

    let entry = entry_of(&output, 1);
    let video = entry.child(id::VIDEO).unwrap();
    let field = |field| {
        let fields = muxkit::ebml::children(video).unwrap();
        muxkit::ebml::uint_child(&fields, field).unwrap()
    };
    let shown = (
        field(id::DISPLAY_WIDTH),
        field(id::DISPLAY_HEIGHT),
        field(id::DISPLAY_UNIT),
    );
    assert_eq!(shown, (Some(427), Some(240), None));
}

/// Runs with MKVToolNix in tools/. ffmpeg's MP4 file of two sounds
/// disables the second. An encode of that sound keeps it disabled, as the
/// plain remux of the file keeps it
#[tokio::test]
async fn an_encode_of_a_disabled_mp4_track_is_disabled_as_its_plain_remux() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let tones = [
        "-f",
        "lavfi",
        "-i",
        "sine=duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=duration=2:frequency=880",
        "-map",
        "0",
        "-map",
        "1",
        "-c:a",
        "aac",
    ];
    let source = ffmpeg_to_file(dir.path(), "in.mp4", &tones);
    let plain = dir.path().join("plain.mkv");
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    run_clean(&tools, &RemuxSpec::keeping_all(&probe, &source, &plain)).await;
    let output = dir.path().join("out.mkv");
    let spec = encoding(&tools, &source, &output, 1, flac()).await;
    run_clean(&tools, &spec).await;

    let enabled = |file: &Path| {
        entry_of(file, 2)
            .child(id::FLAG_ENABLED)
            .map(<[u8]>::to_vec)
    };
    assert_eq!(enabled(&plain), Some(vec![0]));
    assert_eq!(enabled(&output), enabled(&plain));
}
