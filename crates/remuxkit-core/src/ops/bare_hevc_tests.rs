//! Which jobs of a bare HEVC stream go to remuxkit's framer and muxer, and
//! which are refused: held against docs/design/native-muxer.md, "Bare
//! HEVC", and the step's scope. The muxer takes a stream that the job
//! keeps as it is, or with a sync alone, in a new Matroska file. A stream
//! gets the Dolby Vision record mkvmerge makes of RPUs of each profile the
//! framer writes

use std::path::Path;

use muxkit::TrackFlag as EntryFlag;

use super::graph::anchor;
use super::mux::{muxes, not_for_the_muxer};
use super::{FileRefusal, NotForTheMuxer, Step, compile};
use crate::mux::{BareHevc, Mux, Source};
use crate::plan::PlanContext;
use crate::probe::{DvProfile, MediaInfo, Rational, Track, TrackHeader, TrackKind};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget, Intents, RemuxSpec, TrackFlag,
    TrackRef, TrackSelection, TrackSync, TrackTransform, VideoIntents,
};
use crate::testing::{audio, info, matroska_info, plan_context, video, wide_pq_dolby_vision};

/// A bare HEVC stream as ffprobe names it, of `track`, whose codec is HEVC
fn bare(mut track: Track) -> MediaInfo {
    if let Track::Video(video) = &mut track {
        video.common.codec = "hevc".to_owned();
    }
    let mut stream = info(vec![track]);
    stream.container.format = Some("hevc".to_owned());

    stream
}

