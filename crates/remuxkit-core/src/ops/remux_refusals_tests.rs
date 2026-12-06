//! What keeps a job that writes a new file from remuxkit's muxer, each by
//! its typed reason, and the words of each form of refusal. Validate
//! refuses every such job that the Matroska copy does not write, before it
//! starts

use std::slice::from_ref;

use super::graph::anchor;
use super::mux::not_for_the_muxer;
use super::{
    FileRefusal, NotForTheMuxer, PipedFileRefusal, PipedTrackRefusal, TrackRefusal, compile,
};
use crate::plan::{PlanContext, plan};
use crate::probe::{self, MediaInfo, Track, Unnumbered};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Extraction, Intents, RemuxSpec, SpecError, TrackRef,
    TrackSync, TrackTransform,
};
use crate::testing::{audio, info, matroska_info, plan_context, subtitle, video};

/// What keeps a job that keeps every track of `probe` from the muxer
pub(super) fn refused(probe: &MediaInfo) -> Option<NotForTheMuxer> {
    let spec = RemuxSpec::keeping_all(probe, "in", "out.mkv");

    not_for_the_muxer(&spec, from_ref(probe))
}

/// Why the muxer reads nothing of the file of `probe`, where that keeps a
/// job that keeps every track of it from the muxer
pub(super) fn file_refused(probe: &MediaInfo) -> Option<FileRefusal> {
    match refused(probe)? {
        NotForTheMuxer::File { refusal, .. } => Some(refusal),
        _ => None,
    }
}

/// Why ffmpeg's pipe does not carry the file of `probe`, a file of a kind
/// it carries
pub(super) fn piped_file_refused(probe: &MediaInfo) -> Option<PipedFileRefusal> {
    match file_refused(probe)? {
        FileRefusal::Piped(refusal) => Some(refusal),
        _ => None,
    }
}

/// Why the muxer does not take the first track of `probe` that it refuses,
/// where it reads the file
pub(super) fn track_refused(probe: &MediaInfo) -> Option<TrackRefusal> {
    match refused(probe)? {
        NotForTheMuxer::Track { refusal, .. } => Some(refusal),
        _ => None,
    }
}

/// Why ffmpeg's pipe does not carry the first track of `probe` that it
/// refuses, where it carries the file
pub(super) fn piped_track_refused(probe: &MediaInfo) -> Option<PipedTrackRefusal> {
    match track_refused(probe)? {
        TrackRefusal::Piped(refusal) => Some(refusal),
        _ => None,
    }
}

/// The probe of a file of `format`, of ffprobe's long name `long_name`,
/// whose one track is `track` of `codec`
fn file_of(format: &str, long_name: &str, track: Track, codec: &str) -> MediaInfo {
    let mut track = track;
    track.common_mut().unwrap().codec = codec.to_owned();
    let mut file = info(vec![track]);
    file.container.format = Some(format.to_owned());
    file.container.format_long_name = Some(long_name.to_owned());
    file.container.start_secs = Some(0.0);

    file
}

/// The encode of `track` to FLAC
fn to_flac(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
            sync: None,
        }),
    }
}

/// A Matroska film of a picture and two sounds, each numbered
fn film() -> MediaInfo {
    matroska_info(vec![video(0), audio(1), audio(2)])
}

/// Each form of the refusal names the file or the track once, says what
/// it is in one clause, and says how the job can run where it can
#[test]
fn each_form_of_a_refusal_names_the_file_or_the_track_and_says_what_it_is() {
    let file = SpecError::FileRefused {
        path: "in.rm".into(),
        refusal: FileRefusal::NoReader {
            format: Some("RealMedia".to_owned()),
        },
    };
    assert_eq!(
        file.to_string(),
        "`in.rm` cannot be remuxed: remuxkit does not read its format (RealMedia)"
    );

    let track = SpecError::TrackRefused {
        track: TrackRef::new(1, 1),
        refusal: TrackRefusal::Piped(PipedTrackRefusal::CodecNotCarried {
            codec: "LPCM of a DVD".to_owned(),
            kind: "a program stream",
        }),
    };
    assert_eq!(
        track.to_string(),
        "track A1 cannot be remuxed: it is LPCM of a DVD in a program stream. Leave it out to run the job"
    );

    let encode = SpecError::EncodeRefused {
        track: TrackRef::new(1, 0),
        refusal: TrackRefusal::Piped(PipedTrackRefusal::StartsBeforeZero { millis: -120 }),
    };
    assert_eq!(
        encode.to_string(),
        "track A0 cannot be encoded: it starts before 0, at -0.120 s"
    );
}

