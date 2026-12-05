use std::path::Path;

use super::Step;
use super::bake_job_tests::assert_rpus_at_8_1;
use super::bake_tests::{
    BAKED_AND_CARRIED, baked_film, compiled, edit_video, edit_video_intents, film, steps,
    the_baking, verified,
};
use super::encode::frames_ffmpeg_reads;
use super::mp4_carry_tests::{AUDIO, PRIMING_NANOS, carries, losses, picked_steps};
use super::mp4_pass_tests::{VIDEO, mp4_of, values};
use super::source_of_encode::source_of_encode;
use super::tests::{run_clean, whole_job_tools};
use super::video_encode_tests::{flac_audio, kept_by_mkvmerge};
use crate::changes::{Change, TransformChange, changes};
use crate::dovi::{Carry, Mp4SourceClock, StreamFormat};
use crate::fel::bake::Bake;
use crate::fel::compose_track_tests::{DualLayerSource, ElParameterSets, FRAMES};
use crate::mp4::CarryEditRefusal;
use crate::mux::BakedStream;
use crate::probe::{
    self, BitstreamInfo, ContainerCrop, Enhancement, MediaInfo, Mp4Answer, Mp4Refusal, Rational,
    TrackKind,
};
use crate::spec::{
    DolbyVision, DvTarget, Extraction, FelUse, Hdr10Plus, Intents, Offer, Preset, RemuxSpec,
    SpecError, TrackTransform, VideoCodec, VideoEncode, VideoIntents, X265Preset,
    bake_measures_hdr10plus, offers,
};
use crate::testing::{Mp4EditShapes, ffmpeg_to_file, plan_context, run_mkvmerge, x265_encode};
use crate::warnings::{DynamicMetadata, MetadataLossCause, Warning, warnings};

/// `bake_tests::film` in an MP4 file at 23.976 frames a second. Its video's
/// track_ID is 1 and its AAC's 2. remuxkit's MP4 reader serves the video
/// for every feature and starts it at `video_start` nanoseconds after its
/// edit. It starts the AAC at `audio_start`
pub(super) fn film_in_mp4(video_start: i64, audio_start: i64) -> MediaInfo {
    let mut probe = mp4_of(film().tracks, &[video_start, audio_start]);
    for track in &mut probe.tracks {
        // an MP4 track has no UID
        track.common_mut().unwrap().uid = None;
    }
    edit_video(&mut probe, |video| {
        video.common.mp4.as_mut().unwrap().bake = Mp4Answer::Served;
        video.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
        // an MP4 track has no DefaultDuration
        video.header.as_mut().unwrap().default_duration = None;
    });

    probe
}

/// The film of `probe` kept whole from `in.mp4` into `out.mkv`. Its video
/// is encoded with x265, which bakes its FEL by default. Its Dolby Vision
/// is written as `target` and its HDR10+ as `hdr10plus` says
pub(super) fn baking_mp4(
    probe: &MediaInfo,
    target: DvTarget,
    hdr10plus: Option<Hdr10Plus>,
) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(x265_encode()),
            dolby_vision: Some(DolbyVision {
                target,
                ..DolbyVision::default()
            }),
            hdr10plus,
        }),
    }];

    spec
}

/// The bake and the carry of the job of `spec` on `probe`. The carry is a
/// step of its own, or the mux's
fn bake_and_carry(spec: &RemuxSpec, probe: &MediaInfo) -> (Bake, Carry) {
    let bakes = picked_steps(spec, probe, |step| match step {
        Step::Bake(bake) => Some((**bake).clone()),
        _ => None,
    });
    let in_the_mux = picked_steps(spec, probe, |step| match step {
        Step::Mux(mux) => Some(
            mux.bakings()
                .filter_map(|b| b.carry.clone())
                .collect::<Vec<_>>(),
        ),
        _ => None,
    });
    let carried = [carries(spec, probe), in_the_mux.concat()].concat();

    match (&bakes[..], &carried[..]) {
        ([bake], [carry]) => (bake.clone(), carry.clone()),
        _ => panic!("one bake and one carry: {bakes:?}, {carried:?}"),
    }
}

