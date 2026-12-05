use std::path::Path;
use std::slice::from_ref;

use super::tests::render;
use super::video_encode_tests::kept_by_mkvmerge;
use super::{Step, compile, fed_by_the_mux, graph, probe_as_the_job_reads, remux};
use crate::changes::changes;
use crate::dovi::{Conversion, StreamFormat};
use crate::job::Divergence;
use crate::mp4::{CarryEditRefusal, SampleCountMismatch};
use crate::probe::{
    DvProfile, FragmentedTrack, HdrFormat, MediaInfo, MkvmergeMislabel, Mp4Answer, Mp4Facts,
    Mp4Refusal, ProjectionPose, Track, TrackHeader, TrackKind, VideoTrack,
};
use crate::spec::{
    ActiveArea, Destination, DolbyVision, DvTarget, ExtractRef, Extraction, Hdr10Plus, Intents,
    Offer, RemuxSpec, SpecError, TrackRef, TrackTransform, VideoIntents, offers,
};
use crate::testing::{
    as_av1_track, audio, dolby_vision_7, info, mp4_extraction_facts, plan_context, video,
    wide_pq_dolby_vision, x265_encode,
};
use crate::warnings::{MetadataLossCause, Warning, warnings};

const MP4_FORMAT: &str = "mov,mp4,m4a,3gp,3g2,mj2";

/// The video of `mp4_of`
pub(super) const VIDEO: TrackRef = TrackRef::input(0);

/// What remuxkit's MP4 reader says of a track it serves for every feature
/// but the bake, which it starts at `start` nanoseconds after its edit
pub(super) fn served(start: i64) -> Mp4Facts {
    Mp4Facts {
        start_nanos: Some(start),
        first_block_nanos: Some(start),
        pass: Mp4Answer::Served,
        carry: Mp4Answer::Served,
        ..mp4_extraction_facts(Mp4Answer::Served)
    }
}

/// The probe of an MP4 file of `tracks`, each numbered by its place from 1
/// and started by the reader at the nanoseconds of its place in `starts`.
/// The reader serves the video at place 0 for the pass, the rest for their
/// extraction
pub(super) fn mp4_of(tracks: Vec<Track>, starts: &[i64]) -> MediaInfo {
    let mut probe = info(tracks);
    probe.container.format = Some(MP4_FORMAT.to_owned());
    for (place, (track, &start)) in probe.tracks.iter_mut().zip(starts).enumerate() {
        let common = track.common_mut().unwrap();
        common.number = Some(u64::from(common.index) + 1);
        common.mp4 = Some(match place {
            0 => served(start),
            _ => Mp4Facts {
                start_nanos: Some(start),
                first_block_nanos: Some(start),
                ..mp4_extraction_facts(Mp4Answer::Served)
            },
        });
    }

    probe
}

/// An MP4 file of a profile 7 HEVC video and an AAC track, started at
/// `video_start` and at `audio_start` nanoseconds
fn p7_beside_audio(video_start: i64, audio_start: i64) -> MediaInfo {
    mp4_of(
        vec![dolby_vision_7(0), audio(1)],
        &[video_start, audio_start],
    )
}

/// `probe` with the sample tables of its track at `place` in disagreement.
/// remuxkit's muxer leaves the jobs of such a file to mkvmerge
/// (`ops::mux::muxes`), whose route a test of these holds
fn left_to_mkvmerge(mut probe: MediaInfo, place: usize) -> MediaInfo {
    let common = probe.tracks[place].common_mut().unwrap();
    let facts = common.mp4.as_mut().unwrap();
    facts.table_mismatch = Some(SampleCountMismatch {
        sized: 2,
        timed: 1,
        chunked: 2,
    });

    probe
}

/// The video of `probe`
pub(super) fn video_mut(probe: &mut MediaInfo) -> &mut VideoTrack {
    match &mut probe.tracks[0] {
        Track::Video(video) => video,
        _ => unreachable!("the video is at place 0"),
    }
}

/// The job that keeps every track of `probe`, from `in.mp4` into `out.mkv`,
/// with `set` asked of the video
pub(super) fn converting(probe: &MediaInfo, set: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    }];

    spec
}

