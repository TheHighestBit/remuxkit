//! The plan of a job that keeps an MP4 track of a codec mkvmerge does not
//! write right: MJPEG, which mkvmerge passes through as `V_QUICKTIME`, and
//! QuickTime text, which mkvmerge leaves out. The muxer writes such a job,
//! and the plan, the warnings and verify expect what the muxer writes. A
//! job that keeps mkvmerge for another track's sake keeps mkvmerge's
//! warnings

use super::Step;
use super::extract::{extraction_refusal, mp4_extraction_delay_nanos, nodes};
use super::mux::muxes;
use crate::extract::{SourceContainer, extension};
use crate::probe::{FragmentedTrack, MediaInfo, MkvmergeMislabel, Mp4Answer, UnreadByMkvmerge};
use crate::spec::{Destination, Extraction, RemuxSpec, SpecError, TrackRef, TrackSelection};
use crate::testing::{
    audio, info, matroska_info, mp4_extraction_facts, plan_context, subtitle, video,
};
use crate::warnings::{Warning, warnings};

const MJPEG: TrackRef = TrackRef::input(2);
const TEXT: TrackRef = TrackRef::input(3);

/// The probe of an MP4 file of HEVC, AAC, MJPEG and QuickTime text,
/// numbered by their track_IDs 1 to 4, which the reader serves, each
/// from 0. mkvmerge passes MJPEG through as `V_QUICKTIME`, and leaves
/// QuickTime text out
fn film() -> MediaInfo {
    let mut probe = info(vec![video(0), audio(1), video(2), subtitle(3)]);
    probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let codecs = [
        ("hevc", "V_MPEGH/ISO/HEVC"),
        ("aac", "A_AAC"),
        ("mjpeg", "V_MJPEG"),
        ("mov_text", "S_TEXT/UTF8"),
    ];
    for (track, (codec, codec_id)) in probe.tracks.iter_mut().zip(codecs) {
        let common = track.common_mut().unwrap();
        common.number = Some(u64::from(common.index) + 1);
        common.codec = codec.to_owned();
        common.codec_id = Some(codec_id.to_owned());
        let mut facts = mp4_extraction_facts(Mp4Answer::Served);
        facts.mkvmerge_mislabel = (codec == "mjpeg").then_some(MkvmergeMislabel::QuickTimeVideo);
        facts.unread_by_mkvmerge = (codec == "mov_text").then_some(UnreadByMkvmerge::QuickTimeText);
        common.mp4 = Some(facts);
    }

    probe
}

/// `film` with TrueHD in place of its AAC. mkvmerge passes TrueHD through,
/// and a job that keeps it reads it from a scratch file
fn film_with_truehd() -> MediaInfo {
    let mut probe = film();
    let common = probe.tracks[1].common_mut().unwrap();
    common.codec = "truehd".to_owned();
    common.codec_id = Some("A_TRUEHD".to_owned());
    common.mp4.as_mut().unwrap().mkvmerge_mislabel = Some(MkvmergeMislabel::QuickTimeAudio);

    probe
}

/// Whether `warning` says what mkvmerge does to an MP4 track
fn of_mkvmerge(warning: &Warning) -> Option<TrackRef> {
    match warning {
        Warning::Mp4TrackLeftOut { track, .. } | Warning::Mp4TrackMislabelled { track, .. } => {
            Some(*track)
        }
        _ => None,
    }
}

