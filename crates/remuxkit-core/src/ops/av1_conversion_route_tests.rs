use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use matroska_demuxer::{Frame, MatroskaFile};

use super::av1_conversion_tests::{
    OFFSETS, av1_source, converting_spec, decoded_hdr10plus_alone, json_average, own_hdr10plus,
    run_into, static_config_obus, video_of, with_metadata_in_av1c, written_metadata,
};
use super::tests::{
    assert_hdr10plus_then_rpu_on_each_frame, muxed_with_tone, render, run_clean, whole_job_tools,
};
use super::video_encode_tests::assert_record_10_1;
use super::{compile, graph};
use crate::dovi::{IvfHeader, IvfReader, NalBuf, T35Buf, ivf_frame_times, rpu_info};
use crate::probe::{self, CodedHeaders, HdrFormat, MediaInfo, Track};
use crate::spec::{
    AudioIntents, Destination, DolbyVision, DvTarget, Extraction, Hdr10Plus, Intents, RemuxSpec,
    TrackRef, TrackSync, TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
};
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DecodedFrameMetadata, DynamicHdrAv1Source, IVF_HEADER,
    dav1d_frame_metadata, rpu_level1_average, write_ivf_at,
};
use crate::testing::{
    self, green_mile_in_av1, green_mile_in_ivf, hdr10plus_frame, hdr10plus_json, plan_context,
};

const VIDEO: TrackRef = TrackRef::input(0);

/// How far the tone beside the video is synced, in milliseconds
const TONE_SHIFT_MS: i64 = 100;

/// The intents that crop the RPUs by `OFFSETS`
fn level5() -> VideoIntents {
    VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(OFFSETS),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    }
}

/// The intents that drop the track's HDR10+
fn hdr10plus_dropped() -> VideoIntents {
    VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..VideoIntents::default()
    }
}

/// The time of each block of track `number` of the Matroska file `file`, in
/// its ticks, in file order
fn block_times(file: &Path, number: u64) -> Vec<u64> {
    let mut matroska = MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap();
    let mut frame = Frame::default();
    let mut times = Vec::new();
    while matroska.next_frame(&mut frame).unwrap() {
        if frame.track == number {
            times.push(frame.timestamp);
        }
    }

    times
}

/// The transform that syncs the tone by `TONE_SHIFT_MS`
pub(super) fn tone_synced() -> TrackTransform {
    TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::Audio(AudioIntents {
            sync: Some(TrackSync {
                shift_ms: TONE_SHIFT_MS,
                stretch: None,
            }),
            encode: None,
        }),
    }
}

/// Each frame of the synthetic source with its own RPU alone, as a drop of
/// its HDR10+ leaves it
fn rpus_alone(source: &DynamicHdrAv1Source) -> Vec<(Option<T35Buf>, Option<NalBuf>)> {
    (source.rpus.iter().cloned())
        .map(|rpu| (None, Some(rpu)))
        .collect()
}

/// Writes `in.json` into `dir`, an HDR10+ JSON of a frame for each of the
/// synthetic source's frames at `json_average`, and returns its path
fn written_json(dir: &Path) -> PathBuf {
    let json = dir.join("in.json");
    let frames: Vec<String> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(|frame| hdr10plus_frame(json_average(frame)))
        .collect();
    std::fs::write(&json, hdr10plus_json(&frames)).unwrap();

    json
}

/// The time of each frame of the synthetic source at 23.976 fps, in
/// milliseconds. Frame `k` lies `k` frames of 41,708,333 ns in, rounded to
/// the nearest millisecond. mkvmerge's mux of its IVF file puts its blocks
/// there [measured: mkvmerge v100]
fn frame_millis() -> Vec<u64> {
    let frames = 0..DYNAMIC_HDR_AV1_FRAMES as u64;

    frames
        .map(|frame| (frame * 41_708_333 + 500_000) / 1_000_000)
        .collect()
}

