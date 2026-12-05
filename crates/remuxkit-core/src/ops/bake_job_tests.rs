//! Bakes run through whole jobs, and the helpers of the jobs that bake

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use hevc_parser::hevc::{NAL_PPS, NAL_SPS, NAL_VPS};

use super::bake::baked_hdr10;
use super::bake_tests::VIDEO;
use super::tests::{assert_hdr10plus_then_rpu_on_each_frame, run_clean, whole_job_tools};
use super::video_encode_check::AV1_FLOOR_STEP;
use crate::dovi::{Av1c, IvfReader};
use crate::fel::compose_track_tests::{DualLayerSource, ElParameterSets, FRAMES};
use crate::plan::PlanContext;
use crate::probe::{self, DvProfile, Hdr10Info, HdrFormat, HdrMetadataFile, MediaInfo, RpuInfo};
use crate::spec::{
    Destination, DolbyVision, DvTarget, Edit, Extraction, FelUse, Hdr10Plus, Intents, PictureCrop,
    Preset, RemuxSpec, ScaleToFit, TrackRef, TrackTransform, VideoEncode, VideoIntents, X265Preset,
    bakes_fel, read_hdr_metadata_files,
};
use crate::static_hdr10::AV1_CHROMATICITY_STEPS_PER_UNIT;
use crate::testing::av1::matroska_av1_codec_private;
use crate::testing::{
    Nal, NalBuf, Unit, dev_tools, ffmpeg_to_file, hdr10plus_frame, hdr10plus_json,
    hdr10plus_json_averages, matroska_hevc_with_timestamp_scale, plan_context, run_mkvmerge,
    run_tool, svt_av1_encode, with_track_width, x265_encode,
};
use crate::tools::{DecodeOn, ToolProgram, Tools};
use muxkit::{MatroskaFile, id};

/// Runs with MKVToolNix in tools/. The synthetic profile 7
/// source is baked through a whole job, its RPUs written at 8.1. The
/// output passes the job's verify, and its RPU maps by the identity
#[tokio::test]
async fn a_bake_runs_through_a_whole_job() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let source = rewritten_for_mkvmerge(&tools.ffmpeg, &written);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let output = dir.path().join("baked.mkv");
    let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(VideoEncode {
                preset: Some(Preset::X265(X265Preset::UltraFast)),
                fel: Some(FelUse::Composed),
                ..x265_encode()
            }),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
        }),
    }];
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    let baked = probe::probe_with(&tools, &output).await.unwrap();
    assert_rpus_at_8_1(&baked, "an x265 bake");
}