/// The muxer writes a job of MJPEG and QuickTime text, and no warning says
/// what mkvmerge would do to them. Verify looks for every kept track. A
/// job that keeps mkvmerge for TrueHD's sake warns that mkvmerge passes the
/// MJPEG through and leaves the text out, and verify does not look for the
/// text
#[test]
fn a_job_the_muxer_writes_warns_of_nothing_mkvmerge_would_do() {
    let film = film();
    let spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.mkv");
    assert!(muxes(&spec, std::slice::from_ref(&film)));
    let warned: Vec<TrackRef> = (warnings(&spec, &plan_context(&film)).iter())
        .filter_map(of_mkvmerge)
        .collect();
    assert_eq!(warned, []);
    let mut output = film.clone();
    output.container.format = Some("matroska,webm".to_owned());
    for track in &mut output.tracks {
        track.common_mut().unwrap().mp4 = None;
    }
    let context = plan_context(&film);
    assert_eq!(crate::ops::remux::verify(&spec, &context, &output, &[]), []);
    let mut without_text = output.clone();
    without_text.tracks.pop();
    let found = crate::ops::remux::verify(&spec, &context, &without_text, &[]);
    assert!(found.iter().any(|d| d.field == "track count"), "{found:?}");

    let truehd = film_with_truehd();
    let spec = RemuxSpec::keeping_all(&truehd, "in.mp4", "out.mkv");
    assert!(!muxes(&spec, std::slice::from_ref(&truehd)));
    let mut warned: Vec<TrackRef> = (warnings(&spec, &plan_context(&truehd)).iter())
        .filter_map(of_mkvmerge)
        .collect();
    warned.sort();
    assert_eq!(warned, [MJPEG, TEXT]);
    let found = crate::ops::remux::verify(&spec, &plan_context(&truehd), &without_text, &[]);
    assert!(!found.iter().any(|d| d.field == "track count"), "{found:?}");
}

/// How far the extraction of `spec` from `probe` moves the file's tracks
fn extraction_move(spec: &RemuxSpec, probe: &MediaInfo) -> i64 {
    let found = nodes(spec, std::slice::from_ref(probe), 0, &[], &[]);
    let Some(Step::Extract(extraction)) = found.first().map(|node| &node.step) else {
        panic!("no extraction in process");
    };
    let SourceContainer::Mp4 { moved_nanos } = extraction.container else {
        panic!("{:?}", extraction.container);
    };

    moved_nanos
}

/// The muxer moves a file's kept tracks so that the earliest of them
/// starts at 0, QuickTime text among them. mkvmerge's move passes over the
/// text, which it leaves out. An extraction lines up with the output's
/// tracks, so it takes the move of the job's own writer.
///
/// The text starts at 10 ms and the other tracks at 40 ms. The muxer's
/// move is 10 ms earlier, and mkvmerge's 40 ms
#[test]
fn an_extraction_takes_the_move_of_the_writer_of_the_job() {
    let starts = |probe: &mut MediaInfo| {
        for (track, millis) in probe.tracks.iter_mut().zip([40, 40, 40, 10]) {
            let facts = track.common_mut().unwrap().mp4.as_mut().unwrap();
            facts.start_nanos = Some(millis * 1_000_000);
            facts.first_block_nanos = Some(millis * 1_000_000);
        }
    };
    let mut film = film();
    starts(&mut film);
    let mut spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.mkv");
    spec.extracts = vec![Extraction::track(TrackRef::input(0), "picture.hevc")];
    assert_eq!(extraction_move(&spec, &film), -10_000_000);

    let mut truehd = film_with_truehd();
    starts(&mut truehd);
    assert_eq!(extraction_move(&spec, &truehd), -40_000_000);
}

