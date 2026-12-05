use super::mp4_pass_tests::{
    VIDEO, converting, measurable_mp4, measured, mp4_of, remux_args, values, video_mut,
};
use super::tests::render;
use super::video_encode_tests::{flac_audio, kept_by_mkvmerge};
use super::{Step, compile, graph};
use crate::changes::{Change, TransformChange, changes};
use crate::dovi::{Carry, Mp4SourceClock, StreamFormat};
use crate::hdr10plus_measure::Measurement;
use crate::mp4::CarryEditRefusal;
use crate::probe::{
    BitstreamInfo, ContainerCrop, DvProfile, MediaInfo, Mp4Answer, Mp4Refusal, TrackKind,
};
use crate::spec::{
    DolbyVision, DvTarget, Extraction, Hdr10Plus, RemuxSpec, SpecError, TrackRef, VideoIntents,
};
use crate::testing::{
    audio, hdr10, plan_context, svt_av1_encode, wide_pq_dolby_vision, x265_encode,
};
use crate::warnings::{DynamicMetadata, MetadataLossCause, Warning, warnings};

pub(super) const AUDIO: TrackRef = TrackRef::input(1);

/// The move of a file whose AAC is primed at 48 kHz: its 1024 samples of
/// priming, which its edit list starts before 0
pub(super) const PRIMING_NANOS: i64 = 21_333_333;

/// An MP4 file of a profile 8.1 video with HDR10+ in its frames, served for
/// every feature but the bake, beside an AAC track. The reader starts them
/// at `video_start` and at `audio_start` nanoseconds. The AAC has no
/// track_ID, so the muxer does not take it, and a job that keeps it is
/// mkvmerge's: the carry runs as a step of its own there
fn p81_beside_audio(video_start: i64, audio_start: i64) -> MediaInfo {
    let p81 = DvProfile::P8 { compat_id: 1 };
    let tracks = vec![wide_pq_dolby_vision(0, p81, 8, None), audio(1)];
    let mut probe = kept_by_mkvmerge(&mp4_of(tracks, &[video_start, audio_start]));
    let video = video_mut(&mut probe);
    video.pix_fmt = Some("yuv420p10le".to_owned());
    video.bitstream = Some(BitstreamInfo {
        dv_rpu: true,
        hdr10plus: true,
        hdr10plus_version: Some(1),
        ..BitstreamInfo::default()
    });

    probe
}

/// `probe` with the reader's answer for the carry of its video `carry`
fn with_carry(mut probe: MediaInfo, carry: Mp4Answer) -> MediaInfo {
    video_mut(&mut probe).common.mp4.as_mut().unwrap().carry = carry;
    probe
}

/// The video's encode with x265, and nothing else asked of it
fn encoded() -> VideoIntents {
    VideoIntents {
        encode: Some(x265_encode()),
        ..VideoIntents::default()
    }
}

/// What `pick` makes of each step of the job of `spec` on `probe`, in the
/// order the steps run
pub(super) fn picked_steps<T>(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    pick: impl Fn(&Step) -> Option<T>,
) -> Vec<T> {
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec));
    let order = graph.order().unwrap();

    order
        .iter()
        .filter_map(|&node| pick(&graph[node].step))
        .collect()
}

