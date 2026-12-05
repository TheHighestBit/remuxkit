use std::fs::{self, File};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::MatroskaFile;

use super::mkvmerge_move_tests::video_edit_from_media_start;
use super::mp4_pass_tests::VIDEO;
use super::tests::{run_clean, whole_job_tools};
use super::video_encode_tests::{
    assert_carried_synthetic_metadata, assert_record_10_1, flac_audio,
};
use crate::dovi::write_real_source;
use crate::mp4::{CarryEditRefusal, EditList, Movie};
use crate::probe::{self, HdrFormat, MediaInfo, Mp4Answer, Mp4Refusal};
use crate::spec::{
    Destination, Extraction, Intents, Preset, RemuxSpec, TrackRef, TrackTransform, VideoEncode,
    VideoIntents, X265Preset,
};
use crate::testing::av1::DynamicHdrAv1Source;
use crate::testing::{
    self, Mp4EditShapes, PQ_COLOUR, beside_primed_aac, ffmpeg_to_file, plan_context, run_mkvmerge,
    svt_av1_encode, with_first_track_shown_a_frame_early, with_track_edits, without_track_edits,
    x265_encode,
};
use crate::tools::Tools;
use crate::warnings::{MetadataLossCause, Warning, warnings};

/// The options of each copy ffmpeg makes into MP4. They keep the Dolby
/// Vision record. The video's timescale is 24000, as in the web releases. A
/// frame of 24000/1001 then lasts 1001 ticks, and the reader's truncation
/// of a sample's times can leave one a nanosecond short of a half
/// millisecond
const COPIED: [&str; 4] = ["-strict", "unofficial", "-video_track_timescale", "24000"];

/// An MP4 file of the synthetic Dolby Vision source in one shape of its
/// video's edit list, and the carry's answer for that video
struct EditShape {
    name: &'static str,
    file: PathBuf,
    refusal: Option<CarryEditRefusal>,
    /// Whether the reader starts the video before 0
    starts_before_0: bool,
}

/// ffmpeg's MP4 `name` in `dir` of the video of `source`, a Matroska file
fn copied_into_mp4(dir: &Path, name: &str, source: &Path) -> PathBuf {
    let source = source.to_string_lossy().into_owned();
    let copy = ["-i", &source, "-c", "copy"];

    ffmpeg_to_file(dir, name, &[&copy[..], &COPIED].concat())
}

/// The shapes of an MP4 video's edit list on which ffmpeg's encode times
/// were pinned (`Mp4EditShapes`), a video without an edit list whose
/// offsets put a frame before 0, and one whose edit starts the media before
/// its first shown frame. They are written into `dir` of the Matroska file
/// `source`. The reader refuses the carry of five of them to an encode that
/// reads the file itself
fn edit_shapes(dir: &Path, source: &Path) -> Vec<EditShape> {
    // ffmpeg's default: the video's edit starts at its first shown frame
    let video = copied_into_mp4(dir, "video.mp4", source);
    let from_media_start = video_edit_from_media_start(dir, &video);
    let shapes = Mp4EditShapes::write(dir, &video, &COPIED, 2, "0.5");
    let early = dir.join("early.mp4");
    let no_edits = fs::read(&shapes.no_edits).unwrap();
    fs::write(&early, with_first_track_shown_a_frame_early(&no_edits)).unwrap();

    let shape = |name, file, refusal| EditShape {
        name,
        file,
        refusal,
        starts_before_0: false,
    };
    let empty_edit = Some(CarryEditRefusal::EmptyEdit);
    vec![
        shape("no edit list", shapes.no_edits, None),
        EditShape {
            starts_before_0: true,
            ..shape("offsets below 0 without an edit list", early, None)
        },
        shape(
            "one edit from the first frame",
            shapes.from_first_frame,
            None,
        ),
        shape(
            "one edit from the media's start, before the first shown frame",
            from_media_start,
            Some(CarryEditRefusal::MovedStart),
        ),
        shape(
            "one edit from the first frame, beside primed AAC",
            shapes.primed,
            None,
        ),
        shape(
            "one edit from the first frame, beside primed AAC at 44.1 kHz",
            shapes.primed_44100,
            None,
        ),
        shape(
            "a lossless cut",
            shapes.cut,
            Some(CarryEditRefusal::MovedStart),
        ),
        shape(
            "an end trim",
            shapes.end_trimmed,
            Some(CarryEditRefusal::TrimmedEnd),
        ),
        shape("an empty edit, then the media", shapes.delayed, empty_edit),
        shape(
            "an empty edit, then the media, beside primed AAC",
            shapes.delayed_beside_aac,
            empty_edit,
        ),
    ]
}