/// The default use of the FEL that the encode of the video of `probe` is
/// offered with
fn offered_fel_use(probe: &MediaInfo) -> Option<FelUse> {
    let offered = offers(VIDEO, probe);

    (offered.into_iter())
        .find_map(|offer| match offer {
            Offer::VideoEncode { fel_default, .. } => Some(fel_default),
            _ => None,
        })
        .expect("an encode is offered")
}

/// The bake reads the MP4's video by its track_ID, moved as the output
/// moves the file's kept tracks. The carry reads the track at that move,
/// and pairs the source's frames with the bake's at the times the bake gave
/// them, not by ffprobe's start. The mux reads the bake's stream at those
/// times. A video the job's move leaves before 0, whose bake is extracted
/// alone, is read from 0 by the bake and its carry
#[test]
fn an_mp4_video_is_baked_at_the_jobs_move_and_carried_at_the_bakes_times() {
    // the AAC's priming starts it first
    let primed = film_in_mp4(0, -PRIMING_NANOS);
    let spec = baking_mp4(&primed, DvTarget::Profile81, None);
    assert_eq!(spec.validate(&plan_context(&primed)), Ok(()));
    let graph = compiled(&spec, &primed);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let (bake, carry) = bake_and_carry(&spec, &primed);
    assert_eq!(
        (bake.input.to_str(), bake.format, bake.track),
        (Some("in.mp4"), StreamFormat::Mp4, Some(1))
    );
    assert_eq!(bake.moved_nanos, PRIMING_NANOS);
    assert_eq!(bake.frame_duration, None, "times to the nanosecond");
    let clock = Mp4SourceClock {
        moved_nanos: PRIMING_NANOS,
        ffprobe_start_micros: 0,
    };
    assert_eq!(carry.mp4, Some(clock));
    assert_eq!(carry.file_start, 0, "the bake's times are the source's");
    assert!(carry.baked);
    // the mux reads the baked stream at its times in the video's place
    let baking = the_baking(&graph);
    let BakedStream::Hevc(stream) = &baking.stream else {
        panic!("a bare HEVC stream");
    };
    assert_eq!(stream.times.as_ref(), Some(&bake.timestamps));
    assert_eq!(
        (
            baking.fed_source,
            baking.fed_number,
            baking.fed_path.to_str()
        ),
        (0, 1, Some("in.mp4"))
    );

    // the job keeps the AAC alone, whose move leaves the video 83 ms before
    // 0. The bake and its carry read the extracted video from 0
    let early = film_in_mp4(-83_416_666, 0);
    let mut extracted = baking_mp4(&early, DvTarget::Profile81, None);
    extracted.select_tracks(&[AUDIO]).unwrap();
    extracted.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
    assert_eq!(extracted.validate(&plan_context(&early)), Ok(()));
    let (bake, carry) = bake_and_carry(&extracted, &early);
    assert_eq!(bake.moved_nanos, 83_416_666);
    assert_eq!(carry.mp4.map(|clock| clock.moved_nanos), Some(83_416_666));
    assert_eq!(carry.output.as_deref(), Some(Path::new("out.hevc")));
}