/// The carries of the job of `spec` on `probe`
pub(super) fn carries(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<Carry> {
    picked_steps(spec, probe, |step| match step {
        Step::Carry(carry) => Some((**carry).clone()),
        _ => None,
    })
}

/// The warnings of `spec` on `probe` that a track loses its dynamic
/// metadata
pub(super) fn losses(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<Warning> {
    let found = warnings(spec, &plan_context(probe)).into_iter();

    (found.filter(|w| matches!(w, Warning::DynamicMetadataLost { .. }))).collect()
}

/// The Dolby Vision lines of the CHANGES list of `spec` on `probe`
fn dolby_vision_changes(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    let found = changes(spec, &plan_context(probe)).into_iter();
    let dolby_vision = found.filter(|change| {
        matches!(
            change,
            Change::Transform {
                change: TransformChange::DolbyVision { .. },
                ..
            }
        )
    });

    dolby_vision.map(|change| change.to_string()).collect()
}

/// The encode of a Dolby Vision MP4 that the reader serves for the carry
/// carries its RPUs and its HDR10+, as an encode out of Matroska does. The
/// carry reads the track at the job's move, and pairs its frames with the
/// encode's by the move and ffprobe's start of the file. The plan warns of
/// no loss, and the CHANGES list shows no removal
#[test]
fn an_mp4_video_encode_carries_its_rpus_and_its_hdr10plus() {
    // the AAC's priming starts it first
    let primed = p81_beside_audio(0, -PRIMING_NANOS);
    let spec = converting(&primed, encoded());
    assert_eq!(spec.validate(&plan_context(&primed)), Ok(()));
    let [carry] = &carries(&spec, &primed)[..] else {
        panic!("one carry");
    };
    assert_eq!((carry.source.to_str(), carry.track), (Some("in.mp4"), 1));
    let clock = Mp4SourceClock {
        moved_nanos: PRIMING_NANOS,
        ffprobe_start_micros: 0,
    };
    assert_eq!(carry.mp4, Some(clock));
    // the encode's offset is the move in whole microseconds
    assert_eq!(carry.file_start, 21_333_000);
    // the RPUs and the HDR10+ are carried as they are
    assert_eq!((&carry.dolby_vision, &carry.hdr10plus), (&None, &None));
    assert_eq!(carry.output_format, StreamFormat::Raw);
    let times = carry.timestamps.clone().expect("a times file for mkvmerge");
    let args = remux_args(&spec, &primed);
    assert_eq!(
        values(&args, "--timestamps"),
        [format!("0:{}", times.display())]
    );
    assert_eq!(losses(&spec, &primed), []);
    assert_eq!(dolby_vision_changes(&spec, &primed), Vec::<String>::new());
}

/// B-frames without an edit list start the video after 0, and ffprobe
/// starts the file there. The video alone is the mux's, which feeds it to
/// its encode as the reader reads it, and carries its metadata in the same
/// step. No carry of its own reads a scratch file, and no clock pairs
/// ffmpeg's frames with the reader's
#[test]
fn an_mp4_video_of_b_frames_without_an_edit_list_is_carried_by_the_mux() {
    let mut b_frames = p81_beside_audio(83_416_666, 0);
    b_frames.tracks.truncate(1);
    b_frames.container.start_secs = Some(0.083417);
    let spec = converting(&b_frames, encoded());
    assert_eq!(spec.validate(&plan_context(&b_frames)), Ok(()));
    assert_eq!(carries(&spec, &b_frames), []);
    let carried = picked_steps(&spec, &b_frames, |step| match step {
        Step::Mux(mux) => Some(mux.encodings().filter(|e| e.carry.is_some()).count()),
        _ => None,
    });
    assert_eq!(carried, [1]);
}

/// An AV1 encode of a Dolby Vision MP4 writes the RPUs as profile 10.1
#[test]
fn an_av1_encode_of_an_mp4_video_carries_its_rpus_as_profile_10_1() {
    let primed = p81_beside_audio(0, -PRIMING_NANOS);
    let av1 = VideoIntents {
        encode: Some(svt_av1_encode()),
        ..VideoIntents::default()
    };
    let spec = converting(&primed, av1);
    let [carry] = &carries(&spec, &primed)[..] else {
        panic!("one carry");
    };
    assert_eq!(carry.output_format, StreamFormat::Matroska);
    assert_eq!(
        dolby_vision_changes(&spec, &primed),
        ["video #0 Dolby Vision: P8.1 → P10.1"]
    );
}

/// A track with no edit list and composition offsets below 0 starts before
/// 0. A job that keeps it moves it to 0. A job that extracts its encode
/// alone moves it by its other kept tracks, and the carry moves it on to 0.
///
/// The encode of such a track has a scratch file of its own, at an offset
/// that starts it at 0. ffmpeg's Matroska muxer would otherwise move the
/// kept audio's encode in the file they share
#[test]
fn an_mp4_video_the_move_leaves_before_0_is_carried_from_0() {
    let early = p81_beside_audio(-83_416_666, 0);
    let spec = converting(&early, encoded());
    let [kept] = &carries(&spec, &early)[..] else {
        panic!("one carry");
    };
    assert_eq!(kept.mp4.map(|clock| clock.moved_nanos), Some(83_416_666));

    let mut extracted = converting(&early, encoded());
    extracted.transforms.push(flac_audio());
    extracted.select_tracks(&[AUDIO]).unwrap();
    extracted.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
    let context = plan_context(&early);
    assert_eq!(extracted.validate(&context), Ok(()));
    let [alone] = &carries(&extracted, &early)[..] else {
        panic!("one carry");
    };
    assert_eq!(alone.mp4.map(|clock| clock.moved_nanos), Some(83_416_666));
    // the move in whole microseconds
    assert_eq!(alone.file_start, 83_417_000);

    let graph = compile(&extracted, &context, graph::anchor(&extracted));
    let order = graph.order().unwrap();
    let encode = (order.iter())
        .find(|&&node| matches!(graph[node].step, Step::Encode { .. }))
        .expect("an encode");
    let Step::Encode { tracks, args, .. } = &graph[*encode].step else {
        unreachable!("an encode");
    };
    assert_eq!(*tracks, [[AUDIO], [VIDEO]]);
    // the kept audio's encode moves by 0
    let offsets: Vec<String> = (args.windows(2))
        .filter(|pair| pair[0] == "-output_ts_offset")
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect();
    assert_eq!(offsets, ["0.083417"]);
    let (encoded, _) = alone.encoded.as_ref().expect("the encode the carry reads");
    let scratches = &graph[*encode].writes;
    assert_eq!(scratches.len(), 2, "{scratches:?}");
    assert_eq!(&scratches[1], encoded);
}

/// The AV1 encode of a video that the carry reads, extracted alone, starts
/// at 0 in its IVF file. The video starts ahead of the kept audio, so the
/// file starts it later than beside the output. ffprobe starts the video
/// where the reader does, and so does ffmpeg's encode
#[test]
fn an_extracted_encode_the_carry_reads_is_warned_of_its_delay() {
    let mut early = p81_beside_audio(-383_333_333, -85_333_333);
    video_mut(&mut early).common.start_secs = Some(-0.383333);
    let av1 = VideoIntents {
        encode: Some(svt_av1_encode()),
        ..VideoIntents::default()
    };
    let mut spec = converting(&early, av1);
    spec.select_tracks(&[AUDIO]).unwrap();
    spec.extracts = vec![Extraction::track(VIDEO, "out.ivf")];
    assert_eq!(carries(&spec, &early).len(), 1);

    let delayed: Vec<Warning> = (warnings(&spec, &plan_context(&early)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4ExtractionDelayed { .. }))
        .collect();
    let video_delayed = Warning::Mp4ExtractionDelayed {
        track: VIDEO,
        kind: TrackKind::Video,
        millis: 298,
    };
    assert_eq!(delayed, [video_delayed]);
}

/// In a job mkvmerge keeps, ffmpeg's encode reads an MP4 file itself. Where
/// the edit list of a Dolby Vision video would not keep the reader's times
/// in that read, the encode leaves the metadata behind, and the warning
/// names the reader's refusal. A Dolby Vision intent beside
/// the encode is refused with the reader's reason
#[test]
fn an_mp4_video_encode_the_reader_does_not_serve_for_the_carry_drops_its_metadata() {
    let refusals = [
        CarryEditRefusal::EmptyEdit,
        CarryEditRefusal::MovedStart,
        CarryEditRefusal::TrimmedEnd,
    ];
    for refusal in refusals.map(Mp4Refusal::CarryEdit) {
        let probe = with_carry(p81_beside_audio(0, 0), Mp4Answer::Refused(refusal));
        let spec = converting(&probe, encoded());
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()), "{refusal}");
        assert_eq!(carries(&spec, &probe), [], "{refusal}");
        let lost = Warning::DynamicMetadataLost {
            track: VIDEO,
            lost: DynamicMetadata {
                dolby_vision: true,
                enhancement_layer: false,
                hdr10plus: true,
            },
            cause: MetadataLossCause::Mp4CarryRefused(refusal),
        };
        assert_eq!(losses(&spec, &probe), [lost], "{refusal}");
        assert_eq!(
            dolby_vision_changes(&spec, &probe),
            ["video #0 Dolby Vision: P8.1 → none"],
            "{refusal}"
        );

        // the removal of what the encode leaves out runs as the job without
        // it. The loss it asks for is not warned of
        let plain = render(&compile(&spec, &plan_context(&probe), graph::anchor(&spec)));
        let removing = |dolby_vision: Option<DvTarget>, hdr10plus| {
            let target = |target| DolbyVision {
                target,
                ..DolbyVision::default()
            };
            let set = VideoIntents {
                dolby_vision: dolby_vision.map(target),
                hdr10plus,
                ..encoded()
            };
            converting(&probe, set)
        };
        let both = removing(Some(DvTarget::Removed), Some(Hdr10Plus::Drop));
        let context = plan_context(&probe);
        assert_eq!(both.validate(&context), Ok(()), "{refusal}");
        let planned = render(&compile(&both, &context, graph::anchor(&both)));
        assert_eq!(planned, plain, "{refusal}");
        assert_eq!(losses(&both, &probe), [], "{refusal}");
        assert_eq!(
            dolby_vision_changes(&both, &probe),
            ["video #0 Dolby Vision: P8.1 → none"],
            "{refusal}"
        );
        let rpus_alone = removing(Some(DvTarget::Removed), None);
        assert_eq!(rpus_alone.validate(&context), Ok(()), "{refusal}");
        let hdr10plus_lost = Warning::DynamicMetadataLost {
            track: VIDEO,
            lost: DynamicMetadata {
                dolby_vision: false,
                enhancement_layer: false,
                hdr10plus: true,
            },
            cause: MetadataLossCause::Mp4CarryRefused(refusal),
        };
        assert_eq!(losses(&rpus_alone, &probe), [hdr10plus_lost], "{refusal}");
        let hdr10plus_alone = removing(None, Some(Hdr10Plus::Drop));
        assert_eq!(hdr10plus_alone.validate(&context), Ok(()), "{refusal}");

        // any other change of the metadata is refused
        let refused = SpecError::TransformMp4CarryRefused {
            track: VIDEO,
            refusal,
        };
        let converted = removing(Some(DvTarget::Profile81), None);
        assert_eq!(
            converted.validate(&context),
            Err(vec![refused.clone()]),
            "{refusal}"
        );
        let file = removing(None, Some(Hdr10Plus::File("in.json".into())));
        let checked = file.validate(&context).unwrap_err();
        assert!(checked.contains(&refused), "{refusal}: {checked:?}");
    }
}