/// Runs with MKVToolNix in tools/. The synthetic profile 7
/// source, with static HDR10 values below its FEL's L6, is encoded to AV1.
/// The encode bakes the FEL by default. Three jobs run, and each verifies
/// clean. The first keeps and extracts the track, and its bake measures
/// HDR10+. The second extracts the track alone, with HDR10+ from a JSON
/// whose frames differ. A frame carried out of order would show there. The
/// third has nothing to carry, so the bake writes the extracted file
/// itself. Every frame of the first two jobs' outputs holds its HDR10+,
/// then an RPU at 8.1. The Matroska output's record says 10.1. The third
/// job's IVF file counts its frames at 23.976 fps. Each output's first
/// frame holds the bake's static values
#[tokio::test]
async fn a_bake_into_av1_runs_through_a_whole_job_kept_and_extracted() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let rewritten = rewritten_for_mkvmerge(&tools.ffmpeg, &written);
    let source = with_static_hdr10(&tools.mkvmerge, &rewritten);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let video = probe.video(0).unwrap();
    let encode = VideoEncode {
        quality: 50,
        preset: Some(Preset::SvtAv1(12)),
        ..svt_av1_encode()
    };
    let by_default = bakes_fel(encode, video, &probe.container);
    assert!(by_default, "the FEL brightens the picture");
    let baked_as = |target, hdr10plus| {
        Intents::Video(VideoIntents {
            encode: Some(encode),
            dolby_vision: Some(DolbyVision {
                target,
                ..DolbyVision::default()
            }),
            hdr10plus,
        })
    };
    let files = |name: &str| dir.path().join(name);
    let (output, ivf) = (files("baked.mkv"), files("baked.ivf"));
    let measured_json = files("baked.json");
    let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: baked_as(DvTarget::Profile81, Some(Hdr10Plus::Measured)),
    }];
    spec.extracts = vec![
        Extraction::track(VIDEO, &ivf),
        Extraction::hdr10plus(VIDEO, &measured_json),
    ];
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    let (alone, json) = (files("alone.ivf"), files("ordered.json"));
    let ordered: Vec<u32> = (0..FRAMES as u32).map(|frame| 400 + frame).collect();
    let frames: Vec<String> = ordered.iter().copied().map(hdr10plus_frame).collect();
    fs::write(&json, hdr10plus_json(&frames)).unwrap();
    spec.destination = Destination::Untouched;
    spec.transforms[0].intents = baked_as(DvTarget::Profile81, Some(Hdr10Plus::File(json)));
    spec.extracts = vec![Extraction::track(VIDEO, &alone)];
    let context = PlanContext {
        files: read_hdr_metadata_files(&spec),
        ..plan_context(&probe)
    };
    spec.validate(&context).unwrap();
    run_clean(&tools, &spec).await;

    let plain = files("plain.ivf");
    spec.transforms[0].intents = baked_as(DvTarget::Removed, None);
    spec.extracts = vec![Extraction::track(VIDEO, &plain)];
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    let baked = probe::probe_with(&tools, &output).await.unwrap();
    let record = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
    assert_eq!(baked.video(0).unwrap().hdr, record);
    // the muxer took the av1C from the first unit of the bake's IVF file.
    // SVT-AV1 writes no dynamic metadata into a bake
    let av1c = matroska_av1_codec_private(&output);
    let held = Av1c::read(&av1c).unwrap().holds_dynamic_metadata();
    assert_eq!(held, Ok(false), "no T.35 OBU in the av1C");

    let measured = hdr10plus_json_averages(&measured_json);
    assert_eq!(measured.len(), FRAMES);
    for (file, averages) in [(&output, &measured), (&ivf, &measured), (&alone, &ordered)] {
        assert_hdr10plus_then_rpu_on_each_frame(file, averages, |frame, rpu| {
            assert_rpu_at_8_1(rpu, &format!("frame {frame} of {file:?}"));
        });
    }

    // ffmpeg counted the frames in steps of the probe's rate, which the
    // source's times in whole milliseconds put off 23.976 fps. The bake
    // gave them their own times
    let mut plain_frames = IvfReader::new(File::open(&plain).unwrap()).unwrap();
    let header = plain_frames.header();
    assert_eq!((header.rate, header.scale), (24000, 1001));
    let mut frame_times = Vec::new();
    while let Some(frame) = plain_frames.next_frame().unwrap() {
        frame_times.push(frame.time);
    }
    assert_eq!(frame_times, (0..FRAMES as u64).collect::<Vec<u64>>());

    let baked_values = baked_hdr10(video, None);
    for file in [&output, &ivf, &alone, &plain] {
        assert_static_values_of_bake(&tools, file, baked_values).await;
    }
}

/// The tools of a whole job on the synthetic source, which decodes on the
/// CPU. A hardware decoder takes no picture as small as the source's
fn tools_decoding_on_the_cpu() -> Tools {
    Tools {
        decode_on: DecodeOn::Cpu,
        ..dev_tools()
    }
}

/// The intents of a bake of the synthetic source's video into x265's HEVC,
/// its RPUs written at 8.1 and its HDR10+ as `hdr10plus` says
fn baked_at_8_1(hdr10plus: Option<Hdr10Plus>) -> TrackTransform {
    TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(VideoEncode {
                preset: Some(Preset::X265(X265Preset::UltraFast)),
                fel: Some(FelUse::Composed),
                ..x265_encode()
            }),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus,
        }),
    }
}