/// mkvmerge's `--sync` in the remux that writes the output of `spec` on
/// `probe`, the job's last
fn output_syncs(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    let remuxes = picked_steps(spec, probe, |step| match step {
        Step::Remux { args } => Some(args.clone()),
        _ => None,
    });
    let args: Vec<String> = (remuxes.last().expect("a remux").iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    values(&args, "--sync")
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// The encode of a profile 7 FEL MP4 whose FEL brightens the picture bakes
/// it by default, as out of Matroska. Its HDR10+ is measured again on the
/// baked picture, and the CHANGES list says the FEL is baked
#[test]
fn an_mp4_fel_that_expands_brightness_is_baked_by_default_and_measured() {
    let mut probe = film_in_mp4(0, 0);
    edit_video(&mut probe, |video| {
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            hdr10plus_version: Some(1),
            ..BitstreamInfo::default()
        });
    });
    assert_eq!(offered_fel_use(&probe), Some(FelUse::Composed));
    // the frontends set the measurement from it
    let video = probe.video(0).unwrap();
    assert!(bake_measures_hdr10plus(
        x265_encode(),
        video,
        &probe.container
    ));

    let spec = baking_mp4(&probe, DvTarget::Profile81, Some(Hdr10Plus::Measured));
    let context = plan_context(&probe);
    assert_eq!(spec.validate(&context), Ok(()));
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED, "no measure of its own");
    let (bake, carry) = bake_and_carry(&spec, &probe);
    let measured = bake.hdr10plus_measurement.expect("the bake measures");
    assert_eq!(carry.hdr10plus_in, Some(measured.files.json));

    let baked = changes(&spec, &context).into_iter().any(|change| {
        matches!(
            change,
            Change::Transform {
                change: TransformChange::VideoEncode { baked: true, .. },
                ..
            }
        )
    });
    assert!(baked, "the CHANGES list says the FEL is baked");
    assert_eq!(losses(&spec, &probe), []);
}

/// A MEL holds nothing to bake, so the encode of an MP4 MEL is offered no
/// bake and keeps its base layer, as out of Matroska. A bake asked of it is
/// refused
#[test]
fn an_mp4_mel_is_not_baked() {
    let mut mel = film_in_mp4(0, 0);
    edit_video(&mut mel, |video| {
        video.rpu.as_mut().unwrap().enhancement = Some(Enhancement::Mel);
    });
    assert_eq!(offered_fel_use(&mel), None);
    let spec = baking_mp4(&mel, DvTarget::Profile81, None);
    assert_eq!(spec.validate(&plan_context(&mel)), Ok(()));
    let steps = steps(&compiled(&spec, &mel));
    // the mux feeds the encode and carries the RPUs
    assert_eq!(steps[0], "encode (remuxkit, dolby_vision, ffmpeg)");
    assert!(!steps.contains(&"bake (ffmpeg)".to_owned()), "{steps:?}");

    let mut composed = spec;
    edit_video_intents(&mut composed, |set| {
        set.encode.as_mut().unwrap().fel = Some(FelUse::Composed);
    });
    assert_eq!(
        composed.validate(&plan_context(&mel)),
        Err(vec![SpecError::BakeMel { track: VIDEO }])
    );
}

/// An MP4 track whose first access unit holds no enhancement layer has
/// nothing to bake. The reader's reason refuses a bake asked of its encode
#[test]
fn a_bake_asked_of_an_mp4_track_without_its_layers_names_the_readers_reason() {
    let refusal = Mp4Refusal::NoEnhancementLayer;
    let mut rpu_alone = film_in_mp4(0, 0);
    edit_video(&mut rpu_alone, |video| {
        video.rpu.as_mut().unwrap().el_units = false;
        video.common.mp4.as_mut().unwrap().bake = Mp4Answer::Refused(refusal);
    });
    assert_eq!(offered_fel_use(&rpu_alone), None);

    let mut composed = baking_mp4(&rpu_alone, DvTarget::Profile81, None);
    edit_video_intents(&mut composed, |set| {
        set.encode.as_mut().unwrap().fel = Some(FelUse::Composed);
    });
    let refused = SpecError::BakeMp4Refused {
        track: VIDEO,
        refusal,
    };
    assert_eq!(
        composed.validate(&plan_context(&rpu_alone)),
        Err(vec![refused])
    );
}