/// A job that writes no new file takes the move of the same job with a
/// new file of its kept tracks. So a track it extracts lies where a remux
/// of the file puts the track. The CLI's `extract` keeps every track of
/// its file, and so does the GUI's extraction without an output.
///
/// The text starts at 10 ms and the other tracks at 40 ms. The muxer would
/// write the file of the film's tracks, and moves them 10 ms earlier.
/// mkvmerge would write the file beside TrueHD, and moves them 40 ms
/// earlier
#[test]
fn an_extraction_without_an_output_takes_the_move_of_a_new_file_of_its_tracks() {
    let starts = |probe: &mut MediaInfo| {
        for (track, millis) in probe.tracks.iter_mut().zip([40, 40, 40, 10]) {
            let facts = track.common_mut().unwrap().mp4.as_mut().unwrap();
            facts.start_nanos = Some(millis * 1_000_000);
            facts.first_block_nanos = Some(millis * 1_000_000);
        }
    };
    let (mut film, mut truehd) = (film(), film_with_truehd());
    starts(&mut film);
    starts(&mut truehd);
    for (probe, moved) in [(film, -10_000_000), (truehd, -40_000_000)] {
        let mut alone = RemuxSpec::keeping_all_to(&probe, "in.mp4", Destination::Untouched);
        alone.extracts = vec![Extraction::track(TEXT, "text.srt")];
        let beside = RemuxSpec {
            destination: Destination::new_file("out.mkv"),
            ..alone.clone()
        };

        assert_eq!(extraction_move(&alone, &probe), moved);
        assert_eq!(extraction_move(&beside, &probe), moved);
    }
}

/// An extraction of a track of an MP4 file the output keeps no track of
/// takes mkvmerge's move of all the file's tracks, as any job that keeps
/// none of a file's tracks takes it (`mkvmerge_move_nanos`). The muxer
/// writes the output, which holds an extra's track alone.
///
/// The text starts at 10 ms and the other tracks at 40 ms. mkvmerge's move
/// passes over the text, and moves the file's tracks 40 ms earlier
#[test]
fn an_extraction_of_a_file_the_output_keeps_nothing_of_takes_the_move_of_all_its_tracks() {
    let mut film = film();
    for (track, millis) in film.tracks.iter_mut().zip([40, 40, 40, 10]) {
        let facts = track.common_mut().unwrap().mp4.as_mut().unwrap();
        facts.start_nanos = Some(millis * 1_000_000);
        facts.first_block_nanos = Some(millis * 1_000_000);
    }
    let dub = matroska_info(vec![audio(0)]);
    let mut spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.mkv");
    spec.extras.push("dub.mka".into());
    spec.tracks = vec![TrackSelection::keeping_from(1, &dub.tracks[0]).unwrap()];
    spec.extracts = vec![Extraction::track(TrackRef::input(0), "picture.hevc")];
    let probes = [film, dub];
    assert!(muxes(&spec, &probes));

    let found = nodes(&spec, &probes, 0, &[], &[]);
    let Some(Step::Extract(extraction)) = found.first().map(|node| &node.step) else {
        panic!("no extraction in process");
    };
    let moved = match extraction.container {
        SourceContainer::Mp4 { moved_nanos } => moved_nanos,
        other => panic!("{other:?}"),
    };
    assert_eq!(moved, -40_000_000);
}

/// The muxer's move reaches the delay of an extracted video that the job
/// does not keep, and that starts ahead of the kept tracks. Such a video's
/// IVF file starts its first frame at 0.
///
/// The video is AV1 from 5 ms, the text from 10 ms and the other kept
/// tracks from 40 ms. The muxer's move of 10 ms puts the video 5 ms before
/// 0, and mkvmerge's of 40 ms puts it 35 ms before
#[test]
fn an_unkept_videos_extraction_is_delayed_by_the_writers_move() {
    let starts = |probe: &mut MediaInfo| {
        let common = probe.tracks[0].common_mut().unwrap();
        common.codec = "av1".to_owned();
        common.codec_id = Some("V_AV1".to_owned());
        for (track, millis) in probe.tracks.iter_mut().zip([5, 40, 40, 10]) {
            let facts = track.common_mut().unwrap().mp4.as_mut().unwrap();
            facts.start_nanos = Some(millis * 1_000_000);
            facts.first_block_nanos = Some(millis * 1_000_000);
        }
    };
    let delay = |probe: &MediaInfo| {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");
        spec.tracks.remove(0);
        spec.extracts = vec![Extraction::track(TrackRef::input(0), "picture.ivf")];
        mp4_extraction_delay_nanos(&spec, &plan_context(probe), TrackRef::input(0))
    };
    let mut film = film();
    starts(&mut film);
    assert_eq!(delay(&film), Some(5_000_000));
    let mut truehd = film_with_truehd();
    starts(&mut truehd);
    assert_eq!(delay(&truehd), Some(35_000_000));
}

