//! Which files and tracks ffmpeg's pipe carries into the muxer, and where
//! the output has them: held against the table of
//! docs/design/native-muxer.md, "Files that are not Matroska, after the
//! arc"

use std::sync::Arc;

use muxkit::TrackFlag as EntryFlag;

use super::graph::{anchor, mux_lines};
use super::mux::{muxes, not_for_the_muxer};
use super::{
    FileRefusal, NotForTheMuxer, PipedFileRefusal, PipedTrackRefusal, Step, TrackRefusal, compile,
};
use crate::mux::{Mux, Source};
use crate::plan::PlanContext;
use crate::probe::{BitstreamInfo, DoviInfo, FfprobeValue, MediaInfo, Track};
use crate::spec::{RemuxSpec, TrackFlag, TrackRef, TrackSelection};
use crate::testing::{audio, info, matroska_info, plan_context, subtitle, video};

/// A track of `codec` that starts `start` seconds into its file
fn starting(mut track: Track, codec: &str, start: f64) -> Track {
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(start);

    track
}

/// A transport stream: its picture starts at 600 s, its sound a tenth of
/// a second later, and its subtitles half a second before the picture
fn ts_film() -> MediaInfo {
    let mut film = info(vec![
        starting(video(0), "h264", 600.0),
        starting(audio(1), "ac3", 600.1),
        starting(subtitle(2), "hdmv_pgs_subtitle", 599.5),
    ]);
    film.container.format = Some("mpegts".to_owned());
    film.container.start_secs = Some(599.5);
    film.container.duration_secs = Some(90.0);

    film
}

fn keeping(film: &MediaInfo, tracks: &[usize]) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(film, "in.ts", "out.mkv");
    let all = std::mem::take(&mut spec.tracks);
    spec.tracks = tracks.iter().map(|place| all[*place].clone()).collect();

    spec
}