/// The video's conversion to `target`
fn to_target(target: DvTarget) -> VideoIntents {
    VideoIntents {
        dolby_vision: Some(DolbyVision {
            target,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    }
}

/// The conversions of the job of `spec` on `probe`
fn conversions(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<Conversion> {
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec));
    let order = graph.order().unwrap();
    let converted = order.iter().filter_map(|&node| match &graph[node].step {
        Step::Convert(conversion) => Some((**conversion).clone()),
        _ => None,
    });

    converted.collect()
}

/// mkvmerge's arguments of the job of `spec` on `probe`
pub(super) fn remux_args(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec));
    let order = graph.order().unwrap();
    let args = order.iter().find_map(|&node| match &graph[node].step {
        Step::Remux { args } => Some(args),
        _ => None,
    });

    (args.expect("a remux").iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// The value of `option` in `args`, each time it is given
pub(super) fn values<'a>(args: &'a [String], option: &str) -> Vec<&'a str> {
    (args.windows(2))
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
        .collect()
}

/// Where mkvmerge writes the output, the pass reads the MP4 track by its
/// track_ID, moved as mkvmerge moves the file's kept tracks. It writes a
/// bare stream and the times of its frames, which mkvmerge reads in the
/// video's place. The MP4's own input keeps the move of a plain remux: a
/// sync when the video was its earliest track
#[test]
fn a_converted_mp4_video_is_read_from_its_bare_stream_at_the_times_of_its_file() {
    // the AAC's priming starts it first
    let primed = left_to_mkvmerge(p7_beside_audio(0, -21_333_333), 1);
    let spec = converting(&primed, to_target(DvTarget::Profile81));
    let [conversion] = &conversions(&spec, &primed)[..] else {
        panic!("one conversion");
    };
    assert_eq!(
        (conversion.format, conversion.track, conversion.moved_nanos),
        (StreamFormat::Mp4, Some(1), 21_333_333)
    );
    assert_eq!(conversion.output_format, StreamFormat::Raw);
    let output = conversion.output.clone().unwrap();
    let times = conversion.timestamps.clone().unwrap();

    let args = remux_args(&spec, &primed);
    let times_of = format!("0:{}", times.display());
    assert_eq!(values(&args, "--timestamps"), [times_of.as_str()]);
    assert!(args.contains(&output.display().to_string()));
    assert_eq!(values(&args, "--sync"), Vec::<&str>::new());

    // B-frames without an edit list start the video first
    let b_frames = left_to_mkvmerge(p7_beside_audio(-83_416_666, 0), 1);
    let spec = converting(&b_frames, to_target(DvTarget::Profile81));
    let moved: Vec<i64> = (conversions(&spec, &b_frames).iter())
        .map(|c| c.moved_nanos)
        .collect();
    assert_eq!(moved, [83_416_666]);
    assert_eq!(values(&remux_args(&spec, &b_frames), "--sync"), ["1:83"]);
}

/// Where mkvmerge writes the output and remuxkit's reader does not time a
/// kept track, the job's move is ffprobe's. The converted video's stream
/// is placed by it, and the plan says so. remuxkit's muxer reads no
/// scratch file, and the plan of its job warns of none
#[test]
fn a_converted_mp4_video_placed_by_ffprobes_starts_is_warned_of() {
    let mut probe = left_to_mkvmerge(p7_beside_audio(0, -21_333_333), 1);
    let spec = converting(&probe, to_target(DvTarget::Profile81));
    let placed = |probe: &MediaInfo| {
        let found = warnings(&spec, &plan_context(probe)).into_iter();
        let placed = found.filter(|w| matches!(w, Warning::Mp4TrackPlacedByFfprobe { .. }));
        placed.collect::<Vec<_>>()
    };
    assert_eq!(placed(&probe), Vec::new());

    probe.tracks[1]
        .common_mut()
        .unwrap()
        .mp4
        .as_mut()
        .unwrap()
        .timed = false;
    let warned = Warning::Mp4TrackPlacedByFfprobe {
        track: VIDEO,
        kind: TrackKind::Video,
    };
    assert_eq!(placed(&probe), [warned]);

    let facts = probe.tracks[1].common_mut().unwrap().mp4.as_mut().unwrap();
    facts.table_mismatch = None;
    assert!(super::mux::muxes(&spec, std::slice::from_ref(&probe)));
    assert_eq!(placed(&probe), Vec::new());
}