/// Asserts that the RPU file `rpus` holds `frames` RPUs, the first at
/// profile 8 with one layer and an identity mapping
fn assert_rpu_file_at_8_1(rpus: &Path, frames: usize) {
    let Ok(HdrMetadataFile::Rpu { count, first }) = crate::dovi::rpu_file(rpus) else {
        panic!("{rpus:?} is no RPU file");
    };
    assert_eq!(count, frames as u64, "{rpus:?}");
    assert_rpu_at_8_1(first, &format!("{rpus:?}"));
}

/// The synthetic profile 7 source is baked into HEVC at 8.1 in three jobs
/// whose output does not keep the bake. The first only extracts the track,
/// with the HDR10+ the bake measures. The second extracts it beside a remux
/// of the source's sound. The third retitles the source in place. Each job
/// extracts the track and its RPUs, and verifies clean. Each RPU file holds
/// an RPU for each frame of the source, at profile 8 with one layer and an
/// identity mapping. So does the first frame of each extracted stream. The
/// HDR10+ JSON holds an entry for each frame
#[tokio::test]
async fn a_bake_the_output_does_not_keep_carries_an_rpu_into_each_frame() {
    let tools = tools_decoding_on_the_cpu();
    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let source = written.path.to_string_lossy().into_owned();
    let sound = ["-f", "lavfi", "-i", "sine=frequency=440:duration=1"];
    let copied = ["-map", "0", "-map", "1", "-c:v", "copy", "-c:a", "flac"];
    let args = [&["-i", &source][..], &sound, &copied].concat();
    let with_sound = ffmpeg_to_file(dir.path(), "with-sound.mkv", &args);
    let probe = probe::probe_with(&tools, &with_sound).await.unwrap();
    let files = |name: &str| dir.path().join(name);

    let mut only_extracted = RemuxSpec::keeping_all(&probe, &with_sound, files("unused.mkv"));
    only_extracted.destination = Destination::Untouched;
    only_extracted.transforms = vec![baked_at_8_1(Some(Hdr10Plus::Measured))];
    let json = files("only.json");
    only_extracted.extracts = vec![Extraction::hdr10plus(VIDEO, &json)];
    let mut beside_a_remux = RemuxSpec::keeping_all(&probe, &with_sound, files("sound.mkv"));
    beside_a_remux.select_tracks(&[TrackRef::input(1)]).unwrap();
    beside_a_remux.transforms = vec![baked_at_8_1(None)];
    let edited = files("edited.mkv");
    fs::copy(&with_sound, &edited).unwrap();
    let mut in_place = RemuxSpec::keeping_all(&probe, &edited, &edited);
    in_place.destination = Destination::InPlace;
    in_place.title = Edit::Set("Retitled".to_owned());
    in_place.transforms = vec![baked_at_8_1(None)];

    for (name, mut spec) in [
        ("only", only_extracted),
        ("beside", beside_a_remux),
        ("in-place", in_place),
    ] {
        let (stream, rpus) = (
            files(&format!("{name}.hevc")),
            files(&format!("{name}.bin")),
        );
        spec.extracts.extend([
            Extraction::track(VIDEO, &stream),
            Extraction::rpu(VIDEO, &rpus),
        ]);
        spec.validate(&plan_context(&probe)).unwrap();
        run_clean(&tools, &spec).await;

        assert_rpu_file_at_8_1(&rpus, FRAMES);
        let extracted = probe::probe_with(&tools, &stream).await.unwrap();
        assert_rpus_at_8_1(&extracted, name);
    }

    assert_eq!(hdr10plus_json_averages(&json).len(), FRAMES);
    let retitled = probe::probe_with(&tools, &edited).await.unwrap();
    assert_eq!(retitled.container.title.as_deref(), Some("Retitled"));
}

/// The ticks of 0.1 ms at which the frames of the source of
/// `a_bake_of_a_variable_frame_rate_carries_an_rpu_into_each_frame` are
/// shown, in display order. The gaps lie on no grid of frames, and a gap of
/// 41.7 ms is no whole millisecond
const VARIABLE_FRAME_TICKS: [i16; FRAMES] = [
    0, 417, 834, 1334, 1584, 2001, 2418, 3168, 3418, 3835, 4252, 4669,
];