/// Asserts that each frame of `file`, in display order, keeps the HDR10+
/// of the synthetic source's frame and holds its RPU cropped by `OFFSETS`
fn assert_cropped_rpus(source: &DynamicHdrAv1Source, file: &Path) {
    for (frame, (t35, rpu)) in written_metadata(file).into_iter().enumerate() {
        assert_eq!(t35, own_hdr10plus(source)[frame], "frame {frame}");
        let rpu = rpu.expect("an RPU");
        let level1 = DynamicHdrAv1Source::level1_average(frame);
        assert_eq!(rpu_level1_average(&rpu), level1, "frame {frame}");
        let area = rpu_info(&rpu).unwrap().active_area;
        assert_eq!(area, Some(OFFSETS.offsets()), "frame {frame}");
    }
}

/// Runs with MKVToolNix in tools/. The synthetic AV1 source sits beside a
/// tone that is synced. The mux converts the track's frames as it writes
/// them, and makes the sync. The track's metadata changes as in the copy:
/// the RPUs removed, an L5 edit, HDR10+ dropped. Each job verifies clean.
/// The video's blocks keep their times, and the tone starts later
#[tokio::test]
async fn each_change_of_an_av1_track_beside_a_synced_tone_verifies_clean() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let input = muxed_with_tone(&tools, dir.path(), &source.matroska);
    let probe = probe::probe_with(&tools, &input).await.unwrap();
    // the job with `set`, into `<case>.mkv`
    let run = async |case: &str, set: VideoIntents| {
        let output = dir.path().join(format!("{case}.mkv"));
        let mut spec = converting_spec(&probe, &input, &output, set);
        spec.transforms.push(tone_synced());
        let written = run_into(&tools, &spec, &output).await;

        let video_times = block_times(&input, 1);
        assert_eq!(block_times(&output, 1), video_times, "{case}: the video");
        let tone_start = block_times(&input, 2)[0] + TONE_SHIFT_MS as u64;
        assert_eq!(block_times(&output, 2)[0], tone_start, "{case}: the tone");

        (output, written)
    };

    // the RPUs removed: the record goes, and libdav1d reads HDR10+ alone
    let removed = VideoIntents {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let (output, written) = run("removed", removed).await;
    let video = video_of(&written);
    assert_eq!(
        (video.hdr, video.rpu, video.dovi.is_some()),
        (HdrFormat::Hdr10Plus, None, false)
    );
    assert_eq!(dav1d_frame_metadata(&output), decoded_hdr10plus_alone());

    let (output, written) = run("level5", level5()).await;
    assert_record_10_1(&written, &output, "L5");
    assert_cropped_rpus(&source, &output);

    // each frame keeps its own RPU byte for byte
    let (output, written) = run("dropped", hdr10plus_dropped()).await;
    assert_record_10_1(&written, &output, "HDR10+ dropped");
    assert_eq!(written_metadata(&output), rpus_alone(&source));
}

/// Runs with MKVToolNix in tools/. The synthetic source's Matroska file
/// holds the first unit's RPU and HDR10+ in its av1C, as mkvmerge's mux of
/// an IVF file does. Its track is kept and extracted with an L5 edit. The
/// output's av1C keeps its other config OBUs alone. The pass writes the
/// extraction out of its copy, as it writes the track extracted alone: the
/// source's IVF file holds the same frames at the same times
#[tokio::test]
async fn a_kept_and_extracted_av1_track_loses_the_copy_of_its_metadata_in_its_av1c() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let muxed = with_metadata_in_av1c(&source, dir.path());
    let probe = probe::probe_with(&tools, &muxed).await.unwrap();
    assert!(
        video_of(&probe)
            .av1_in_band
            .unwrap()
            .dynamic_metadata_in_av1c
    );

    let (output, extracted) = (dir.path().join("out.mkv"), dir.path().join("out.ivf"));
    let mut spec = converting_spec(&probe, &muxed, &output, level5());
    spec.extracts.push(Extraction::track(VIDEO, &extracted));
    let written = run_into(&tools, &spec, &output).await;

    assert_record_10_1(&written, &output, "kept");
    assert_eq!(static_config_obus(&output), static_config_obus(&muxed));
    assert_cropped_rpus(&source, &output);
    let source_ivf = ivf_frame_times(&source.ivf).unwrap();
    assert_eq!(ivf_frame_times(&extracted).unwrap(), source_ivf);
    assert_cropped_rpus(&source, &extracted);
}

