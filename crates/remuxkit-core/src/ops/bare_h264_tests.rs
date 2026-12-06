//! Which jobs of a bare H.264 stream go to remuxkit's framer and muxer, and
//! which are refused: held against docs/design/native-muxer.md, "Bare
//! H.264", and the step's scope. The muxer takes a stream that the job
//! keeps as it is, or with a sync of another track alone, in a new
//! Matroska file, where the probe read the stream's first SPS to count its
//! pictures' order by type 0 or 2 and to code frames alone

use std::path::Path;

use muxkit::TrackFlag as EntryFlag;

use super::graph::anchor;
use super::mux::muxes;
use super::remux_refusals_tests::file_refused;
use super::{BareH264Refusal, FileRefusal, Step, compile};
use crate::mux::{Mux, Source};
use crate::plan::PlanContext;
use crate::probe::{H264FirstSps, MediaInfo, Track, TrackKind};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Intents, RemuxSpec, TrackFlag, TrackRef, TrackSelection,
    TrackSync, TrackTransform,
};
use crate::testing::{audio, info, matroska_info, plan_context, video};

/// The first SPS of a stream that counts its order by type 0 and codes
/// frames alone
const FRAMED: H264FirstSps = H264FirstSps {
    pic_order_cnt_type: 0,
    frames_alone: true,
};

/// A bare H.264 stream as the probe reads it: a track of H.264 in a file
/// that ffprobe names `h264`, whose first SPS says `first_sps`
fn bare(first_sps: Option<H264FirstSps>) -> MediaInfo {
    let mut track = video(0);
    if let Track::Video(video) = &mut track {
        video.common.codec = "h264".to_owned();
    }
    let mut stream = info(vec![track]);
    stream.container.format = Some("h264".to_owned());
    stream.container.h264_first_sps = first_sps;

    stream
}

/// The steps of the plan of `spec` over `probes`, and the mux among them
fn planned_steps(spec: &RemuxSpec, probes: &[MediaInfo]) -> (usize, Option<Mux>) {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let order = graph.order().unwrap();
    let mux = order.iter().find_map(|ix| match &graph[*ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    (order.len(), mux)
}

/// The mux that the plan of `spec` over `probes` has
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Mux {
    let (_, mux) = planned_steps(spec, probes);

    mux.expect("the muxer writes the output")
}

/// Whether the muxer writes the job that keeps every track of `stream`
fn taken(stream: &MediaInfo) -> bool {
    let spec = RemuxSpec::keeping_all(stream, "in.h264", "out.mkv");

    muxes(&spec, std::slice::from_ref(stream))
}

/// A new Matroska file of the stream kept as it is is one step: the mux.
/// The framer reads the stream, whose track it numbers 0
#[test]
fn a_bare_h264_stream_kept_as_it_is_is_read_by_remuxkits_framer() {
    let stream = bare(Some(FRAMED));
    let spec = RemuxSpec::keeping_all(&stream, "in.h264", "out.mkv");

    let (steps, mux) = planned_steps(&spec, std::slice::from_ref(&stream));

    assert_eq!(steps, 1);
    let mux = mux.expect("the muxer writes the output");
    assert_eq!(mux.sources, [Source::BareH264("in.h264".into())]);
    assert_eq!(mux.tracks[0].number, 0);
    assert!(mux.tracks[0].drawn());
}

/// The entry the framer makes states no flag, and a bare stream says of
/// its track that it is no default one either. mkvmerge writes the track as
/// a default track
#[test]
fn a_bare_streams_track_is_a_default_track_unless_the_spec_says_otherwise() {
    let stream = bare(Some(FRAMED));
    let mut spec = RemuxSpec::keeping_all(&stream, "in.h264", "out.mkv");
    let mux = planned(&spec, std::slice::from_ref(&stream));
    assert!(mux.tracks[0].entry.flags.is_empty());

    *spec.tracks[0].flag_mut(TrackFlag::Default) = Some(false);
    let mux = planned(&spec, std::slice::from_ref(&stream));
    let flags: Vec<_> = mux.tracks[0].entry.flags.iter().collect();
    assert_eq!(flags, [(&EntryFlag::Default, &false)]);
}

/// The framer takes a stream whose first SPS counts by type 0 or 2 and
/// codes frames alone. A stream of type 1, one that may hold fields, and
/// one whose head holds no SPS that reads are refused (question 41 of the
/// plan), each by what its SPS says. So is a track of H.264 in a file of a
/// kind that no reader takes
#[test]
fn a_stream_the_framer_does_not_take_is_refused() {
    let of_type = |pic_order_cnt_type| {
        bare(Some(H264FirstSps {
            pic_order_cnt_type,
            ..FRAMED
        }))
    };
    let refused = |refusal| Some(FileRefusal::BareH264(refusal));
    assert!(taken(&of_type(0)));
    assert!(taken(&of_type(2)));
    let type_1 = BareH264Refusal::PictureOrderType { order_type: 1 };
    assert_eq!(file_refused(&of_type(1)), refused(type_1));

    let fields = bare(Some(H264FirstSps {
        frames_alone: false,
        ..FRAMED
    }));
    let fields_allowed = BareH264Refusal::FieldsAllowed;
    assert_eq!(file_refused(&fields), refused(fields_allowed));
    let unread = BareH264Refusal::SpsUnread;
    assert_eq!(file_refused(&bare(None)), refused(unread));
    let mut in_another_file = bare(Some(FRAMED));
    in_another_file.container.format = Some("asf".to_owned());
    assert!(matches!(
        file_refused(&in_another_file),
        Some(FileRefusal::NoReader { .. })
    ));
}

/// A bare stream beside a Matroska input is an extra the framer reads. A
/// picture takes no sync. A sync of the input's sound leaves the job to the
/// muxer, which makes it
#[test]
fn a_bare_stream_beside_a_matroska_input_whose_sound_is_synced_goes_to_the_muxer() {
    let film = matroska_info(vec![audio(0)]);
    let stream = bare(Some(FRAMED));
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("video.h264".into());
    let track = TrackSelection::keeping_from(1, &stream.tracks[0]).unwrap();
    spec.tracks.insert(0, track);
    let sync = TrackSync {
        shift_ms: -250,
        stretch: None,
    };
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::of(TrackKind::Audio).with_sync(Some(sync)),
    });

    let mux = planned(&spec, &[film, stream]);

    assert_eq!(
        mux.sources[1],
        Source::BareH264(Path::new("video.h264").into())
    );
    let (of_stream, of_film) = (&mux.tracks[0], &mux.tracks[1]);
    assert_eq!(
        (of_stream.source, of_stream.number, of_stream.sync),
        (1, 0, None)
    );
    assert_eq!(of_film.sync, Some(sync));
}

/// A bare stream as the input, with an audio track of a Matroska file
/// beside it, goes to the muxer whole. So does an encode of the audio, which
/// the mux feeds from the Matroska file
#[test]
fn a_bare_stream_with_an_extras_audio_goes_to_the_muxer_encoded_or_not() {
    let stream = bare(Some(FRAMED));
    let dub = matroska_info(vec![audio(0)]);
    let mut spec = RemuxSpec::keeping_all(&stream, "in.h264", "out.mkv");
    spec.extras.push("dub.mka".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &dub.tracks[0]).unwrap());
    let probes = [stream, dub];
    assert!(muxes(&spec, &probes));

    spec.transforms.push(TrackTransform {
        track: TrackRef::new(1, 0),
        intents: Intents::Audio(AudioIntents {
            sync: None,
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
        }),
    });
    assert!(muxes(&spec, &probes));
}