/// ffmpeg's encode would not keep the times of a track behind an empty
/// edit, so the reader refuses it the carry. The bake reads the track
/// through the reader, so its carry takes the track's RPUs, and verify
/// counts the bake's frames. In a job mkvmerge writes, the encode of the
/// base layer drops the metadata, as ffmpeg's own read of the file would
/// not keep the reader's times. The mux feeds the base layer's encode as
/// the reader reads it, which carries the RPUs of profile 7: they ask for a
/// target, as out of Matroska
#[test]
fn the_bake_of_an_mp4_video_the_carry_refuses_carries_its_rpus() {
    let mut delayed = film_in_mp4(500_000_000, 0);
    let refusal = Mp4Refusal::CarryEdit(CarryEditRefusal::EmptyEdit);
    edit_video(&mut delayed, |video| {
        video.common.mp4.as_mut().unwrap().carry = Mp4Answer::Refused(refusal);
    });
    let spec = baking_mp4(&delayed, DvTarget::Profile81, None);
    let context = plan_context(&delayed);
    assert_eq!(spec.validate(&context), Ok(()));
    assert_eq!(steps(&compiled(&spec, &delayed)), BAKED_AND_CARRIED);
    assert_eq!(losses(&spec, &delayed), []);

    let video = delayed.video(0).unwrap();
    let intents = spec.transform(VIDEO).unwrap();
    assert_eq!(frames_ffmpeg_reads(&video.common, &delayed.container), None);
    let baked_from = source_of_encode(intents, video, &delayed.container, false);
    assert_eq!(baked_from.common.frames, Some(1000));

    let mut base_layer = spec.clone();
    edit_video_intents(&mut base_layer, |set| {
        set.encode.as_mut().unwrap().fel = Some(FelUse::BaseLayer);
        set.dolby_vision = None;
    });
    let by_mkvmerge = kept_by_mkvmerge(&delayed);
    assert_eq!(base_layer.validate(&plan_context(&by_mkvmerge)), Ok(()));
    let lost = Warning::DynamicMetadataLost {
        track: VIDEO,
        lost: DynamicMetadata {
            dolby_vision: true,
            enhancement_layer: true,
            hdr10plus: false,
        },
        cause: MetadataLossCause::Mp4CarryRefused(refusal),
    };
    assert_eq!(losses(&base_layer, &by_mkvmerge), [lost]);
    let refused = SpecError::EncodeDropsEnhancementLayer {
        track: VIDEO,
        codec: VideoCodec::Hevc,
    };
    assert_eq!(base_layer.validate(&context), Err(vec![refused]));
}

/// The bake writes every block of an MP4 video that remuxkit's reader
/// keeps, at the reader's times, as mkvmerge's copy holds them. A cut keeps
/// the frames ahead of its edit, and one media edit keeps the frames past
/// its end. ffprobe starts and ends the track by its edit instead. Verify
/// expects the bake's track where the reader puts it
#[test]
fn verify_expects_the_bake_of_an_mp4_video_at_the_readers_times() {
    // ffprobe gives each video 30 s from 0. The reader keeps 41.7 s of
    // frames from `start`
    let read_from = |start: i64, carry: Mp4Answer| {
        let mut probe = film_in_mp4(start, 0);
        edit_video(&mut probe, |video| {
            (video.common.start_secs, video.common.duration_secs) = (Some(0.0), Some(30.0));
            let facts = video.common.mp4.as_mut().unwrap();
            facts.end_nanos = Some(start + 41_700_000_000);
            facts.carry = carry;
        });
        probe
    };
    let refused = |refusal| Mp4Answer::Refused(Mp4Refusal::CarryEdit(refusal));
    // the cut starts its frames half a second before its edit. mkvmerge
    // moves them to 0, and the AAC to half a second
    let cut = read_from(-500_000_000, refused(CarryEditRefusal::MovedStart));
    let end_trimmed = read_from(0, refused(CarryEditRefusal::TrimmedEnd));
    let mut whole = read_from(0, Mp4Answer::Served);
    edit_video(&mut whole, |video| video.common.duration_secs = Some(41.7));

    let mut written = baked_film();
    edit_video(&mut written, |video| {
        (video.common.start_secs, video.common.duration_secs) = (Some(0.0), Some(41.7));
    });
    let shapes = [
        ("a cut", cut),
        ("an end trim", end_trimmed),
        ("one edit from the first frame", whole),
    ];
    let diverged = shapes.map(|(shape, probe)| {
        let spec = baking_mp4(&probe, DvTarget::Profile81, None);
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()), "{shape}");
        (shape, verified(&spec, &probe, &written))
    });
    let clean = diverged.clone().map(|(shape, _)| (shape, Vec::new()));
    assert_eq!(diverged, clean);
}