/// Where mkvmerge writes the output, a converted MP4 video keeps the turn
/// of its `tkhd` as mkvmerge's pose, which a bare stream does not hold. An
/// encode has no pose of its own
#[test]
fn a_turned_mp4_video_keeps_its_pose_on_its_converted_stream() {
    let mut probe = left_to_mkvmerge(p7_beside_audio(0, 0), 1);
    let spec = converting(&probe, to_target(DvTarget::Profile81));
    let poses = |spec: &RemuxSpec, probe: &MediaInfo| {
        let args = remux_args(spec, probe);
        let yaw = values(&args, "--projection-pose-yaw").join(" ");
        let roll = values(&args, "--projection-pose-roll").join(" ");
        (yaw, roll)
    };
    assert_eq!(poses(&spec, &probe), (String::new(), String::new()));

    video_mut(&mut probe).pose = Some(ProjectionPose {
        yaw: 0.0,
        roll: 90.0,
    });
    assert_eq!(poses(&spec, &probe), ("0:0".to_owned(), "0:90".to_owned()));
    video_mut(&mut probe).pose = Some(ProjectionPose {
        yaw: 180.0,
        roll: -90.0,
    });
    assert_eq!(
        poses(&spec, &probe),
        ("0:180".to_owned(), "0:-90".to_owned())
    );

    let encoded = converting(
        &probe,
        VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        },
    );
    assert_eq!(poses(&encoded, &probe), (String::new(), String::new()));
}

/// The colour of BT.2020 and PQ that an MP4 track's `colr` declares, and a
/// display size of twice its height in width
fn wide_pq(video: &mut VideoTrack) {
    video.header = Some(TrackHeader {
        color_primaries: Some(9),
        color_transfer_characteristics: Some(16),
        color_matrix_coefficients: Some(9),
        ..TrackHeader::default()
    });
    video.display_size = Some((2160, 1080));
}

/// The colour and the display size of `args`, in mkvmerge's options of the
/// track
fn picture_options(args: &[String]) -> Vec<(&str, &str)> {
    let options = [
        "--colour-primaries",
        "--colour-transfer-characteristics",
        "--colour-matrix-coefficients",
        "--display-dimensions",
    ];

    (options.into_iter())
        .flat_map(|option| values(args, option).into_iter().map(move |v| (option, v)))
        .collect()
}

/// Where mkvmerge writes the output, a converted MP4 video keeps the
/// colour and the display size mkvmerge gives its copy of the track from
/// `colr` and `tkhd`. Neither a bare stream nor a pass's Matroska file
/// holds them as the MP4 does. An encode keeps the colour, and states its
/// own pixels' shape
#[test]
fn a_converted_mp4_video_keeps_the_colour_and_the_display_size_of_its_track() {
    let mut probe = left_to_mkvmerge(p7_beside_audio(0, 0), 1);
    wide_pq(video_mut(&mut probe));
    let spec = converting(&probe, to_target(DvTarget::Profile81));
    let wide = [
        ("--colour-primaries", "0:9"),
        ("--colour-transfer-characteristics", "0:16"),
        ("--colour-matrix-coefficients", "0:9"),
        ("--display-dimensions", "0:2160x1080"),
    ];
    assert_eq!(picture_options(&remux_args(&spec, &probe)), wide);

    let p10 = DvProfile::P10 { compat_id: 1 };
    let mut av1 = wide_pq_dolby_vision(0, p10, 8, None);
    let Track::Video(video) = &mut av1 else {
        unreachable!()
    };
    as_av1_track(video);
    wide_pq(video);
    let av1 = left_to_mkvmerge(mp4_of(vec![av1, audio(1)], &[0, 0]), 1);
    let spec = converting(&av1, to_target(DvTarget::Profile81));
    assert_eq!(picture_options(&remux_args(&spec, &av1)), wide);

    let encoded = converting(
        &probe,
        VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        },
    );
    assert_eq!(picture_options(&remux_args(&encoded, &probe)), wide[..3]);
}

/// Verify expects the colour of a converted MP4 video's `colr` back
#[test]
fn verify_expects_the_colour_of_a_converted_mp4_video() {
    let mut probe = p7_beside_audio(0, 0);
    wide_pq(video_mut(&mut probe));
    let spec = converting(&probe, to_target(DvTarget::Profile81));
    let found = |header: Option<TrackHeader>| {
        let mut written = probe.clone();
        written.container.format = Some("matroska,webm".to_owned());
        video_mut(&mut written).header = header;
        let found = remux::verify(&spec, &plan_context(&probe), &written, &[]).into_iter();
        found
            .filter(|divergence| divergence.field.starts_with("colour"))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        found(probe.video(0).and_then(|video| video.header.clone())),
        []
    );
    let lost = [
        diverged(0, "colour primaries", "9", "(none)"),
        diverged(0, "colour transfer characteristics", "16", "(none)"),
        diverged(0, "colour matrix coefficients", "9", "(none)"),
    ];
    assert_eq!(found(None), lost);
}