/// The job that writes every track of `file`, whose probe is `probe`, into
/// `output`, its video encoded by `encode`. Nothing else is asked of the
/// video, so the encode carries what it can
fn encoding(probe: &MediaInfo, file: &Path, output: &Path, encode: VideoEncode) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, file, output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        }),
    }];

    spec
}

/// A fast x265 encode
fn fast_x265() -> VideoEncode {
    VideoEncode {
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        ..x265_encode()
    }
}

/// The RPU file and the HDR10+ JSON that a job extracts of the video of
/// `file`, written into `dir` under `name`
async fn extracted_metadata(tools: &Tools, file: &Path, dir: &Path, name: &str) -> [Vec<u8>; 2] {
    extracted_metadata_of(tools, file, VIDEO, dir, name).await
}

/// The RPU file and the HDR10+ JSON that a job extracts of video `track` of
/// `file`, written into `dir` under `name`
async fn extracted_metadata_of(
    tools: &Tools,
    file: &Path,
    track: TrackRef,
    dir: &Path,
    name: &str,
) -> [Vec<u8>; 2] {
    let probe = probe::probe_with(tools, file).await.unwrap();
    let rpus = dir.join(format!("{name}.rpu.bin"));
    let json = dir.join(format!("{name}.json"));
    let mut spec = RemuxSpec::keeping_all_to(&probe, file, Destination::Untouched);
    spec.extracts = vec![
        Extraction::rpu(track, &rpus),
        Extraction::hdr10plus(track, &json),
    ];
    run_clean(tools, &spec).await;

    [fs::read(rpus).unwrap(), fs::read(json).unwrap()]
}

/// The time of each block of the first video track of the Matroska file
/// `file`, in the order of the times
fn video_times(file: &Path) -> Vec<Duration> {
    let mut read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let video = read.tracks()[0].number().unwrap();
    let mut times = Vec::new();
    while let Some((track, packet)) = read.next_packet().unwrap() {
        if track == video {
            times.push(packet.time);
        }
    }
    times.sort_unstable();

    times
}

/// The causes of the warnings of `spec` on `probe` that the video loses its
/// dynamic metadata
fn loss_causes(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<MetadataLossCause> {
    let found = warnings(spec, &plan_context(probe)).into_iter();
    let causes = found.filter_map(|warning| match warning {
        Warning::DynamicMetadataLost { cause, .. } => Some(cause),
        _ => None,
    });

    causes.collect()
}

/// Runs with mkvmerge in tools/. The encode of each shape of MP4 runs as
/// the plan runs it: the mux feeds the video to its encode as remuxkit's
/// MP4 reader reads it, so the carry's refusals of an edit list's shape do
/// not stand. The encode holds the frames of the plain remux of the video,
/// at their times, and every encoded frame takes its source frame's RPU
/// and HDR10+: those read out of the output are the plain remux's, byte for
/// byte. No warning speaks of a loss, and every job verifies clean
#[tokio::test]
async fn an_mp4_encode_holds_the_frames_and_the_metadata_of_its_plain_remux_in_each_shape() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    // large enough for SVT-AV1, and PQ, which HDR10+ in AV1 asks for
    write_real_source(
        &tools.ffmpeg,
        &tools.mkvmerge,
        dir.path(),
        &["scale=256:144", PQ_COLOUR],
    );
    let source = dir.path().join("source.mkv");
    let read = |name: &str| fs::read(dir.path().join(name)).unwrap();
    let sources = [read("source.rpu.bin"), read("source.json")];
    // in microseconds, the frames keep their times of 24000/1001. Frame 12
    // lies 500.5 ms after the first, which ffmpeg rounds up
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let fine = dir.path().join("source-us.mkv");
    let stream = dir.path().join("source.hevc");
    let microseconds = [
        "-q",
        "-o",
        &text(&fine),
        "--timestamp-scale",
        "1000",
        &text(&stream),
    ];
    run_mkvmerge(&tools.mkvmerge, &microseconds);

    for (n, shape) in edit_shapes(dir.path(), &fine).into_iter().enumerate() {
        let name = shape.name;
        let probe = probe::probe_with(&tools, &shape.file).await.unwrap();
        let carry = probe
            .video(0)
            .and_then(|video| video.common.mp4)
            .map(|facts| facts.carry);
        let answer = match shape.refusal {
            Some(refusal) => Mp4Answer::Refused(Mp4Refusal::CarryEdit(refusal)),
            None => Mp4Answer::Served,
        };
        assert_eq!(carry, Some(answer), "{name}");
        if shape.starts_before_0 {
            let start = probe
                .video(0)
                .and_then(|video| video.common.mp4?.start_nanos);
            assert!(start.is_some_and(|start| start < 0), "{name}: {start:?}");
        }

        let output = dir.path().join(format!("encoded-{n}.mkv"));
        let spec = encoding(&probe, &shape.file, &output, fast_x265());
        spec.validate(&plan_context(&probe)).unwrap();
        assert_eq!(loss_causes(&spec, &probe), [], "{name}");
        run_clean(&tools, &spec).await;
        let written = probe::probe_with(&tools, &output).await.unwrap();
        let written_video = written.video(0).unwrap();
        assert!(
            matches!(written_video.hdr, HdrFormat::DolbyVision(_)),
            "{name}"
        );

        let plain = dir.path().join(format!("plain-{n}.mkv"));
        run_clean(&tools, &RemuxSpec::keeping_all(&probe, &shape.file, &plain)).await;
        assert_eq!(
            video_times(&output),
            video_times(&plain),
            "{name}: the frames"
        );
        let carried =
            extracted_metadata(&tools, &output, dir.path(), &format!("carried-{n}")).await;
        let copied = extracted_metadata(&tools, &plain, dir.path(), &format!("plain-{n}")).await;
        assert!(carried == copied, "{name}: the plain remux's metadata");
        assert!(copied == sources, "{name}: the source's metadata");
    }

    // an AV1 encode carries them too, written as profile 10.1
    let video = copied_into_mp4(dir.path(), "av1-video.mp4", &source);
    let primed = beside_primed_aac(dir.path(), "av1-primed.mp4", &video, 48_000, 2, &COPIED);
    let probe = probe::probe_with(&tools, &primed).await.unwrap();
    let output = dir.path().join("av1.mkv");
    let fast_av1 = VideoEncode {
        quality: 50,
        preset: Some(Preset::SvtAv1(12)),
        ..svt_av1_encode()
    };
    run_clean(&tools, &encoding(&probe, &primed, &output, fast_av1)).await;
    let written = probe::probe_with(&tools, &output).await.unwrap();
    assert_record_10_1(&written, &output, "SVT-AV1 of an MP4");
    assert_carried_synthetic_metadata(&output);
}

