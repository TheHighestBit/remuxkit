use std::path::Path;

use super::mp4_pass_tests::{VIDEO, converting, measurable_mp4, measured, mp4_of, video_mut};
use super::{Step, compile, graph};
use crate::changes::{Change, TransformChange, changes};
use crate::dovi::{Carry, StreamFormat};
use crate::mp4::CarryEditRefusal;
use crate::probe::{
    BitstreamInfo, ContainerCrop, DvProfile, MediaInfo, Mp4Answer, Mp4Refusal, TrackKind,
};
use crate::spec::{Destination, Extraction, RemuxSpec, TrackRef, VideoIntents};
use crate::testing::{
    audio, hdr10, plan_context, svt_av1_encode, wide_pq_dolby_vision, x265_encode,
};
use crate::warnings::{Warning, warnings};

pub(super) const AUDIO: TrackRef = TrackRef::input(1);

/// The move of a file whose AAC is primed at 48 kHz: its 1024 samples of
/// priming, which its edit list starts before 0
pub(super) const PRIMING_NANOS: i64 = 21_333_333;

/// An MP4 file of a profile 8.1 video with HDR10+ in its frames, served for
/// every feature but the bake, beside an AAC track. The reader starts them
/// at `video_start` and at `audio_start` nanoseconds
fn p81_beside_audio(video_start: i64, audio_start: i64) -> MediaInfo {
    let p81 = DvProfile::P8 { compat_id: 1 };
    let tracks = vec![wide_pq_dolby_vision(0, p81, 8, None), audio(1)];
    let mut probe = mp4_of(tracks, &[video_start, audio_start]);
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
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec)).unwrap();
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

/// The carries of the encodes that the mux of `spec` on `probe` runs
fn mux_carries(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<Carry> {
    let carried = picked_steps(spec, probe, |step| match step {
        Step::Mux(mux) => Some(mux.encodings().filter_map(|e| e.carry.clone()).collect()),
        _ => None,
    });
    let carried: Vec<Vec<Carry>> = carried;

    carried.into_iter().flatten().collect()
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
    let [carry] = &mux_carries(&spec, &primed)[..] else {
        panic!("one carry");
    };
    assert_eq!(carry.output_format, StreamFormat::Matroska);
    assert_eq!(
        dolby_vision_changes(&spec, &primed),
        ["video #0 Dolby Vision: P8.1 → P10.1"]
    );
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

/// ffmpeg's encode reads every frame of an MP4 track that the reader serves
/// for the carry. Its progress counts them. It leaves out the frames
/// outside other edit lists, so a track the reader does not serve counts
/// none. The jobs extract the encode alone, whose encode ffmpeg reads the
/// file for
#[test]
fn the_encode_of_an_mp4_track_counts_its_frames_where_the_carry_takes_its_edits() {
    let counted = |probe: &MediaInfo| {
        let mut spec = converting(probe, encoded());
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
        let found = picked_steps(&spec, probe, |step| match step {
            Step::Encode { counted, .. } => Some(*counted),
            _ => None,
        });
        found.into_iter().next().expect("an encode")
    };
    // a PQ picture without dynamic metadata has nothing to carry
    let mut probe = mp4_of(vec![hdr10(0), audio(1)], &[0, 0]);
    video_mut(&mut probe).common.frames = Some(72);
    assert_eq!(counted(&probe), Some((VIDEO, 72)));

    let refusal = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);
    let cut = with_carry(probe, Mp4Answer::Refused(refusal));
    assert_eq!(counted(&cut), None);
}

/// The measure of an MP4 encode that the mux feeds reads the MP4 file
/// itself, as an MP4 file, by the track's track_ID. The mux writes the
/// output. The measure takes the container's crop off the picture first,
/// as ffmpeg's encode of an MP4 file takes it off
#[test]
fn the_measure_of_an_mp4_encode_reads_the_mp4_and_takes_the_containers_crop_off() {
    let mut probe = measurable_mp4();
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
    let steps = picked_steps(&spec, &probe, |step| match step {
        Step::MeasureHdr10Plus(measurement) => Some(Some((**measurement).clone())),
        Step::Mux(_) => Some(None),
        _ => None,
    });
    let [Some(measurement), None] = &steps[..] else {
        panic!("the measurement, then the mux: {steps:?}");
    };
    assert_eq!(
        (measurement.input.as_path(), measurement.format),
        (Path::new("in.mp4"), StreamFormat::Mp4)
    );
    assert_eq!(measurement.track, Some(1));
    assert_eq!(
        measurement.filters.first().map(String::as_str),
        Some("crop=w=iw-0-0:h=ih-140-140:x=0:y=140")
    );
}