/// A kept track the reader does not time leaves the job's move to
/// ffprobe's starts, 0 for both tracks here. They hide the frames a cut
/// keeps ahead of its edit, which the reader starts half a second before
/// 0. The move starts them at 0, as mkvmerge's move does. The bake writes
/// them from 0. The muxer does not take a track the reader keeps no block
/// of, so mkvmerge writes the job. The AAC beside the bake takes the same
/// move: its copy by a sync, since mkvmerge reads it alone, and its encode
/// by its offset. The plan says the baked track is placed by ffprobe's
/// starts
#[test]
fn the_tracks_beside_a_bake_moved_by_ffprobes_starts_move_with_its_cut() {
    let mut cut = film_in_mp4(-490_000_000, 0);
    cut.container.start_secs = Some(0.0);
    for track in &mut cut.tracks {
        let common = track.common_mut().unwrap();
        common.start_secs = Some(0.0);
        if common.index == 1 {
            // the reader keeps no block of a track it does not time
            let facts = common.mp4.as_mut().unwrap();
            facts.timed = false;
            (facts.start_nanos, facts.first_block_nanos) = (None, None);
            facts.end_nanos = None;
        }
    }
    let spec = baking_mp4(&cut, DvTarget::Profile81, None);
    let context = plan_context(&cut);
    assert_eq!(spec.validate(&context), Ok(()));
    let (bake, carry) = bake_and_carry(&spec, &cut);
    assert_eq!(bake.moved_nanos, 490_000_000);
    assert_eq!(carry.mp4.map(|clock| clock.moved_nanos), Some(490_000_000));
    assert_eq!(output_syncs(&spec, &cut), ["1:490"]);
    let placed = Warning::Mp4TrackPlacedByFfprobe {
        track: VIDEO,
        kind: TrackKind::Video,
    };
    assert!(warnings(&spec, &context).contains(&placed));

    let mut encoded = spec.clone();
    encoded.transforms.push(flac_audio());
    assert_eq!(encoded.validate(&context), Ok(()));
    let offsets = picked_steps(&encoded, &cut, |step| match step {
        Step::Encode { args, .. } => {
            let at = args.iter().position(|arg| arg == "-output_ts_offset")?;
            Some(args[at + 1].to_string_lossy().into_owned())
        }
        _ => None,
    });
    assert_eq!(offsets, ["0.49"]);
    assert_eq!(output_syncs(&encoded, &cut), Vec::<String>::new());
}

/// ffmpeg's encode of an MP4 takes the container's crop off. The bake reads
/// the whole coded picture, so its encode takes the crop off first, and its
/// measure reads the cropped picture
#[test]
fn the_bake_of_an_mp4_takes_the_containers_crop_off_before_its_encode_and_its_measure() {
    let mut cropped = film_in_mp4(0, 0);
    edit_video(&mut cropped, |video| {
        video.cropping = Some(ContainerCrop {
            left: 0,
            right: 0,
            top: 140,
            bottom: 140,
        });
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            hdr10plus_version: Some(1),
            ..BitstreamInfo::default()
        });
    });
    let spec = baking_mp4(&cropped, DvTarget::Profile81, Some(Hdr10Plus::Measured));
    assert_eq!(spec.validate(&plan_context(&cropped)), Ok(()));
    let (bake, _) = bake_and_carry(&spec, &cropped);
    assert_eq!(bake.size, (3840, 2160), "the whole coded picture");

    let args: Vec<String> = (bake.encode_args.iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let graph = values(&args, "-filter_complex");
    let [graph] = graph[..] else {
        panic!("one filter graph: {args:?}");
    };
    assert!(
        graph.starts_with("[0:v]crop=3840:1880:0:140,"),
        "the crop first: {graph}"
    );
    assert!(graph.ends_with("split=2[encoded][measured]"), "{graph}");
}