/// ffmpeg's encode reads every frame of an MP4 track that the reader serves
/// for the carry. Its progress counts them. It leaves out the frames
/// outside other edit lists, so a track the reader does not serve counts
/// none. The jobs are mkvmerge's, whose encodes ffmpeg reads the file for
#[test]
fn the_encode_of_an_mp4_track_counts_its_frames_where_the_carry_takes_its_edits() {
    let counted = |probe: &MediaInfo| {
        let spec = converting(probe, encoded());
        let found = picked_steps(&spec, probe, |step| match step {
            Step::Encode { counted, .. } => Some(*counted),
            _ => None,
        });
        found.into_iter().next().expect("an encode")
    };
    // a PQ picture without dynamic metadata has nothing to carry
    let mut probe = kept_by_mkvmerge(&mp4_of(vec![hdr10(0), audio(1)], &[0, 0]));
    video_mut(&mut probe).common.frames = Some(72);
    assert_eq!(counted(&probe), Some((VIDEO, 72)));

    let refusal = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);
    let cut = with_carry(probe, Mp4Answer::Refused(refusal));
    assert_eq!(counted(&cut), None);
}

/// The measure of an MP4 encode reads the picture ffmpeg encodes. ffmpeg's
/// encode takes the container's crop of an MP4 off, and the feed holds
/// none, so the measure takes it off first. The job is mkvmerge's, whose
/// encode ffmpeg reads the file for
#[test]
fn the_measure_of_an_mp4_encode_takes_the_containers_crop_off() {
    let mut probe = measurable_mp4();
    // without a track_ID the video is not the muxer's
    probe.tracks[0].common_mut().unwrap().number = None;
    video_mut(&mut probe).cropping = Some(ContainerCrop {
        left: 0,
        right: 0,
        top: 140,
        bottom: 140,
    });
    let set = VideoIntents {
        encode: Some(x265_encode()),
        ..measured()
    };
    let spec = converting(&probe, set);
    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
    let measurements: Vec<Measurement> = picked_steps(&spec, &probe, |step| match step {
        Step::MeasureHdr10Plus(measurement) => Some((**measurement).clone()),
        _ => None,
    });
    let [measurement] = &measurements[..] else {
        panic!("one measurement");
    };
    assert_eq!(
        measurement.filters.first().map(String::as_str),
        Some("crop=w=iw-0-0:h=ih-140-140:x=0:y=140")
    );
    assert_eq!(measurement.format, StreamFormat::Mp4);
}

/// A kept track the reader does not time leaves the job's move to
/// ffprobe's starts. The carry still pairs by the reader's clock of the
/// video, so the encode is carried
#[test]
fn an_mp4_video_beside_an_untimed_track_is_carried() {
    let mut probe = p81_beside_audio(0, -PRIMING_NANOS);
    let audio = probe.tracks[1].common_mut().unwrap();
    audio.mp4.as_mut().unwrap().timed = false;
    let spec = converting(&probe, encoded());
    let [carry] = &carries(&spec, &probe)[..] else {
        panic!("one carry");
    };
    // ffprobe starts both tracks at 0
    assert_eq!(carry.mp4.map(|clock| clock.moved_nanos), Some(0));
    assert_eq!(losses(&spec, &probe), []);
    let kind = |w: &Warning| {
        matches!(
            w,
            Warning::Mp4TrackPlacedByFfprobe {
                kind: TrackKind::Video,
                ..
            }
        )
    };
    assert!(!warnings(&spec, &plan_context(&probe)).iter().any(kind));
}