/// Runs with MKVToolNix in tools/. WebM keeps no Dolby Vision
/// record, so an AV1 track goes into it with its RPUs removed. It keeps its
/// HDR10+, or takes it from a JSON
#[tokio::test]
async fn an_av1_track_into_webm_loses_its_rpus_and_keeps_or_replaces_its_hdr10plus() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = av1_source(&tools, dir.path()).await;
    let json = written_json(dir.path());
    let removed = VideoIntents {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };

    let output = dir.path().join("removed.webm");
    let spec = converting_spec(&probe, &source.matroska, &output, removed.clone());
    let written = run_into(&tools, &spec, &output).await;
    assert!(video_of(&written).dovi.is_none(), "no record in WebM");
    assert_eq!(dav1d_frame_metadata(&output), decoded_hdr10plus_alone());

    let output = dir.path().join("json.webm");
    let from_json = VideoIntents {
        hdr10plus: Some(Hdr10Plus::File(json)),
        ..removed
    };
    let spec = converting_spec(&probe, &source.matroska, &output, from_json);
    run_into(&tools, &spec, &output).await;
    let json_alone: Vec<_> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(|frame| DecodedFrameMetadata {
            hdr10plus_averages: vec![json_average(frame)],
            dolby_vision_entries: 0,
        })
        .collect();
    assert_eq!(dav1d_frame_metadata(&output), json_alone);
}

/// Runs with MKVToolNix in tools/. The pass writes IVF of an
/// AV1 track it converts and extracts alone. Its header names the track's
/// picture and a rate its frames lie on. Each frame keeps its time: the
/// synthetic source's IVF file holds the same frames at the same times
#[tokio::test]
async fn an_av1_track_converted_and_extracted_alone_is_ivf_at_its_rate_and_times() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = av1_source(&tools, dir.path()).await;
    let extracted = dir.path().join("out.ivf");
    let mut spec = RemuxSpec::keeping_all_to(&probe, &source.matroska, Destination::Untouched);
    spec.extracts.push(Extraction::track(VIDEO, &extracted));
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(level5()),
    }];
    run_clean(&tools, &spec).await;

    let written = ivf_frame_times(&extracted).unwrap();
    assert_eq!(written, ivf_frame_times(&source.ivf).unwrap());
    assert_eq!(written.0, IVF_HEADER);
    assert_cropped_rpus(&source, &extracted);
}

/// Runs with MKVToolNix in tools/. An IVF input is converted
/// into IVF that keeps its file header and its frames' times, and libdav1d
/// reads the JSON written into it. Muxed into Matroska, the track's av1C
/// holds the first unit's sequence header and static values, and no
/// metadata of its frames. Its record is the pass's, at the level the
/// track's frame rate gives. Its DefaultDuration is that rate's, and its
/// blocks keep the frames' times, as mkvmerge's own mux numbers them
#[tokio::test]
async fn an_ivf_input_is_converted_into_ivf_and_muxed_into_matroska() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let probe = probe::probe_with(&tools, &source.ivf).await.unwrap();
    let json = written_json(dir.path());

    let extracted = dir.path().join("out.ivf");
    let mut spec = RemuxSpec::keeping_all_to(&probe, &source.ivf, Destination::Untouched);
    spec.extracts.push(Extraction::track(VIDEO, &extracted));
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            hdr10plus: Some(Hdr10Plus::File(json)),
            ..VideoIntents::default()
        }),
    }];
    run_clean(&tools, &spec).await;
    let ivf_times = ivf_frame_times(&source.ivf).unwrap();
    assert_eq!(ivf_frame_times(&extracted).unwrap(), ivf_times);
    let averages: Vec<u32> = (0..DYNAMIC_HDR_AV1_FRAMES).map(json_average).collect();
    assert_hdr10plus_then_rpu_on_each_frame(&extracted, &averages, |frame, rpu| {
        assert_eq!(rpu.profile, 8, "frame {frame}");
    });

    let output = dir.path().join("out.mkv");
    let spec = converting_spec(&probe, &source.ivf, &output, hdr10plus_dropped());
    let written = run_into(&tools, &spec, &output).await;
    assert_record_10_1(&written, &output, "muxed");
    // the static part of the av1C mkvmerge writes of the IVF file
    let muxed = with_metadata_in_av1c(&source, dir.path());
    assert_eq!(static_config_obus(&output), static_config_obus(&muxed));
    // 256 by 144 at 23.976 fps is level 1
    assert_eq!(video_of(&written).dovi.as_ref().map(|d| d.level), Some(1));
    let header = video_of(&written).header.as_ref().expect("a header");
    assert_eq!(header.default_duration, Some(41_708_333));
    assert_eq!(block_times(&output, 1), frame_millis());
    assert_eq!(written_metadata(&output), rpus_alone(&source));
}