/// Runs with MKVToolNix in tools/. ffmpeg copies the synthetic profile 7
/// source into an MP4 file, its EL in band, in each shape of its video's
/// edit list (`Mp4EditShapes`). The reader serves each for the bake. It
/// refuses four of them the carry. Each is baked through a whole job, its
/// RPUs written at 8.1. Each output passes the job's verify, and its RPU
/// maps by the identity. Its video holds the frames of mkvmerge's copy of
/// the MP4, from where that copy starts them
#[tokio::test]
async fn an_mp4_bake_runs_through_a_whole_job_on_each_shape_of_edit_list() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    // the source's own MP4 marks its IRAPs alone as sync samples, which
    // ffmpeg's cut seeks back to
    let own = written.write_mp4(dir.path(), "own.mp4", ElParameterSets::InSamples);
    let own = own.to_string_lossy().into_owned();
    // each copy keeps the Dolby Vision record
    let copied = ["-strict", "unofficial"];
    let into_mp4 = [&["-i", &own, "-c", "copy"][..], &copied].concat();
    let video = ffmpeg_to_file(dir.path(), "p7.mp4", &into_mp4);
    // the source lasts half a second. The cut keeps the frames from its
    // first ahead of its edit
    let shapes = Mp4EditShapes::write(dir.path(), &video, &copied, 1, "0.1");
    let refused = |refusal| Mp4Answer::Refused(Mp4Refusal::CarryEdit(refusal));
    let empty_edit = refused(CarryEditRefusal::EmptyEdit);
    let shapes = [
        (shapes.no_edits, Mp4Answer::Served),
        (shapes.from_first_frame, Mp4Answer::Served),
        (shapes.primed, Mp4Answer::Served),
        (shapes.primed_44100, Mp4Answer::Served),
        (shapes.cut, refused(CarryEditRefusal::MovedStart)),
        (shapes.end_trimmed, refused(CarryEditRefusal::TrimmedEnd)),
        (shapes.delayed, empty_edit),
        (shapes.delayed_beside_aac, empty_edit),
    ];
    for (input, carry) in shapes {
        let probe = probe::probe_with(&tools, &input).await.unwrap();
        let facts = probe.video(0).and_then(|video| video.common.mp4).unwrap();
        assert_eq!(
            (facts.carry, facts.bake),
            (carry, Mp4Answer::Served),
            "{input:?}"
        );
        let output = input.with_extension("mkv");
        let mut spec = RemuxSpec::keeping_all(&probe, &input, &output);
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
        assert_eq!(losses(&spec, &probe), [], "{input:?}");
        run_clean(&tools, &spec).await;

        let baked = probe::probe_with(&tools, &output).await.unwrap();
        assert_rpus_at_8_1(&baked, &format!("the bake of {input:?}"));
        let copy = input.with_extension("copy.mkv");
        let paths = [&copy, &input].map(|path| path.to_string_lossy().into_owned());
        run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &paths[0], &paths[1]]);
        let copied = probe::probe_with(&tools, &copy).await.unwrap();
        let placed = |probe: &MediaInfo| {
            let common = &probe.video(0).unwrap().common;
            (common.frames, common.start_secs.unwrap())
        };
        let ((frames, start), (copied_frames, copied_start)) = (placed(&baked), placed(&copied));
        assert_eq!(frames, Some(FRAMES as u64), "{input:?}");
        assert_eq!(frames, copied_frames, "{input:?}");
        let placement = format!("{input:?}: {start} s, mkvmerge's copy at {copied_start} s");
        assert!((start - copied_start).abs() <= 0.001, "{placement}");
    }
}