/// The synthetic profile 7 source written again at a TimestampScale of
/// 0.1 ms, its frames shown at `VARIABLE_FRAME_TICKS`. Its video is baked
/// into HEVC at 8.1 and only extracted, with its RPUs. The job verifies
/// clean. The RPU file holds an RPU for each frame
#[tokio::test]
async fn a_bake_of_a_variable_frame_rate_carries_an_rpu_into_each_frame() {
    let tools = tools_decoding_on_the_cpu();
    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let blocks = written.blocks();
    let mut shown: Vec<u64> = blocks.iter().map(|(time, _)| *time).collect();
    shown.sort_unstable();
    let is_parameter_set = |nal: &&NalBuf| matches!(nal[0] >> 1, NAL_VPS | NAL_SPS | NAL_PPS);
    let parameter_sets: Vec<Nal> = (blocks[0].1.iter())
        .filter(is_parameter_set)
        .map(Vec::as_slice)
        .collect();
    let units: Vec<Vec<Nal>> = (blocks.iter())
        .map(|(_, nals)| nals.iter().map(Vec::as_slice).collect())
        .collect();
    let timed: Vec<(i16, Unit)> = (blocks.iter().zip(&units))
        .map(|((time, _), nals)| {
            let place = shown.binary_search(time).unwrap();
            (VARIABLE_FRAME_TICKS[place], nals.as_slice())
        })
        .collect();
    let source = dir.path().join("variable.mkv");
    let tenth_of_a_millisecond = 100_000;
    let file = matroska_hevc_with_timestamp_scale(&parameter_sets, tenth_of_a_millisecond, &timed);
    fs::write(&source, file).unwrap();

    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let (stream, rpus) = (dir.path().join("baked.hevc"), dir.path().join("baked.bin"));
    let mut spec = RemuxSpec::keeping_all(&probe, &source, dir.path().join("unused.mkv"));
    spec.destination = Destination::Untouched;
    spec.transforms = vec![baked_at_8_1(None)];
    spec.extracts = vec![
        Extraction::track(VIDEO, &stream),
        Extraction::rpu(VIDEO, &rpus),
    ];
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    assert_rpu_file_at_8_1(&rpus, FRAMES);
}

/// Runs with MKVToolNix in tools/. ffmpeg copies the synthetic profile 7
/// source into MP4 with pixels 5:4 wide, so that its picture of 128 by 64
/// is shown at 5:2. The copy states that shape in a `pasp` alone, its
/// `tkhd` at the picture's pixels. A second copy's `tkhd` states the shown
/// width of 160 as well. A bake's encoder reads raw frames, which say
/// nothing of their pixels' shape. The bake of each is shown at 5:2, as
/// the probe reads the picture, and so is the bake of the first scaled to
/// half its size. Each job verifies clean
#[tokio::test]
async fn a_bake_of_an_mp4_is_shown_at_the_aspect_the_probe_reads() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let own = written.write_mp4(dir.path(), "own.mp4", ElParameterSets::InSamples);
    let own = own.to_string_lossy().into_owned();
    let copied = ["-c", "copy", "-strict", "unofficial", "-aspect", "5:2"];
    let pasp = ffmpeg_to_file(
        dir.path(),
        "pasp.mp4",
        &[&["-i", &own][..], &copied].concat(),
    );
    let wide = dir.path().join("wide.mp4");
    fs::write(&wide, with_track_width(&fs::read(&pasp).unwrap(), 0, 160)).unwrap();
    let half = ScaleToFit {
        width: 64,
        height: 32,
    };
    for (input, scale) in [(&pasp, None), (&wide, None), (&pasp, Some(half))] {
        let probe = probe::probe_with(&tools, input).await.unwrap();
        let output = input.with_extension(format!("{}.mkv", scale.is_some()));
        let mut spec = RemuxSpec::keeping_all(&probe, input, &output);
        spec.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: Intents::Video(VideoIntents {
                encode: Some(VideoEncode {
                    preset: Some(Preset::X265(X265Preset::UltraFast)),
                    fel: Some(FelUse::Composed),
                    scale,
                    ..x265_encode()
                }),
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Removed,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
            }),
        }];
        spec.validate(&plan_context(&probe)).unwrap();
        run_clean(&tools, &spec).await;

        let read = MatroskaFile::open(File::open(&output).unwrap()).unwrap();
        let entry = read.tracks()[0].clone();
        let video = entry.child(id::VIDEO).unwrap();
        let fields = muxkit::ebml::children(video).unwrap();
        let field = |field| muxkit::ebml::uint_child(&fields, field).unwrap();
        let shown = (field(id::DISPLAY_WIDTH), field(id::DISPLAY_HEIGHT));
        let (Some(shown_width), Some(shown_height)) = shown else {
            panic!("{input:?}: no display size");
        };
        assert_eq!(shown_width * 2, shown_height * 5, "{input:?} {scale:?}");
    }
}