/// No reader of remuxkit's takes these kinds of file. Each is refused as a
/// file, by ffprobe's long name of its format [measured: `ffprobe -h
/// demuxer=…`, ffmpeg n8.1]
#[test]
fn a_file_of_a_kind_that_no_reader_takes_is_named_by_its_format() {
    let kinds = [
        ("w64", "Sony Wave64", audio(0), "pcm_s16le"),
        ("rm", "RealMedia", video(0), "rv40"),
        ("vc1", "raw VC-1", video(0), "vc1"),
        ("dirac", "raw Dirac", video(0), "dirac"),
        ("webvtt", "WebVTT subtitle", subtitle(0), "webvtt"),
        ("obu", "AV1 low overhead OBU", video(0), "av1"),
        ("loas", "LOAS AudioSyncStream", audio(0), "aac_latm"),
        ("dtshd", "raw DTS-HD", audio(0), "dts"),
        (
            "asf",
            "ASF (Advanced / Active Streaming Format)",
            video(0),
            "wmv3",
        ),
        ("m4v", "raw MPEG-4 video", video(0), "mpeg4"),
        ("ivf", "On2 IVF", video(0), "h264"),
    ];
    for (format, long_name, track, codec) in kinds {
        let file = file_of(format, long_name, track, codec);
        let refusal = FileRefusal::NoReader {
            format: Some(long_name.to_owned()),
        };
        assert_eq!(file_refused(&file), Some(refusal), "{format}");
    }
}

/// A file is named once, by its first reason, and none of its tracks is
/// named. Leaving the file out runs the job
#[test]
fn a_refused_extra_is_named_once_and_the_job_without_it_runs() {
    let film = film();
    let mut wave64 = file_of("w64", "Sony Wave64", audio(0), "pcm_s16le");
    wave64.tracks.push(audio(1));
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.add_extra("dub.w64".into(), &wave64).unwrap();
    let context = PlanContext {
        sources: vec![film.clone(), wave64],
        ..plan_context(&film)
    };

    let refused = SpecError::FileRefused {
        path: "dub.w64".into(),
        refusal: FileRefusal::NoReader {
            format: Some("Sony Wave64".to_owned()),
        },
    };
    assert_eq!(spec.validate(&context), Err(vec![refused]));

    spec.tracks.retain(|track| track.source == 0);
    assert_eq!(spec.validate(&context), Ok(()));
}

/// A Matroska file whose header does not read to its end gives the probe no
/// track entries. It is refused as a file. The probe's read of a file's
/// entries is held apart from ffprobe's: here none is given
#[test]
fn a_matroska_file_whose_header_does_not_read_is_refused() {
    let metadata = br#"{
        "streams": [{"index": 0, "codec_type": "audio", "codec_name": "ac3"}],
        "format": {"format_name": "matroska,webm", "format_long_name": "Matroska / WebM"}
    }"#;
    let unread = probe::assemble(metadata, &[], None, &[], &[]).unwrap();
    assert!(unread.container.matroska_entries_unread);

    assert_eq!(
        file_refused(&unread),
        Some(FileRefusal::MatroskaEntriesUnread)
    );
}

/// A track of a Matroska file that the probe cannot number is refused, by
/// why: the probe finds no entry of it, its entry states no TrackNumber, an
/// earlier entry has its TrackNumber, or its entry's CodecID names another
/// codec than its frames are of (question 41 of the plan). The job without
/// it runs
#[test]
fn a_matroska_track_the_probe_cannot_number_is_refused_by_why() {
    let film = film();
    for unnumbered in [
        Unnumbered::NoEntry,
        Unnumbered::NoNumber,
        Unnumbered::NumberRepeated { number: 2 },
        Unnumbered::CodecDisagrees {
            codec_id: "A_DTS".to_owned(),
        },
    ] {
        let mut probe = film.clone();
        let common = probe.tracks[2].common_mut().unwrap();
        (common.number, common.unnumbered) = (None, Some(unnumbered.clone()));

        let refusal = TrackRefusal::Unnumbered(unnumbered.clone());
        assert_eq!(track_refused(&probe), Some(refusal), "{unnumbered:?}");
        let mut without = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        without.tracks.pop();
        let context = plan_context(&probe);
        assert_eq!(without.validate(&context), Ok(()), "{unnumbered:?}");
    }
}