/// `track` with the frame of 41,708,333 ns that the probe reads of a bare
/// stream's first SPS
fn timed(mut track: Track) -> Track {
    if let Track::Video(video) = &mut track {
        video.header = Some(TrackHeader {
            default_duration: Some(41_708_333),
            ..TrackHeader::default()
        });
    }

    track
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

/// A sync of `shift_ms` of `track`, a track of sound
fn synced(track: TrackRef, shift_ms: i64) -> TrackTransform {
    let sync = TrackSync {
        shift_ms,
        stretch: None,
    };

    TrackTransform {
        track,
        intents: Intents::of(TrackKind::Audio).with_sync(Some(sync)),
    }
}

/// The stream that the plan of `mux` reads from source `source`, a bare
/// HEVC stream
fn bare_stream(mux: &Mux, source: usize) -> &BareHevc {
    match &mux.sources[source] {
        Source::BareHevc(stream) => stream,
        other => panic!("{other:?}"),
    }
}

/// A new Matroska file of the stream kept as it is is one step: the mux.
/// The framer reads the stream, whose track it numbers 0
#[test]
fn a_bare_hevc_stream_kept_as_it_is_is_read_by_remuxkits_framer() {
    let stream = bare(timed(video(0)));
    let spec = RemuxSpec::keeping_all(&stream, "in.hevc", "out.mkv");

    let (steps, mux) = planned_steps(&spec, std::slice::from_ref(&stream));

    assert_eq!(steps, 1);
    let mux = mux.expect("the muxer writes the output");
    assert_eq!(mux.sources.len(), 1);
    assert_eq!(bare_stream(&mux, 0).path, Path::new("in.hevc"));
    assert_eq!(mux.tracks[0].number, 0);
    assert!(mux.tracks[0].drawn());
}

/// The entry the framer makes states no flag, and a bare stream says of
/// its track that it is no default one either. mkvmerge writes the track as
/// a default track
#[test]
fn a_bare_streams_track_is_a_default_track_unless_the_spec_says_otherwise() {
    let stream = bare(video(0));
    let mut spec = RemuxSpec::keeping_all(&stream, "in.hevc", "out.mkv");
    let mux = planned(&spec, std::slice::from_ref(&stream));
    assert!(mux.tracks[0].entry.flags.is_empty());

    *spec.tracks[0].flag_mut(TrackFlag::Default) = Some(false);
    let mux = planned(&spec, std::slice::from_ref(&stream));
    let flags: Vec<_> = mux.tracks[0].entry.flags.iter().collect();
    assert_eq!(flags, [(&EntryFlag::Default, &false)]);
}

/// The records of the plan of the bare stream of `track`, by profile, each
/// as its BlockAddIDType and its first five bytes
fn records(track: Track) -> Vec<(u8, (u64, Vec<u8>))> {
    let stream = bare(track);
    let spec = RemuxSpec::keeping_all(&stream, "in.hevc", "out.mkv");
    let mux = planned(&spec, std::slice::from_ref(&stream));
    let records = &bare_stream(&mux, 0).dolby_vision_records;

    (records.iter())
        .map(|(profile, mapping)| {
            let head = mapping.extra_data[..5].to_vec();
            (*profile, (mapping.id_type, head))
        })
        .collect()
}

/// The stream gets the record mkvmerge makes of RPUs of profile 5, 7 and 8,
/// whatever profile its first RPU says: dvvC for 8 and dvcC up to 7. The
/// framer takes the one of the profile of the first RPU it reads. A
/// record's level counts the frames at the duration of the first SPS, and
/// at 40 ms where the SPS states none, as the framer times them, whatever
/// rate ffprobe names.
///
/// 1920 × 1080 at 23 whole frames a second is 47,692,800 pixels a second,
/// level 3. At 25 it is 51,840,000, level 4. A record of profile 8 at level
/// 3 with its RPU, its base layer and the compatibility id 1 of PQ is
/// 0b0001000_000011_101 and 1 in its high bits: 0x10, 0x1D, 0x10
#[test]
fn a_stream_gets_the_record_of_each_profile_the_framer_writes() {
    let dvvc = u64::from(u32::from_be_bytes(*b"dvvC"));
    let dvcc = u64::from(u32::from_be_bytes(*b"dvcC"));
    let p8 = || wide_pq_dolby_vision(0, DvProfile::Other(8), 8, None);
    // profile 5, level 3, compatibility id 0. Profile 7 with its
    // enhancement layer, compatibility id 6
    let at_level_3 = [
        (5, (dvcc, vec![1, 0, 0x0A, 0x1D, 0x00])),
        (7, (dvcc, vec![1, 0, 0x0E, 0x1F, 0x60])),
        (8, (dvvc, vec![1, 0, 0x10, 0x1D, 0x10])),
    ];

    assert_eq!(records(timed(p8())), at_level_3);
    let p5 = wide_pq_dolby_vision(0, DvProfile::P5, 5, None);
    assert_eq!(records(timed(p5)), at_level_3);
    let mut without_rpu = timed(p8());
    if let Track::Video(video) = &mut without_rpu {
        video.rpu = None;
    }
    assert_eq!(records(without_rpu), at_level_3);

    let mut untimed = p8();
    if let Track::Video(video) = &mut untimed {
        video.frame_rate = Some(Rational {
            num: 1_200_000,
            den: 1,
        });
    }
    assert_eq!(records(untimed)[2].1, (dvvc, vec![1, 0, 0x10, 0x25, 0x10]));
}

/// The mux that converts the stream writes the record of the conversion,
/// and counts its level as the kept stream's record counts it: at the
/// duration of the first SPS, and at 40 ms where the SPS states none,
/// whatever rate ffprobe names. 1920 × 1080 at 25 frames a second is level
/// 4, and at 23 it is level 3
#[test]
fn a_converted_streams_record_counts_its_level_as_the_kept_streams_does() {
    let dvvc = u64::from(u32::from_be_bytes(*b"dvvC"));
    let record_of_the_conversion = |track: Track| {
        let stream = bare(track);
        let mut spec = RemuxSpec::keeping_all(&stream, "in.hevc", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        let mux = planned(&spec, std::slice::from_ref(&stream));
        let conversion = mux.tracks[0].conversion.as_ref();
        let added = &conversion.expect("the mux converts the track").mappings.add;

        (added.iter())
            .map(|mapping| (mapping.id_type, mapping.extra_data[..5].to_vec()))
            .collect::<Vec<_>>()
    };

    let mut untimed = wide_pq_dolby_vision(0, DvProfile::Other(8), 8, None);
    if let Track::Video(video) = &mut untimed {
        video.frame_rate = Some(Rational {
            num: 1_200_000,
            den: 1,
        });
    }
    assert_eq!(
        record_of_the_conversion(untimed),
        [(dvvc, vec![1, 0, 0x10, 0x25, 0x10])]
    );

    let at_the_sps_duration = timed(wide_pq_dolby_vision(0, DvProfile::Other(8), 8, None));
    assert_eq!(
        record_of_the_conversion(at_the_sps_duration),
        [(dvvc, vec![1, 0, 0x10, 0x1D, 0x10])]
    );
}

/// A stream whose first RPU names a profile of which the framer writes no
/// record is refused by that profile, converted or not (question 41 of the
/// plan). A file of another codec is a file that no reader takes. The mux
/// converts the stream's Dolby Vision as it writes it
#[test]
fn a_stream_of_another_profile_is_refused() {
    let taken = |stream: &MediaInfo, transforms: Vec<TrackTransform>| {
        let mut spec = RemuxSpec::keeping_all(stream, "in.hevc", "out.mkv");
        spec.transforms = transforms;
        muxes(&spec, std::slice::from_ref(stream))
    };
    let p8 = bare(timed(wide_pq_dolby_vision(0, DvProfile::Other(8), 8, None)));
    assert!(taken(&p8, Vec::new()));

    let p4 = bare(wide_pq_dolby_vision(0, DvProfile::Other(4), 4, None));
    let of_profile_4 = |transforms: Vec<TrackTransform>| {
        let mut spec = RemuxSpec::keeping_all(&p4, "in.hevc", "out.mkv");
        spec.transforms = transforms;
        not_for_the_muxer(&spec, std::slice::from_ref(&p4))
    };
    let profile_4 = Some(NotForTheMuxer::File {
        path: "in.hevc".into(),
        refusal: FileRefusal::BareHevcDolbyVision { profile: 4 },
    });
    assert_eq!(of_profile_4(Vec::new()), profile_4);
    let to_81 = TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: None,
        }),
    };
    assert!(taken(&p8, vec![to_81.clone()]));
    assert_eq!(of_profile_4(vec![to_81]), profile_4);

    let mut h264 = bare(video(0));
    if let Track::Video(video) = &mut h264.tracks[0] {
        video.common.codec = "h264".to_owned();
    }
    let spec = RemuxSpec::keeping_all(&h264, "in.hevc", "out.mkv");
    assert!(matches!(
        not_for_the_muxer(&spec, std::slice::from_ref(&h264)),
        Some(NotForTheMuxer::File {
            refusal: FileRefusal::NoReader { .. },
            ..
        })
    ));
}