/// Runs with MKVToolNix in tools/. ffmpeg copies the synthetic source,
/// whose picture is 128 by 64, and states it shown at 2:1, so that the
/// probe reads its pixels as square. A bake of it scaled to 64 by 32, and
/// one cropped by 8 rows at the top and at the bottom, are each shown at
/// the shape of their pixels, as an encode of square pixels is. So their
/// entries state no display size. Nor does the scaled bake into AV1 in a
/// WebM file. Each job verifies clean
#[tokio::test]
async fn a_scaled_or_cropped_bake_of_square_pixels_states_no_display_size() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let source = rewritten_for_mkvmerge(&tools.ffmpeg, &written);
    let source = source.to_string_lossy().into_owned();
    let shown = ["-i", &source, "-map", "0", "-c", "copy", "-aspect", "2:1"];
    let source = ffmpeg_to_file(dir.path(), "square.mkv", &shown);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let pixel = probe.video(0).and_then(|video| video.sample_aspect);
    let pixel = pixel.map(|pixel| (pixel.num, pixel.den));
    assert_eq!(pixel, Some((1, 1)));
    let half = ScaleToFit {
        width: 64,
        height: 32,
    };
    let rows = PictureCrop {
        left: 0,
        right: 0,
        top: 8,
        bottom: 8,
    };
    let x265 = VideoEncode {
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        fel: Some(FelUse::Composed),
        ..x265_encode()
    };
    let av1 = VideoEncode {
        quality: 50,
        preset: Some(Preset::SvtAv1(12)),
        fel: Some(FelUse::Composed),
        ..svt_av1_encode()
    };
    let shapes = [
        (
            "scaled.mkv",
            VideoEncode {
                scale: Some(half),
                ..x265
            },
            (64, 32),
        ),
        (
            "cropped.mkv",
            VideoEncode {
                crop: Some(rows),
                ..x265
            },
            (128, 48),
        ),
        (
            "scaled.webm",
            VideoEncode {
                scale: Some(half),
                ..av1
            },
            (64, 32),
        ),
    ];
    for (name, encode, (width, height)) in shapes {
        let output = dir.path().join(name);
        let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
        spec.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: Intents::Video(VideoIntents {
                encode: Some(encode),
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Removed,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
            }),
        }];
        spec.validate(&plan_context(&probe)).unwrap();
        run_clean(&tools, &spec).await;

        let read = MatroskaFile::open(File::open(&output).unwrap()).unwrap();
        let entry = read.tracks()[0].clone();
        let video = entry.child(id::VIDEO).unwrap();
        let fields = muxkit::ebml::children(video).unwrap();
        let field = |field| muxkit::ebml::uint_child(&fields, field).unwrap();
        let pixels = (field(id::PIXEL_WIDTH), field(id::PIXEL_HEIGHT));
        assert_eq!(pixels, (Some(width), Some(height)), "{name}");
        for shown in [id::DISPLAY_WIDTH, id::DISPLAY_HEIGHT, id::DISPLAY_UNIT] {
            assert_eq!(field(shown), None, "{name}: {shown:#x}");
        }
    }
}