/// ffmpeg's parser loses most of the units of a bare TrueHD file with AC-3
/// frames among them [measured]. Such a file is refused
#[test]
fn a_truehd_file_with_ac3_frames_among_its_units_is_refused() {
    let mut truehd = file_of("truehd", "raw TrueHD", audio(0), "truehd");
    assert_eq!(refused(&truehd), None);

    truehd.container.truehd_with_ac3 = true;

    let with_ac3 = PipedFileRefusal::TrueHdWithAc3;
    assert_eq!(piped_file_refused(&truehd), Some(with_ac3));
}

/// The mux runs every encode of a job, or none. A sound encode that the
/// job only extracts, of a track the muxer does not take, is refused beside
/// a kept encode: by the track's reason, as an encode. Without the other
/// encode it would run as a step of its own, on ffmpeg's own read of the
/// file. That read times a transport stream's sound unlike the remux, so
/// the encode is refused by the kind of its file
#[test]
fn an_extracted_encode_of_a_track_the_muxer_does_not_take_is_refused_beside_another() {
    let film = film();
    let mut ts = file_of(
        "mpegts",
        "MPEG-TS (MPEG-2 Transport Stream)",
        audio(0),
        "ac3",
    );
    ts.tracks.push(audio(1));
    ts.tracks[1].common_mut().unwrap().codec = "aac_latm".to_owned();
    let latm = TrackRef::new(1, 1);
    let dir = tempfile::tempdir().unwrap();
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", dir.path().join("out.mkv"));
    spec.extras.push("in.ts".into());
    spec.transforms = vec![to_flac(TrackRef::input(1)), to_flac(latm)];
    spec.extracts = vec![Extraction::track(latm, dir.path().join("latm.flac"))];
    let context = PlanContext {
        sources: vec![film.clone(), ts],
        ..plan_context(&film)
    };

    let refused = SpecError::EncodeRefused {
        track: latm,
        refusal: TrackRefusal::Piped(PipedTrackRefusal::CodecNotCarried {
            codec: "aac_latm".to_owned(),
            kind: "a transport stream",
        }),
    };
    assert_eq!(spec.validate(&context), Err(vec![refused]));

    spec.transforms.remove(0);
    let own_read = SpecError::EncodeContainer {
        track: latm,
        format: "MPEG-TS",
    };
    assert_eq!(spec.validate(&context), Err(vec![own_read]));
}

/// A job is told everything that keeps it from running at once, so that it
/// runs with each named thing left out.
///
/// Here the output keeps a transport stream's track of AAC in LATM, which
/// the muxer does not take. The job extracts the FLAC encode of another
/// such track that the output does not keep. The mux feeds no encode of a
/// track it does not take, and ffmpeg's own read of a transport stream
/// times its sound unlike the remux. So the kept track and the encode are
/// both refused, and the encode stays refused once the kept track is left
/// out
#[test]
fn an_extracted_encode_that_the_mux_does_not_feed_is_refused_beside_a_refused_kept_track() {
    let film = film();
    let mut ts = file_of(
        "mpegts",
        "MPEG-TS (MPEG-2 Transport Stream)",
        audio(0),
        "aac_latm",
    );
    ts.tracks.push(audio(1));
    ts.tracks[1].common_mut().unwrap().codec = "aac_latm".to_owned();
    let (kept, extracted) = (TrackRef::new(1, 0), TrackRef::new(1, 1));
    let dir = tempfile::tempdir().unwrap();
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", dir.path().join("out.mkv"));
    spec.add_extra("in.ts".into(), &ts).unwrap();
    spec.tracks.retain(|track| track.track_ref() != extracted);
    spec.transforms = vec![to_flac(extracted)];
    spec.extracts = vec![Extraction::track(extracted, dir.path().join("latm.flac"))];
    let context = PlanContext {
        sources: vec![film.clone(), ts],
        ..plan_context(&film)
    };

    let not_carried = SpecError::TrackRefused {
        track: kept,
        refusal: TrackRefusal::Piped(PipedTrackRefusal::CodecNotCarried {
            codec: "aac_latm".to_owned(),
            kind: "a transport stream",
        }),
    };
    let own_read = SpecError::EncodeContainer {
        track: extracted,
        format: "MPEG-TS",
    };
    let errors = spec.validate(&context).unwrap_err();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.contains(&not_carried), "{errors:?}");
    assert!(errors.contains(&own_read), "{errors:?}");

    spec.tracks.retain(|track| track.track_ref() != kept);
    assert_eq!(spec.validate(&context), Err(vec![own_read]));
}