/// The mux that the plan of `spec` over `probes` has
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Mux {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// How far the plan of `spec` moves its input, in milliseconds
fn moved_ms(spec: &RemuxSpec, film: &MediaInfo) -> i64 {
    match &planned(spec, std::slice::from_ref(film)).sources[0] {
        Source::Remuxed(remuxing) => {
            assert_eq!(remuxing.moved_nanos % 1_000_000, 0, "a whole millisecond");
            remuxing.moved_nanos / 1_000_000
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_transport_stream_starts_with_its_earliest_kept_sound_or_picture() {
    let film = ts_film();

    // the picture is the earliest of the two, and the subtitles do not
    // count
    assert_eq!(moved_ms(&keeping(&film, &[0, 1, 2]), &film), -600_000);
    // without the picture the sound starts the output
    assert_eq!(moved_ms(&keeping(&film, &[1, 2]), &film), -600_100);
    // subtitles alone stay where the picture has them
    assert_eq!(moved_ms(&keeping(&film, &[2]), &film), -600_000);
}

/// `track` as ffprobe prints a stream that starts at `ticks` of 90 kHz
fn starting_at_ticks(mut track: Track, codec: &str, ticks: i64) -> Track {
    let printed = vec![
        ("start_pts".to_owned(), FfprobeValue::Scalar(ticks.into())),
        (
            "time_base".to_owned(),
            FfprobeValue::Scalar("1/90000".into()),
        ),
    ];
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(ticks as f64 / 90_000.0);
    common.ffprobe = Some(Arc::new(printed));

    track
}

/// ffmpeg's stream has a packet at its time in whole milliseconds, to the
/// nearest and a half away from 0 (`av_rescale_q`). The move takes the
/// first packet of the earliest track to 0, so it rounds that track's
/// start the same way
#[test]
fn the_move_of_a_piped_file_is_its_first_packets_time_in_ffmpegs_stream() {
    let of_start = |ticks: i64| {
        let mut film = ts_film();
        film.tracks[0] = starting_at_ticks(video(0), "h264", ticks);
        moved_ms(&keeping(&film, &[0]), &film)
    };

    // 1433.5 ms to the tick, which the seconds ffprobe prints have as
    // 1.433500, a little under the half as a float
    assert_eq!(of_start(129_015), -1_434);
    assert_eq!(of_start(129_014), -1_433);
    assert_eq!(of_start(129_060), -1_434);
    assert_eq!(of_start(0), 0);
}

/// Without the ticks, the start in seconds is cut to a millisecond: a
/// move that is too short starts the output a millisecond late, and one
/// that is too long would put the first packet before 0
#[test]
fn a_start_that_ffprobe_gives_in_seconds_alone_is_cut_to_a_millisecond() {
    let mut film = ts_film();
    film.tracks[0].common_mut().unwrap().start_secs = Some(1.4337);
    film.tracks[1].common_mut().unwrap().start_secs = Some(1.5);

    assert_eq!(moved_ms(&keeping(&film, &[0, 1]), &film), -1_433);
}

#[test]
fn a_sup_file_keeps_its_times() {
    let mut sup = info(vec![starting(subtitle(0), "hdmv_pgs_subtitle", 6.256)]);
    sup.container.format = Some("sup".to_owned());
    sup.container.start_secs = Some(6.256);

    assert_eq!(moved_ms(&keeping(&sup, &[0]), &sup), 0);
}

#[test]
fn the_mux_takes_a_piped_track_by_its_streams_index() {
    let film = ts_film();
    let mux = planned(&keeping(&film, &[2, 0]), std::slice::from_ref(&film));

    let numbers: Vec<u64> = mux.tracks.iter().map(|track| track.number).collect();
    assert_eq!(numbers, [2, 0]);
    // nothing in the file names a track by a UID
    assert!(mux.tracks.iter().all(|track| track.named.is_none()));
}

#[test]
fn a_piped_track_is_a_default_track_unless_the_spec_says_otherwise() {
    let mut film = ts_film();
    // what ffprobe says of a transport stream's tracks: none is a default
    // track, and one is for the hard of hearing
    film.tracks[2].common_mut().unwrap().hearing_impaired = true;
    let silent = keeping(&film, &[0, 1, 2]);
    let mux = planned(&silent, std::slice::from_ref(&film));
    // the entry the pipe's reader gives states no flag, so it is a default
    // track as it stands
    assert!(mux.tracks[0].entry.flags.is_empty());
    assert!(mux.tracks[1].entry.flags.is_empty());
    let of_subtitles: Vec<_> = mux.tracks[2].entry.flags.iter().collect();
    assert_eq!(of_subtitles, [(&EntryFlag::HearingImpaired, &true)]);

    let mut spoken = silent.clone();
    *spoken.tracks[1].flag_mut(TrackFlag::Default) = Some(false);
    let mux = planned(&spoken, std::slice::from_ref(&film));
    let of_sound: Vec<_> = mux.tracks[1].entry.flags.iter().collect();
    assert_eq!(of_sound, [(&EntryFlag::Default, &false)]);
}

/// What keeps the job that keeps `tracks` of `film` from the muxer
fn refused(film: &MediaInfo, tracks: &[usize]) -> Option<NotForTheMuxer> {
    not_for_the_muxer(&keeping(film, tracks), std::slice::from_ref(film))
}

/// The refusal of the input, of ffmpeg's pipe for `refusal`
fn piped_file_refused(refusal: PipedFileRefusal) -> Option<NotForTheMuxer> {
    Some(NotForTheMuxer::File {
        path: "in.ts".into(),
        refusal: FileRefusal::Piped(refusal),
    })
}

/// The refusal of track 1 of the input, of ffmpeg's pipe for `refusal`
fn second_track_refused(refusal: PipedTrackRefusal) -> Option<NotForTheMuxer> {
    Some(NotForTheMuxer::Track {
        track: TrackRef::input(1),
        refusal: TrackRefusal::Piped(refusal),
    })
}

/// A file or a track the pipe was not tested with is refused, by what it
/// is. A job that leaves the track out goes to the muxer
#[test]
fn a_file_or_a_track_the_pipe_was_not_tested_with_is_refused() {
    let film = ts_film();
    let taken = |film: &MediaInfo, tracks: &[usize]| {
        muxes(&keeping(film, tracks), std::slice::from_ref(film))
    };
    assert!(taken(&film, &[0, 1, 2]));

    // ffmpeg's Matroska muxer writes AAC in LATM as A_MS/ACM, where
    // mkvmerge writes A_AAC
    let mut with_latm = film.clone();
    with_latm.tracks[1].common_mut().unwrap().codec = "aac_latm".to_owned();
    let latm = PipedTrackRefusal::CodecNotCarried {
        codec: "aac_latm".to_owned(),
        kind: "a transport stream",
    };
    assert_eq!(refused(&with_latm, &[0, 1, 2]), second_track_refused(latm));
    assert!(taken(&with_latm, &[0, 2]), "the track dropped");

    // ffmpeg's Matroska has no time before 0 to give a block
    let mut early = film.clone();
    early.container.start_secs = Some(-0.5);
    let before_0 = PipedFileRefusal::StartsBeforeZero {
        kind: "a transport stream",
        millis: -500,
    };
    assert_eq!(refused(&early, &[0, 1, 2]), piped_file_refused(before_0));
    let mut early_track = film.clone();
    early_track.tracks[1].common_mut().unwrap().start_secs = Some(-0.5);
    let before_0 = PipedTrackRefusal::StartsBeforeZero { millis: -500 };
    assert_eq!(
        refused(&early_track, &[0, 1, 2]),
        second_track_refused(before_0)
    );
    assert!(taken(&early_track, &[0, 2]), "the track dropped");

    // a kind of file that no reader takes, by ffprobe's long name of it
    let mut other = film.clone();
    other.container.format = Some("asf".to_owned());
    let asf = "ASF (Advanced / Active Streaming Format)".to_owned();
    other.container.format_long_name = Some(asf.clone());
    let no_reader = FileRefusal::NoReader { format: Some(asf) };
    assert!(matches!(
        refused(&other, &[0, 1]),
        Some(NotForTheMuxer::File { refusal, .. }) if refusal == no_reader
    ));
}

/// `track`, in whose frames the probe found Dolby Vision RPUs. The file
/// declares a record of `profile`, or none
fn with_rpus(mut track: Track, profile: Option<u8>) -> Track {
    let Track::Video(video) = &mut track else {
        unreachable!();
    };
    video.bitstream = Some(BitstreamInfo {
        dv_rpu: true,
        ..BitstreamInfo::default()
    });
    video.dovi = profile.map(|profile| DoviInfo {
        profile,
        level: 6,
        rpu_present: true,
        el_present: false,
        bl_present: true,
        compat_id: 1,
    });

    track
}

/// ffmpeg's stream has a Dolby Vision record only where the file's program
/// table declares one. mkvmerge makes one from the first RPU, and the plan
/// makes one of profile 5 or 8. A file whose first RPU names another
/// profile, or none, is refused
#[test]
fn a_transport_stream_with_rpus_and_no_record_is_refused() {
    let on_the_pipe =
        |film: &MediaInfo| muxes(&keeping(film, &[0, 1, 2]), std::slice::from_ref(film));
    let without_a_record = piped_file_refused(PipedFileRefusal::DolbyVisionWithoutRecord {
        kind: "a transport stream",
        profile: None,
    });
    let mut single_layer = ts_film();
    single_layer.tracks[0] = with_rpus(starting(video(0), "hevc", 600.0), None);
    assert_eq!(refused(&single_layer, &[0, 1, 2]), without_a_record);

    // the enhancement layer's track holds the RPUs [measured]
    let mut dual_layer = info(vec![
        starting(video(0), "hevc", 600.0),
        with_rpus(starting(video(1), "hevc", 600.0), None),
        starting(audio(2), "truehd", 600.0),
    ]);
    dual_layer.container.format = Some("mpegts".to_owned());
    assert_eq!(refused(&dual_layer, &[0, 1, 2]), without_a_record);

    let mut declared = ts_film();
    declared.tracks[0] = with_rpus(starting(video(0), "hevc", 600.0), Some(8));
    assert!(on_the_pipe(&declared));
}

/// The plan's debug text names each file that ffmpeg reads, and how far
/// its times are moved where they are
#[test]
fn the_plans_debug_text_names_each_file_ffmpeg_reads_and_its_move() {
    let has = |lines: &[String], line: &str| lines.iter().any(|of_mux| of_mux == line);

    // the picture starts the input at 600 s
    let film = ts_film();
    let lines = mux_lines(&planned(
        &keeping(&film, &[0, 1, 2]),
        std::slice::from_ref(&film),
    ));
    let moved = "the input read by ffmpeg, moved by -600000 ms";
    assert!(has(&lines, moved), "{lines:?}");

    let mut sup = info(vec![starting(subtitle(0), "hdmv_pgs_subtitle", 6.256)]);
    sup.container.format = Some("sup".to_owned());
    let lines = mux_lines(&planned(&keeping(&sup, &[0]), std::slice::from_ref(&sup)));
    assert!(has(&lines, "the input read by ffmpeg"), "{lines:?}");

    // the extra's kept sound starts the extra at 600.1 s
    let input = matroska_info(vec![video(0)]);
    let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
    spec.extras.push("extra.ts".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &film.tracks[1]).unwrap());
    let lines = mux_lines(&planned(&spec, &[input, film]));
    assert!(
        has(&lines, "file A read by ffmpeg, moved by -600100 ms"),
        "{lines:?}"
    );
}

/// The plan's debug text names the bitstream filter of a stream that
/// ffmpeg reads, by the stream's index in its file
#[test]
fn the_plans_debug_text_names_each_streams_filter() {
    let film = ts_film();
    let mut job = planned(&keeping(&film, &[0, 1, 2]), std::slice::from_ref(&film));
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        panic!("{:?}", job.sources[0]);
    };
    remuxing.filters = vec![(0, "setts=pts=DTS")];

    let lines = mux_lines(&job);

    let read = "the input read by ffmpeg, moved by -600000 ms, stream 0 through setts=pts=DTS";
    assert!(lines.iter().any(|line| line == read), "{lines:?}");
}

/// A transport stream whose Dolby Vision enhancement layer is a track of
/// its own, as a UHD Blu-ray holds it, is refused, whichever of its tracks
/// a job keeps (`fel-bake.md`'s non-goal)
#[test]
fn an_enhancement_layer_in_a_track_of_its_own_is_refused_with_its_file() {
    let mut disc = info(vec![
        starting(video(0), "hevc", 600.0),
        starting(video(1), "hevc", 600.0),
        starting(audio(2), "truehd", 600.0),
    ]);
    disc.container.format = Some("mpegts".to_owned());
    let spec = keeping(&disc, &[0, 1, 2]);
    assert!(muxes(&spec, std::slice::from_ref(&disc)), "two pictures");

    let Track::Video(layer) = &mut disc.tracks[1] else {
        unreachable!();
    };
    layer.dovi = Some(DoviInfo {
        profile: 7,
        level: 6,
        rpu_present: true,
        el_present: true,
        bl_present: false,
        compat_id: 0,
    });
    let own_track = piped_file_refused(PipedFileRefusal::EnhancementLayerTrack {
        kind: "a transport stream",
    });
    assert_eq!(refused(&disc, &[0, 1, 2]), own_track);
    assert_eq!(refused(&disc, &[0, 2]), own_track);
}

#[test]
fn a_piped_extra_of_a_matroska_input_is_read_by_ffmpeg_beside_it() {
    let film = matroska_info(vec![video(0), audio(1)]);
    let extra = ts_film();
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("extra.ts".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[1]).unwrap());
    let probes = [film, extra];

    let mux = planned(&spec, &probes);

    assert!(matches!(mux.sources[0], Source::Matroska(_)));
    let Source::Remuxed(remuxing) = &mux.sources[1] else {
        panic!("{:?}", mux.sources[1]);
    };
    // the extra's kept sound starts the extra. The extra runs 90 s from
    // where its subtitles start
    assert_eq!(remuxing.moved_nanos, -600_100_000_000);
    assert_eq!(remuxing.starts_nanos, 599_500_000_000);
    assert_eq!(remuxing.ends_nanos, Some(689_500_000_000));
    let of_extra = mux.tracks.last().unwrap();
    assert_eq!((of_extra.source, of_extra.number), (1, 1));
}