/// Where mkvmerge writes the output, the pass writes a converted AV1 track
/// of an MP4 into a Matroska file of its own, which mkvmerge reads as a
/// scratch Matroska file
#[test]
fn a_converted_av1_mp4_video_is_read_from_a_matroska_file_of_its_own() {
    let p10 = DvProfile::P10 { compat_id: 1 };
    let mut av1 = wide_pq_dolby_vision(0, p10, 8, None);
    let Track::Video(video) = &mut av1 else {
        unreachable!()
    };
    as_av1_track(video);
    let probe = left_to_mkvmerge(mp4_of(vec![av1, audio(1)], &[0, 0]), 1);
    let crop = VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let spec = converting(&probe, crop);

    let [conversion] = &conversions(&spec, &probe)[..] else {
        panic!("one conversion");
    };
    assert_eq!(
        (conversion.format, conversion.output_format),
        (StreamFormat::Mp4, StreamFormat::Matroska)
    );
    assert_eq!(conversion.timestamps, None);
    let output = conversion.output.clone().unwrap();
    let args = remux_args(&spec, &probe);
    let at = args
        .iter()
        .position(|arg| *arg == output.display().to_string());
    let before = &args[..at.expect("the scratch file is read")];
    assert_eq!(before.last().map(String::as_str), Some("--no-track-tags"));
    assert_eq!(values(&args, "--timestamps"), Vec::<&str>::new());
}

/// The validation and the offers ask the pass's answer of an MP4 track. The
/// HDR10+ measure reads the track as the pass does. A change across an
/// encode asks the carry's answer
#[test]
fn the_pass_answer_of_an_mp4_track_opens_its_gates() {
    let probe = p7_beside_audio(0, 0);
    let validated = |spec: &RemuxSpec, probe: &MediaInfo| spec.validate(&plan_context(probe));
    let spec = converting(&probe, to_target(DvTarget::Profile81));
    assert_eq!(validated(&spec, &probe), Ok(()));
    let offered = |probe: &MediaInfo| {
        let mut found = offers(VIDEO, probe).into_iter();
        found.find_map(|offer| match offer {
            Offer::DolbyVision { measurable, .. } => Some(measurable),
            _ => None,
        })
    };
    assert_eq!(offered(&probe), Some(false), "offered, but not measured");

    // the reader's refusal names the reason
    let mut refused = probe.clone();
    let facts = video_mut(&mut refused).common.mp4.as_mut().unwrap();
    facts.pass = Mp4Answer::Refused(Mp4Refusal::NoTrack);
    let spec = converting(&refused, to_target(DvTarget::Profile81));
    let transform = SpecError::TransformMp4Refused {
        track: VIDEO,
        refusal: Mp4Refusal::NoTrack,
    };
    assert_eq!(validated(&spec, &refused), Err(vec![transform]));
    assert_eq!(offered(&refused), None);
    let mut extracting = RemuxSpec::keeping_all(&refused, "in.mp4", "out.mkv");
    extracting
        .extracts
        .push(Extraction::rpu(VIDEO, "out.rpu.bin"));
    let extraction = SpecError::ExtractMetadataMp4Refused {
        subject: ExtractRef::Rpu(VIDEO),
        refusal: Mp4Refusal::NoTrack,
    };
    assert_eq!(validated(&extracting, &refused), Err(vec![extraction]));
    let mut extracting = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    extracting
        .extracts
        .push(Extraction::rpu(VIDEO, "out.rpu.bin"));
    assert_eq!(validated(&extracting, &probe), Ok(()));

    // a file the reader did not read
    let mut unread = probe.clone();
    video_mut(&mut unread).common.mp4 = None;
    unread.container.mp4_reader_failure = Some("the file has no moov box".to_owned());
    let spec = converting(&unread, to_target(DvTarget::Profile81));
    let errors = validated(&spec, &unread).unwrap_err();
    let file_unread = SpecError::TransformMp4Refused {
        track: VIDEO,
        refusal: Mp4Refusal::FileUnread,
    };
    assert!(errors.contains(&file_unread), "{errors:?}");

    // the measure, served and refused with the pass
    let mut pq = measurable_mp4();
    let spec = converting(&pq, measured());
    assert_eq!(validated(&spec, &pq), Ok(()));
    assert_eq!(offered(&pq), Some(true), "offered and measured");
    let facts = video_mut(&mut pq).common.mp4.as_mut().unwrap();
    facts.pass = Mp4Answer::Refused(Mp4Refusal::NoTrack);
    let refused = SpecError::TransformMp4Refused {
        track: VIDEO,
        refusal: Mp4Refusal::NoTrack,
    };
    assert_eq!(validated(&spec, &pq), Err(vec![refused]));
    assert_eq!(offered(&pq), None);

    // the carry across an encode, refused by the reader in a job mkvmerge
    // writes. The mux feeds the reader's frames to the encode, and the
    // refusal does not stand in its job
    let encoded = VideoIntents {
        encode: Some(x265_encode()),
        ..to_target(DvTarget::Profile81)
    };
    let mut refused = probe.clone();
    let facts = video_mut(&mut refused).common.mp4.as_mut().unwrap();
    let cut = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);
    facts.carry = Mp4Answer::Refused(cut);
    let spec = converting(&refused, encoded);
    let errors = validated(&spec, &kept_by_mkvmerge(&refused)).unwrap_err();
    let not_carried = SpecError::TransformMp4CarryRefused {
        track: VIDEO,
        refusal: cut,
    };
    assert!(errors.contains(&not_carried), "{errors:?}");
    let errors = validated(&spec, &refused).err().unwrap_or_default();
    assert!(!errors.contains(&not_carried), "{errors:?}");
}