/// Runs with MKVToolNix in tools/. An IVF file whose header
/// counts milliseconds holds the synthetic source's frames at 23.976 fps,
/// with four frames left out before the last. mkvmerge would number its
/// frames at the header's rate. Muxed into Matroska with HDR10+ dropped,
/// and kept and extracted, the job verifies clean. The track's
/// DefaultDuration and record are those of 23.976 fps. Its blocks lie at
/// the frames' times, the gap kept. The extraction keeps the file's header
/// and times
#[tokio::test]
async fn an_ivf_input_muxed_into_matroska_keeps_its_frames_times_whatever_its_headers_rate() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let (input, header, millis) = ivf_in_millis(&source, dir.path());
    let probe = probe::probe_with(&tools, &input).await.unwrap();

    let (output, extracted) = (dir.path().join("out.mkv"), dir.path().join("out.ivf"));
    let mut spec = converting_spec(&probe, &input, &output, hdr10plus_dropped());
    spec.extracts.push(Extraction::track(VIDEO, &extracted));
    let written = run_into(&tools, &spec, &output).await;

    assert_record_10_1(&written, &output, "muxed");
    assert_eq!(video_of(&written).dovi.as_ref().map(|d| d.level), Some(1));
    let entry = video_of(&written).header.as_ref().expect("a header");
    assert_eq!(entry.default_duration, Some(41_708_333));
    assert_eq!(block_times(&output, 1), millis);
    assert_eq!(written_metadata(&output), rpus_alone(&source));
    assert_eq!(ivf_frame_times(&extracted).unwrap(), (header, millis));
}

/// Writes `millis.ivf` into `dir`: the frames of `source` at 23.976 fps,
/// under a header that counts milliseconds, with four frames left out
/// before the last. Returns its path, its header and its frames' times
fn ivf_in_millis(source: &DynamicHdrAv1Source, dir: &Path) -> (PathBuf, IvfHeader, Vec<u64>) {
    let mut reader = IvfReader::new(File::open(&source.ivf).unwrap()).unwrap();
    let mut units = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        units.push(frame.unit);
    }

    let last = DYNAMIC_HDR_AV1_FRAMES as u64 - 1;
    let millis: Vec<u64> = (0..=last)
        .map(|frame| if frame == last { frame + 4 } else { frame })
        .map(|frame| (frame * 1001 + 12) / 24)
        .collect();
    let header = IvfHeader {
        rate: 1000,
        scale: 1,
        ..IVF_HEADER
    };
    let input = dir.join("millis.ivf");
    write_ivf_at(&input, header, &units, &millis);

    (input, header, millis)
}