/// Runs with mkvmerge in tools/. The carry reads an AV1 track of an MP4
/// out of the file, and writes its RPUs and its HDR10+ into an HEVC encode
#[tokio::test]
async fn an_hevc_encode_of_an_av1_mp4_carries_its_metadata() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let mp4 = copied_into_mp4(dir.path(), "av1.mp4", &source.matroska);
    let probe = probe::probe_with(&tools, &mp4).await.unwrap();
    let carry = probe
        .video(0)
        .and_then(|video| video.common.mp4)
        .map(|facts| facts.carry);
    assert_eq!(carry, Some(Mp4Answer::Served));

    let output = dir.path().join("hevc.mkv");
    let spec = encoding(&probe, &mp4, &output, fast_x265());
    assert_eq!(loss_causes(&spec, &probe), []);
    run_clean(&tools, &spec).await;
    let carried = extracted_metadata(&tools, &output, dir.path(), "carried").await;
    let sources = extracted_metadata(&tools, &mp4, dir.path(), "source").await;
    assert!(carried == sources, "the source's metadata");
}

/// Runs with mkvmerge in tools/. A video whose composition offsets go below
/// 0, without an edit list, starts a frame before 0. A job that keeps the
/// AAC beside it and extracts the video's encode alone moves the file by
/// the AAC, which leaves the video before 0. The carry moves it on to 0,
/// and every frame of the extracted encode takes its source frame's
/// metadata.
///
/// The AAC's encode to FLAC starts where the AAC does. ffmpeg's Matroska
/// muxer moves every track of a file whose first frame lies before 0. The
/// video's encode has a scratch file of its own, which starts at 0
#[tokio::test]
async fn the_encode_of_an_mp4_video_before_0_is_carried_into_its_extraction() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, dir.path(), &[]);
    let read = |name: &str| fs::read(dir.path().join(name)).unwrap();
    let sources = [read("source.rpu.bin"), read("source.json")];
    let source = dir.path().join("source.mkv");
    let video = copied_into_mp4(dir.path(), "video.mp4", &source);
    let without_edits = [&COPIED[..], &["-use_editlist", "0"]].concat();
    let beside = beside_primed_aac(dir.path(), "beside.mp4", &video, 48_000, 2, &without_edits);
    // the video's trak comes first, and the AAC has no ctts
    let early = dir.path().join("early.mp4");
    let shown_early = with_first_track_shown_a_frame_early(&fs::read(&beside).unwrap());
    fs::write(&early, shown_early).unwrap();
    let probe = probe::probe_with(&tools, &early).await.unwrap();
    let start = |track| {
        probe
            .track(track)
            .and_then(|(_, common)| common.mp4?.start_nanos)
    };
    assert!(start(0).is_some_and(|start| start < 0), "{:?}", start(0));
    assert_eq!(start(1), Some(0));

    let extracted = dir.path().join("encoded.hevc");
    let output = dir.path().join("audio.mkv");
    let mut spec = encoding(&probe, &early, &output, fast_x265());
    spec.transforms.push(flac_audio());
    spec.select_tracks(&[TrackRef::input(1)]).unwrap();
    spec.extracts = vec![Extraction::track(VIDEO, &extracted)];
    run_clean(&tools, &spec).await;
    let carried = extracted_metadata(&tools, &extracted, dir.path(), "carried").await;
    assert!(carried == sources, "the source's metadata");

    let written = probe::probe_with(&tools, &output).await.unwrap();
    let flac_start = written.audio(0).and_then(|audio| audio.common.start_secs);
    assert_eq!(flac_start, Some(0.0), "the FLAC starts where the AAC does");
}