/// `probe` as the probe gives a fragmented file: the reader's facts of
/// each track apart, under its track_ID
fn fragmented(probe: &MediaInfo) -> MediaInfo {
    let mut probe = probe.clone();
    probe.container.mp4_fragmented = true;
    for track in &mut probe.tracks {
        let common = track.common_mut().unwrap();
        let track_id = common.number.take().unwrap() as u32;
        let facts = common.mp4.take().unwrap();
        common.fragmented = Some(FragmentedTrack {
            track_id,
            codec_id: None,
            facts,
        });
    }

    probe
}

/// `probe` with its audio, track 1, left to mkvmerge. The muxer takes no
/// track without a TrackNumber or a fragmented file's track_ID
fn audio_left_to_mkvmerge(probe: &MediaInfo) -> MediaInfo {
    let mut probe = kept_by_mkvmerge(probe);
    probe.tracks[1].common_mut().unwrap().fragmented = None;

    probe
}

/// The carry's refusals of an MP4 track's edit list do not stand where the
/// mux feeds the track to its encode: ffmpeg encodes the frames the reader
/// gives, at the reader's times. Neither validate's refusal of a change
/// across the encode, nor the warning of a plain encode's loss, nor the
/// CHANGES lines of the loss, which are those of a track the reader serves.
/// They stand where the mux does not feed the track: in a job mkvmerge
/// keeps, and for a picture encode that is only extracted. The refusal of a
/// fragmented file stands in each. The probe reads no RPU of such a file's
/// track, which the carry would need
#[test]
fn the_carrys_refusals_of_an_edit_list_stand_only_where_the_mux_does_not_feed_the_track() {
    let audio_track = TrackRef::input(1);
    let carried_by = |carry: Mp4Answer| {
        let p81 = DvProfile::P8 { compat_id: 1 };
        let mut probe = mp4_of(
            vec![wide_pq_dolby_vision(0, p81, 8, None), audio(1)],
            &[0, 0],
        );
        video_mut(&mut probe).common.mp4.as_mut().unwrap().carry = carry;
        probe
    };
    let served = carried_by(Mp4Answer::Served);
    let lines = |spec: &RemuxSpec, probe: &MediaInfo| changes(spec, &plan_context(probe));
    let errors = |spec: &RemuxSpec, probe: &MediaInfo| {
        spec.validate(&plan_context(probe))
            .err()
            .unwrap_or_default()
    };
    let lost = |spec: &RemuxSpec, probe: &MediaInfo| {
        let found = warnings(spec, &plan_context(probe)).into_iter();
        let causes = found.filter_map(|warning| match warning {
            Warning::DynamicMetadataLost { cause, .. } => Some(cause),
            _ => None,
        });
        causes.collect::<Vec<_>>()
    };
    let cropped = VideoIntents {
        encode: Some(x265_encode()),
        dolby_vision: Some(DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let plain = VideoIntents {
        encode: Some(x265_encode()),
        ..VideoIntents::default()
    };

    let edits = [
        CarryEditRefusal::EmptyEdit,
        CarryEditRefusal::MovedStart,
        CarryEditRefusal::TrimmedEnd,
    ];
    let mut cases: Vec<(Mp4Refusal, MediaInfo)> = (edits.into_iter())
        .map(|edit| {
            let refusal = Mp4Refusal::CarryEdit(edit);
            (refusal, carried_by(Mp4Answer::Refused(refusal)))
        })
        .collect();
    cases.push((Mp4Refusal::Fragmented, fragmented(&served)));
    for (refusal, probe) in cases {
        let stands_fed = refusal == Mp4Refusal::Fragmented;
        let not_carried = SpecError::TransformMp4CarryRefused {
            track: VIDEO,
            refusal,
        };
        // a fragmented file's track is refused the pass first, for the
        // same reason
        let not_passed = SpecError::TransformMp4Refused {
            track: VIDEO,
            refusal,
        };
        let refused =
            |errors: &[SpecError]| errors.contains(&not_carried) || errors.contains(&not_passed);
        let warned = vec![MetadataLossCause::Mp4CarryRefused(refusal)];

        // fed by the mux
        let spec = converting(&probe, cropped.clone());
        assert!(fed_by_the_mux(&spec, from_ref(&probe), VIDEO), "{refusal}");
        let errors_fed = errors(&spec, &probe);
        let refused_fed = refused(&errors_fed);
        assert_eq!(refused_fed, stands_fed, "{refusal}: {errors_fed:?}");
        let plain_job = converting(&probe, plain.clone());
        let lost_fed = lost(&plain_job, &probe);
        let expected = if stands_fed { &warned[..] } else { &[] };
        assert_eq!(lost_fed, expected, "{refusal}");
        let as_served = lines(&plain_job, &probe) == lines(&plain_job, &served);
        assert_eq!(as_served, !stands_fed, "{refusal}");

        // a job mkvmerge keeps
        let kept = audio_left_to_mkvmerge(&probe);
        assert!(!fed_by_the_mux(&spec, from_ref(&kept), VIDEO), "{refusal}");
        assert!(refused(&errors(&spec, &kept)), "{refusal}");
        assert_eq!(lost(&converting(&kept, plain.clone()), &kept), warned);
        let kept_served = kept_by_mkvmerge(&served);
        assert_ne!(lines(&plain_job, &kept), lines(&plain_job, &kept_served));

        // a picture encode only extracted
        let mut extracted = converting(&probe, cropped.clone());
        extracted.select_tracks(&[audio_track]).unwrap();
        extracted.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
        let fed = fed_by_the_mux(&extracted, from_ref(&probe), VIDEO);
        assert!(!fed, "{refusal}");
        let errors = errors(&extracted, &probe);
        assert!(refused(&errors), "{refusal}: {errors:?}");
    }
}

/// A front end asks the probe of an MP4 video as the job reads the file,
/// so its carry's answer is the one validate gives the job. The video's
/// edit list cuts its start. The mux feeds the video to an encode, so the
/// cut is served for the carry, whether the encode is set in the job or
/// only given. Without an encode, whether none is set or the one set is
/// taken off, and in a job mkvmerge keeps, the probe's refusal stands. The
/// audio beside it keeps its answers
#[test]
fn a_front_end_reads_an_mp4_video_as_the_job_reads_it() {
    let cut = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);
    let p81 = DvProfile::P8 { compat_id: 1 };
    let mut probe = mp4_of(
        vec![wide_pq_dolby_vision(0, p81, 8, None), audio(1)],
        &[0, 0],
    );
    video_mut(&mut probe).common.mp4.as_mut().unwrap().carry = Mp4Answer::Refused(cut);
    let kept = kept_by_mkvmerge(&probe);
    let encoded = VideoIntents {
        encode: Some(x265_encode()),
        ..VideoIntents::default()
    };
    let given = Intents::Video(encoded.clone());
    let plain = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    let encoding = converting(&probe, encoded);
    let answers = |spec: &RemuxSpec, probe: &MediaInfo, intents: Option<&Intents>| {
        let context = plan_context(probe);
        let read = probe_as_the_job_reads(spec, &context, VIDEO, intents).unwrap();
        let answer = |id: u64| read.track(id).and_then(|(_, common)| common.mp4);
        (answer(0).map(|facts| facts.carry), answer(1))
    };
    let audio_facts = probe.tracks[1].common().unwrap().mp4;

    let served = (Some(Mp4Answer::Served), audio_facts);
    let refused = (Some(Mp4Answer::Refused(cut)), audio_facts);
    assert_eq!(answers(&plain, &probe, Some(&given)), served);
    assert_eq!(
        answers(&encoding, &probe, encoding.transform(VIDEO)),
        served
    );
    assert_eq!(answers(&plain, &probe, plain.transform(VIDEO)), refused);
    assert_eq!(answers(&encoding, &probe, None), refused);
    assert_eq!(
        answers(&encoding, &kept, encoding.transform(VIDEO)),
        refused
    );
}

/// An MP4 file of a profile 8.1 video whose picture can be measured for
/// HDR10+
pub(super) fn measurable_mp4() -> MediaInfo {
    let p81 = DvProfile::P8 { compat_id: 1 };
    let mut probe = mp4_of(vec![wide_pq_dolby_vision(0, p81, 8, None)], &[0]);
    video_mut(&mut probe).pix_fmt = Some("yuv420p10le".to_owned());

    probe
}

/// The video's HDR10+, measured
pub(super) fn measured() -> VideoIntents {
    VideoIntents {
        hdr10plus: Some(Hdr10Plus::Measured),
        ..VideoIntents::default()
    }
}

/// The measuring step reads the MP4 track by its track_ID, as the pass
/// does. The mux after it converts the track with the measured JSON. A job
/// that only extracts the measured JSON is the measuring step alone
#[test]
fn an_mp4_video_is_measured_out_of_its_file_by_its_track_id() {
    let probe = measurable_mp4();
    let spec = converting(&probe, measured());
    let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
    let order = graph.order().unwrap();
    let &[measure, mux] = order.as_slice() else {
        panic!("two steps, got {}", order.len());
    };
    let Step::MeasureHdr10Plus(measurement) = &graph[measure].step else {
        panic!("the measurement first");
    };
    assert_eq!(
        (measurement.input.as_path(), measurement.format),
        (Path::new("in.mp4"), StreamFormat::Mp4)
    );
    assert_eq!(measurement.track, Some(1));
    let Step::Mux(mux) = &graph[mux].step else {
        panic!("the mux after it");
    };
    let conversion = mux.tracks[0]
        .conversion
        .as_ref()
        .expect("the video converted");
    assert_eq!(
        (conversion.format, conversion.track),
        (StreamFormat::Mp4, Some(1))
    );
    assert_eq!(
        conversion.hdr10plus_in.as_ref(),
        Some(&measurement.files.json)
    );

    let mut extracting = RemuxSpec::keeping_all_to(&probe, "in.mp4", Destination::Untouched);
    extracting.transforms = converting(&probe, measured()).transforms;
    extracting.extracts = vec![Extraction::hdr10plus(VIDEO, "in.json")];
    assert_eq!(extracting.validate(&plan_context(&probe)), Ok(()));
    let graph = compile(
        &extracting,
        &plan_context(&probe),
        graph::anchor(&extracting),
    );
    let order = graph.order().unwrap();
    let &[measure] = order.as_slice() else {
        panic!("the measurement alone, got {} steps", order.len());
    };
    let Step::MeasureHdr10Plus(measurement) = &graph[measure].step else {
        panic!("the measurement");
    };
    assert_eq!(
        (measurement.format, measurement.track),
        (StreamFormat::Mp4, Some(1))
    );
    assert_eq!(measurement.files.json, Path::new("in.json"));
}

/// mkvmerge writes a copied Dolby Vision AVC or AV1 video of an MP4 as
/// `V_QUICKTIME`. The job's extraction of the file writes the video into a
/// Matroska file of its own, under the reader's entry, and mkvmerge reads it
/// there. Its blocks hold their times after the job's move, so it takes no
/// sync, and the plan warns of nothing
#[test]
fn a_dolby_vision_avc_copy_of_an_mp4_is_read_from_a_matroska_file_of_its_own() {
    let mut probe = mp4_of(vec![video(0), audio(1)], &[0, -21_333_333]);
    let avc = video_mut(&mut probe);
    avc.common.codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
    let facts = avc.common.mp4.as_mut().unwrap();
    facts.pass = Mp4Answer::Refused(Mp4Refusal::NotHevcOrAv1);
    facts.mkvmerge_mislabel = Some(MkvmergeMislabel::QuickTimeVideo);
    let spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");

    let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
    let rendered = render(&graph);
    let scratch = "out.mkv.remuxkit-tmp.0.0.mkv";
    assert!(
        rendered.contains(&format!("in.mp4 tracks 1:{scratch}")),
        "{rendered}"
    );
    let args = remux_args(&spec, &probe);
    let at = args.iter().position(|arg| arg == scratch).expect("read");
    assert_eq!(args[at - 1], "--no-track-tags");
    assert_eq!(values(&args, "--sync"), Vec::<&str>::new());
    let mislabelled = |spec: &RemuxSpec, probe: &MediaInfo| {
        let found = warnings(spec, &plan_context(probe)).into_iter();
        found
            .filter(|w| matches!(w, Warning::Mp4TrackMislabelled { .. }))
            .count()
    };
    assert_eq!(mislabelled(&spec, &probe), 0);

    // without the reader's move the blocks' times are not known, and
    // mkvmerge passes the video through
    let mut untimed = probe.clone();
    let facts = untimed.tracks[1]
        .common_mut()
        .unwrap()
        .mp4
        .as_mut()
        .unwrap();
    facts.timed = false;
    let spec = RemuxSpec::keeping_all(&untimed, "in.mp4", "out.mkv");
    assert!(
        !render(&compile(
            &spec,
            &plan_context(&untimed),
            graph::anchor(&spec)
        ))
        .contains(scratch)
    );
    assert_eq!(mislabelled(&spec, &untimed), 1);
}

/// The output's track at place 0, of `codec_id`, in the Dolby Vision of
/// `hdr`, holding `frames`
fn written_video(codec_id: &str, hdr: HdrFormat, frames: u64) -> MediaInfo {
    let mut written = info(vec![video(0)]);
    written.container.format = Some("matroska,webm".to_owned());
    let written_video = video_mut(&mut written);
    written_video.common.codec_id = Some(codec_id.to_owned());
    written_video.common.frames = Some(frames);
    written_video.hdr = hdr;

    written
}

/// A divergence of the output's track at `track`
fn diverged(track: usize, field: &str, expected: &str, actual: &str) -> Divergence {
    Divergence {
        track: Some(track),
        field: field.to_owned(),
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    }
}

/// Verify expects the reader's CodecID of a Dolby Vision video read from
/// its Matroska file, and the Dolby Vision of its source. It counts the
/// frames as a copy's
#[test]
fn verify_expects_the_readers_entry_of_a_video_read_from_its_matroska_file() {
    let p81 = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
    let mut probe = mp4_of(vec![video(0)], &[0]);
    let avc = video_mut(&mut probe);
    avc.common.codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
    avc.common.frames = Some(72);
    avc.hdr = p81;
    avc.common.mp4.as_mut().unwrap().mkvmerge_mislabel = Some(MkvmergeMislabel::QuickTimeVideo);
    let spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    let found = |written: &MediaInfo| remux::verify(&spec, &plan_context(&probe), written, &[]);

    assert_eq!(
        found(&written_video("V_MPEG4/ISO/AVC", p81, 72)),
        Vec::new()
    );
    assert_eq!(
        found(&written_video("V_QUICKTIME", p81, 72)),
        [diverged(0, "codec", "V_MPEG4/ISO/AVC", "V_QUICKTIME")]
    );
    assert_eq!(
        found(&written_video("V_MPEG4/ISO/AVC", HdrFormat::Sdr, 72)),
        [diverged(0, "Dolby Vision", "P8.1", "SDR")]
    );
    assert_eq!(
        found(&written_video("V_MPEG4/ISO/AVC", p81, 45)),
        [diverged(0, "frames", "72", "45")]
    );

    // the colour of the source's `colr`
    let mut coloured = probe.clone();
    wide_pq(video_mut(&mut coloured));
    let spec = RemuxSpec::keeping_all(&coloured, "in.mp4", "out.mkv");
    let mut written = written_video("V_MPEG4/ISO/AVC", p81, 72);
    let found = remux::verify(&spec, &plan_context(&coloured), &written, &[]);
    let lost = diverged(0, "colour primaries", "9", "(none)");
    assert!(found.contains(&lost), "{found:?}");
    video_mut(&mut written).header = coloured.video(0).and_then(|video| video.header.clone());
    assert_eq!(
        remux::verify(&spec, &plan_context(&coloured), &written, &[]),
        []
    );
}

/// A pass writes every block of an MP4 video it converts, and verify counts
/// them
#[test]
fn verify_counts_the_frames_of_a_converted_mp4_video() {
    let mut probe = p7_beside_audio(0, 0);
    video_mut(&mut probe).common.frames = Some(72);
    let spec = converting(&probe, to_target(DvTarget::Profile81));
    let frames = |frames: u64| {
        let mut written = probe.clone();
        written.container.format = Some("matroska,webm".to_owned());
        video_mut(&mut written).common.frames = Some(frames);
        let found = remux::verify(&spec, &plan_context(&probe), &written, &[]);
        (found.into_iter())
            .filter(|divergence| divergence.field == "frames")
            .collect::<Vec<_>>()
    };

    assert_eq!(frames(72), Vec::new());
    assert_eq!(frames(45), [diverged(0, "frames", "72", "45")]);
}