/// A kept track that the mux does not write as the spec asks keeps the job
/// from the muxer, and validate refuses the job by its own error alone: a
/// derived track without an encode
#[test]
fn a_track_the_spec_refuses_is_named_by_the_specs_error_alone() {
    let film = film();
    let derived = TrackRef::input(1).nth_derived(1);
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.keep_derived(derived, from_ref(&film)).unwrap();

    let spec_refused = NotForTheMuxer::SpecRefused { track: derived };
    assert_eq!(
        not_for_the_muxer(&spec, from_ref(&film)),
        Some(spec_refused)
    );
    let errors = spec.validate(&plan_context(&film)).unwrap_err();
    assert_eq!(errors, [SpecError::DerivedWithoutEncode { track: derived }]);
}

/// Validate asks what writes a job that writes a new file, and refuses
/// each job that neither remuxkit's muxer nor the copy writes. A job that
/// validate passes compiles into steps: each kind of file and track here,
/// kept, encoded or synced, is written by the muxer or refused
#[test]
fn every_job_that_validate_passes_compiles_into_steps() {
    let mut ac3 = file_of("ac3", "raw AC-3", audio(0), "ac3");
    ac3.tracks[0].common_mut().unwrap().start_secs = Some(0.0);
    let mut early = ac3.clone();
    early.container.start_secs = Some(-0.1);
    let mut unnumbered = film();
    unnumbered.tracks[1].common_mut().unwrap().number = None;
    let probes = [
        film(),
        unnumbered,
        ac3,
        early,
        file_of("w64", "Sony Wave64", audio(0), "pcm_s16le"),
        file_of(
            "mpegts",
            "MPEG-TS (MPEG-2 Transport Stream)",
            audio(0),
            "aac_latm",
        ),
        file_of("h264", "raw H.264 video", video(0), "h264"),
    ];
    let synced = |track: TrackRef| TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            sync: Some(TrackSync {
                shift_ms: 40,
                stretch: None,
            }),
            encode: None,
        }),
    };
    let input = film();
    for extra in &probes {
        for shape in 0..3 {
            let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
            spec.add_extra("extra".into(), extra).unwrap();
            let of_extra = TrackRef::new(1, extra.tracks.len() as u64 - 1);
            match shape {
                1 => spec.transforms.push(to_flac(of_extra)),
                2 if extra.audio(of_extra.id).is_some() => spec.transforms.push(synced(of_extra)),
                _ => {}
            }
            let probes = vec![input.clone(), extra.clone()];
            let context = PlanContext {
                sources: probes.clone(),
                ..plan_context(&input)
            };

            let valid = spec.validate(&context).is_ok();
            let compiled = compile(&spec, &context, anchor(&spec)).is_ok();
            assert!(!valid || compiled, "{shape} {:?}", extra.container.format);
        }
    }
}

/// A job whose new file neither the muxer nor the copy writes compiles into
/// no steps, and its plan lists none. Compile answers with the first thing
/// that keeps the job from the muxer, as validate names it: here an extra
/// of a format that no reader of remuxkit's reads
#[test]
fn a_job_that_no_writer_takes_compiles_into_no_steps() {
    let input = film();
    let w64 = file_of("w64", "Sony Wave64", audio(0), "pcm_s16le");
    let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
    spec.add_extra("extra.w64".into(), &w64).unwrap();
    let context = PlanContext {
        sources: vec![input.clone(), w64],
        ..plan_context(&input)
    };

    let refusal = FileRefusal::NoReader {
        format: Some("Sony Wave64".to_owned()),
    };
    let refused = NotForTheMuxer::File {
        path: "extra.w64".into(),
        refusal: refusal.clone(),
    };
    assert_eq!(compile(&spec, &context, anchor(&spec)).err(), Some(refused));
    assert!(plan(&spec, &context).steps.is_empty());
    let errors = spec.validate(&context).unwrap_err();
    let named = SpecError::FileRefused {
        path: "extra.w64".into(),
        refusal,
    };
    assert_eq!(errors, [named]);
}