/// Runs with mkvmerge in tools/. An MP4 holds the video of the synthetic
/// Dolby Vision source twice. The first copy's edit list starts its media
/// at 0, before its first shown frame. ffmpeg reads that frame at 0, and
/// mkvmerge two frames in, so the reader refuses it the carry. The second
/// copy has no edit list, and starts two frames in for both.
///
/// The job's move starts both videos at 0, and their encodes share a
/// scratch file. Each encode starts at 0 there. ffmpeg's Matroska muxer
/// would otherwise move the file, and the carry of the second video would
/// find no source frame at its encoded frames' times. Every frame of the
/// second takes its source frame's RPU and HDR10+
#[tokio::test]
async fn a_carry_pairs_its_frames_beside_a_video_edited_from_its_media_start() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, dir.path(), &[]);
    let read = |name: &str| fs::read(dir.path().join(name)).unwrap();
    let sources = [read("source.rpu.bin"), read("source.json")];
    let video = copied_into_mp4(dir.path(), "video.mp4", &dir.path().join("source.mkv"));
    let video = video.to_string_lossy().into_owned();
    let twice = [
        "-i", &video, "-i", &video, "-map", "0:v", "-map", "1:v", "-c", "copy",
    ];
    let twice = ffmpeg_to_file(dir.path(), "twice.mp4", &[&twice[..], &COPIED].concat());
    let bytes = fs::read(&twice).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let EditList::Media(edit) = movie.tracks[0].edits else {
        panic!("one media edit: {:?}", movie.tracks[0].edits)
    };
    let duration = u32::try_from(edit.segment_duration).unwrap();
    let from_media_start = with_track_edits(&bytes, 0, &[(duration, 0)]);
    let file = dir.path().join("from-media-start.mp4");
    fs::write(&file, without_track_edits(&from_media_start, 1)).unwrap();

    let probe = probe::probe_with(&tools, &file).await.unwrap();
    let facts = |id| probe.video(id).and_then(|video| video.common.mp4).unwrap();
    let moved_start = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);
    assert_eq!(facts(0).carry, Mp4Answer::Refused(moved_start));
    assert_eq!(facts(1).carry, Mp4Answer::Served);
    let reader_start = facts(0).start_nanos.unwrap();
    assert!(reader_start > 0, "{reader_start}");
    assert_eq!(facts(1).start_nanos, Some(reader_start));
    assert_eq!(probe.video(0).unwrap().common.start_secs, Some(0.0));

    let output = dir.path().join("encoded.mkv");
    let mut spec = encoding(&probe, &file, &output, fast_x265());
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::Video(VideoIntents {
            encode: Some(fast_x265()),
            ..VideoIntents::default()
        }),
    });
    run_clean(&tools, &spec).await;
    let written = probe::probe_with(&tools, &output).await.unwrap();
    let starts: Vec<Option<f64>> = (written.selectable())
        .map(|(_, common)| common.start_secs)
        .collect();
    assert_eq!(starts, [Some(0.0), Some(0.0)]);
    let second = TrackRef::input(1);
    let carried = extracted_metadata_of(&tools, &output, second, dir.path(), "carried").await;
    assert!(carried == sources, "the source's metadata");
}