/// A bare stream beside a Matroska input is an extra the framer reads. A
/// picture takes no sync. A sync of the input's sound leaves the job to the
/// muxer, which makes it
#[test]
fn a_bare_stream_beside_a_matroska_input_whose_sound_is_synced_goes_to_the_muxer() {
    let film = matroska_info(vec![audio(0)]);
    let stream = bare(timed(video(0)));
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("video.hevc".into());
    let track = TrackSelection::keeping_from(1, &stream.tracks[0]).unwrap();
    spec.tracks.insert(0, track);
    spec.transforms.push(synced(TrackRef::input(0), -250));

    let mux = planned(&spec, &[film, stream]);

    assert_eq!(bare_stream(&mux, 1).path, Path::new("video.hevc"));
    let (of_stream, of_film) = (&mux.tracks[0], &mux.tracks[1]);
    assert_eq!(
        (of_stream.source, of_stream.number, of_stream.sync),
        (1, 0, None)
    );
    assert_eq!(
        of_film.sync,
        Some(TrackSync {
            shift_ms: -250,
            stretch: None,
        })
    );
}

/// A bare stream as the input, with an audio track of a Matroska file
/// beside it, goes to the muxer whole. So does an encode of the audio, which
/// the mux feeds from the Matroska file
#[test]
fn a_bare_stream_with_an_extras_audio_goes_to_the_muxer_encoded_or_not() {
    let stream = bare(timed(video(0)));
    let dub = matroska_info(vec![audio(0)]);
    let mut spec = RemuxSpec::keeping_all(&stream, "in.hevc", "out.mkv");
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