/// Runs with MKVToolNix in tools/. remuxkit's muxer writes a
/// plain remux of an IVF file. Into Matroska, the track's av1C keeps its
/// sequence header and static values alone, as on mkvmerge's route. Its
/// frames keep their RPUs and HDR10+, and lie at the frames' times. The
/// track's DefaultDuration is that of 23.976 fps, whatever the header's
/// rate. Each job verifies clean. The
/// probe of an IVF file whose header counts milliseconds gives the length of
/// its frames
#[tokio::test]
async fn a_plain_remux_of_an_ivf_file_keeps_its_frames_times_and_no_metadata_in_its_av1c() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let muxed = with_metadata_in_av1c(&source, dir.path());
    let (millis_ivf, _, millis) = ivf_in_millis(&source, dir.path());
    let own: Vec<_> = (own_hdr10plus(&source).into_iter())
        .zip(source.rpus.iter().cloned().map(Some))
        .collect();

    let cases = [
        ("plain.mkv", &source.ivf, frame_millis()),
        ("millis.mkv", &millis_ivf, millis.clone()),
    ];
    for (name, input, times) in cases {
        let probe = probe::probe_with(&tools, input).await.unwrap();
        let output = dir.path().join(name);
        let spec = RemuxSpec::keeping_all(&probe, input, &output);
        let written = run_into(&tools, &spec, &output).await;

        let in_band = video_of(&written).av1_in_band.expect("an av1C");
        assert!(!in_band.dynamic_metadata_in_av1c, "{name}");
        assert_eq!(
            static_config_obus(&output),
            static_config_obus(&muxed),
            "{name}"
        );
        let entry = video_of(&written).header.as_ref().expect("a header");
        assert_eq!(entry.default_duration, Some(41_708_333), "{name}");
        assert_eq!(block_times(&output, 1), times, "{name}");
        assert_eq!(written_metadata(&output), own, "{name}");
    }

    // 48 ms by the header's frame count. Its last frame starts at 2.127 s
    let probe = probe::probe_with(&tools, &millis_ivf).await.unwrap();
    let last_frame_ends = (*millis.last().unwrap() as f64) / 1000.0 + 1001.0 / 24000.0;
    let lasts = probe.container.duration_secs.unwrap();
    assert!((lasts - last_frame_ends).abs() < 1e-6, "{lasts}");
}

/// The plan of `spec`, read from the files `probes` describes
pub(super) fn plan_of(spec: &RemuxSpec, probes: &MediaInfo) -> String {
    render(&compile(spec, &plan_context(probes), graph::anchor(spec)))
}

/// mkvmerge's arguments of a change of an AV1 track on its route: with a
/// sync, mkvmerge takes the track from the pass's Matroska copy, without
/// its tags or a DefaultDuration that would count its blocks anew. An IVF
/// input is muxed into Matroska at its frame rate before its pass, which
/// writes the IVF file's frame times for the final mux. IVF into IVF is one
/// pass. A GPU encode of an IVF input reads the file itself, and its patch
/// reads the encode alone
#[test]
fn the_plans_of_av1_conversions_outside_the_copy() {
    let green = green_mile_in_av1();
    let mut synced = converting_spec(&green, Path::new("in.mkv"), Path::new("out.mkv"), level5());
    synced.transforms.push(tone_synced());
    insta::assert_snapshot!("av1-converted-with-sync", plan_of(&synced, &green));

    let ivf = green_mile_in_ivf();
    let (input, output) = (Path::new("in.ivf"), Path::new("out.mkv"));
    let muxed = converting_spec(&ivf, input, output, hdr10plus_dropped());
    insta::assert_snapshot!("ivf-muxed-and-converted", plan_of(&muxed, &ivf));
    // remuxkit's muxer writes a plain remux of the file, where the probe read
    // a sequence header in its first frame
    let mut read = ivf.clone();
    if let Track::Video(video) = &mut read.tracks[0] {
        video.coded = Some(CodedHeaders::default());
    }
    let plain = RemuxSpec::keeping_all(&read, input, output);
    insta::assert_snapshot!("ivf-muxed-alone", plan_of(&plain, &read));

    let mut extracted = RemuxSpec::keeping_all_to(&ivf, input, Destination::Untouched);
    extracted.extracts.push(Extraction::track(VIDEO, "out.ivf"));
    extracted.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(level5()),
    }];
    insta::assert_snapshot!("ivf-converted-into-ivf", plan_of(&extracted, &ivf));

    let nvenc = VideoEncoder::Nvenc;
    let encode = VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: nvenc,
        quality: nvenc.quality_scale(VideoCodec::Hevc).start,
        preset: nvenc.default_preset(VideoCodec::Hevc),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    };
    let encoded = VideoIntents {
        encode: Some(encode),
        ..VideoIntents::default()
    };
    let on_a_gpu = converting_spec(&ivf, input, output, encoded);
    insta::assert_snapshot!("ivf-encoded-on-a-gpu", plan_of(&on_a_gpu, &ivf));
}