/// `source` muxed again by mkvmerge into `hdr10.mkv` beside it, with
/// static HDR10 values in its header. Returns the new file's path. The
/// mastering display has P3's primaries and runs from 0.005 to 1000 nits.
/// MaxCLL is 1000 and MaxFALL 400. The synthetic source's L6 says 4000
/// nits, so its FEL brightens the picture. mkvmerge keeps every NAL unit
pub(super) fn with_static_hdr10(mkvmerge: &Path, source: &Path) -> PathBuf {
    let output = source.with_file_name("hdr10.mkv");
    let (from, to) = (source.to_str().unwrap(), output.to_str().unwrap());
    let primaries = "0:0.68,0.32,0.265,0.69,0.15,0.06";
    let header = [
        ["--chromaticity-coordinates", primaries],
        ["--white-colour-coordinates", "0:0.3127,0.329"],
        ["--max-luminance", "0:1000"],
        ["--min-luminance", "0:0.005"],
        ["--max-content-light", "0:1000"],
        ["--max-frame-light", "0:400"],
    ];
    let args = [&["-q", "-o", to][..], header.as_flattened(), &[from]].concat();
    run_mkvmerge(mkvmerge, &args);

    output
}

/// One step of a mastering display's chromaticity coordinate in AV1
const AV1_CHROMATICITY_STEP: f64 = 1.0 / AV1_CHROMATICITY_STEPS_PER_UNIT;

/// Asserts that the first frame of the AV1 track of `file` holds `hdr10`,
/// the static values of its bake, as AV1 stores them. The light levels
/// and the peak are exact. The floor and each chromaticity may be one of
/// AV1's steps off
async fn assert_static_values_of_bake(tools: &Tools, file: &Path, hdr10: Hdr10Info) {
    let written = probe::probe_with(tools, file).await.unwrap();
    let first_frame = (written.video(0).and_then(|video| video.bitstream.as_ref()))
        .and_then(|bitstream| bitstream.hdr10)
        .expect("the first frame's static values");
    assert_eq!(
        (first_frame.max_cll, first_frame.max_fall),
        (hdr10.max_cll, hdr10.max_fall)
    );
    assert_eq!(first_frame.max_luminance, hdr10.max_luminance);
    let floors = first_frame.min_luminance.zip(hdr10.min_luminance);
    let floor_within_a_step =
        floors.is_some_and(|(written, baked)| (written - baked).abs() <= AV1_FLOOR_STEP);
    assert!(floor_within_a_step, "{file:?}: {first_frame:?}");
    let primaries = (first_frame.mastering_primaries).zip(hdr10.mastering_primaries);
    let (written, baked) = primaries.expect("a mastering display's primaries");
    let within_a_step =
        |(written, baked): (f64, f64)| (written - baked).abs() <= AV1_CHROMATICITY_STEP;
    let mut coordinates = written.coordinates().zip(baked.coordinates());
    assert!(coordinates.all(within_a_step), "{file:?}: {first_frame:?}");
}

/// Writes `written` again as `source.mkv` beside it, and returns its
/// path. mkvmerge reads no track of the hand-written file. ffmpeg copies
/// every packet as it was
pub(super) fn rewritten_for_mkvmerge(ffmpeg: &ToolProgram, written: &DualLayerSource) -> PathBuf {
    let source = written.path.with_file_name("source.mkv");
    let (from, to) = (written.path.to_str().unwrap(), source.to_str().unwrap());
    run_tool(
        ffmpeg,
        &["-v", "error", "-i", from, "-map", "0", "-c", "copy", to],
    );

    source
}

/// Asserts that the RPUs of the video of `baked` are profile 8, with one
/// layer and an identity mapping. `case` names the bake in a failure
pub(super) fn assert_rpus_at_8_1(baked: &MediaInfo, case: &str) {
    let rpu = baked.video(0).and_then(|video| video.rpu).unwrap();
    assert_rpu_at_8_1(rpu, case);
}

/// Asserts that `rpu` is profile 8, with one layer and an identity
/// mapping. `case` names it in a failure
fn assert_rpu_at_8_1(rpu: RpuInfo, case: &str) {
    assert_eq!(
        (rpu.profile, rpu.enhancement, rpu.mapped, rpu.el_units),
        (8, None, false, false),
        "{case}"
    );
}