/// A track mkvmerge would write mislabelled, of a codec the extraction
/// writes a scratch file of, keeps its job on mkvmerge in a fragmented file
/// too, where the reader names the codec apart
#[test]
fn a_fragmented_files_truehd_keeps_its_job_on_mkvmerge() {
    let fragmented = |probe: &mut MediaInfo| {
        probe.container.mp4_fragmented = true;
        for track in &mut probe.tracks {
            let common = track.common_mut().unwrap();
            let codec_id = match common.codec_id.take().as_deref() {
                Some("A_TRUEHD") => Some("A_TRUEHD"),
                _ => None,
            };
            common.fragmented = Some(FragmentedTrack {
                track_id: common.number.take().unwrap() as u32,
                codec_id,
                facts: common.mp4.take().unwrap(),
            });
        }
    };
    let mut truehd = film_with_truehd();
    fragmented(&mut truehd);
    let spec = RemuxSpec::keeping_all(&truehd, "in.mp4", "out.mkv");
    assert!(!muxes(&spec, std::slice::from_ref(&truehd)));
    let mut film = film();
    fragmented(&mut film);
    assert!(muxes(&spec, std::slice::from_ref(&film)));
}

/// The extraction of an MP4 track of each of the codecs is what the
/// extraction of a Matroska file's track of the same CodecID is. H.263
/// under Video for Windows goes to an AVI file, and QuickTime text to a
/// SubRip file. MPEG-4 part 2, MJPEG, ProRes, DNxHD and the sound of the
/// ACM are refused, since remuxkit has no output format of them
#[test]
fn an_extraction_of_each_codec_is_a_matroska_tracks_of_the_codec() {
    let (video, sound) = (MJPEG, TrackRef::input(1));
    let cases = [
        (video, "V_MPEG4/ISO/ASP", None),
        (video, "V_MJPEG", None),
        (video, "V_PRORES", None),
        (video, "V_QUICKTIME", None),
        (video, "V_MS/VFW/FOURCC", Some("avi")),
        (sound, "A_MS/ACM", None),
        (TEXT, "S_TEXT/UTF8", Some("srt")),
    ];
    for (track, codec_id, file_kind) in cases {
        let answer_of = |mp4: bool| {
            let mut probe = film();
            if !mp4 {
                probe.container.format = Some("matroska,webm".to_owned());
                probe.tracks[track.id as usize].common_mut().unwrap().mp4 = None;
            }
            let common = probe.tracks[track.id as usize].common_mut().unwrap();
            common.codec_id = Some(codec_id.to_owned());
            let spec = RemuxSpec::keeping_all(&probe, "in", "out.mkv");
            let (_, common) = probe.track(track.id).unwrap();
            match extraction_refusal(&spec, &probe, track, common) {
                Some(refusal) => Err(refusal),
                None => Ok(extension(codec_id)),
            }
        };
        let expected = match file_kind {
            Some(kind) => Ok(Some(kind)),
            None => Err(SpecError::ExtractUnsupported {
                track,
                codec_id: codec_id.to_owned(),
            }),
        };

        assert_eq!(answer_of(true), expected, "{codec_id}");
        assert_eq!(answer_of(false), expected, "{codec_id}");
    }
}

/// A WebM output refuses MJPEG, a codec WebM does not hold, as it refuses
/// any track's codec
#[test]
fn a_webm_output_refuses_mjpeg_by_its_codec() {
    let film = film();
    let mut spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.webm");
    spec.destination = Destination::new_file("out.webm");
    let errors = spec.validate(&plan_context(&film)).unwrap_err();
    let refused = SpecError::NotInWebm {
        track: MJPEG,
        codec: "mjpeg".to_owned(),
    };
    assert!(errors.contains(&refused), "{errors:?}");
}
