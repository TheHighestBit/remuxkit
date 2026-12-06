//! Which files of the older kinds of sound and picture ffmpeg's pipe
//! carries into the muxer, how ffmpeg reads them, and where the output has
//! them: held against the table of docs/design/native-muxer.md, "Files
//! that are not Matroska, after the arc", and the kinds' measured reads

use std::path::Path;
use std::sync::Arc;

use super::graph::{anchor, mux_lines};
use super::mux::muxes;
use super::{Step, compile};
use crate::backends::ffmpeg::{PipedInput, PipedStream, matroska_pipe_args};
use crate::mux::{AviPicture, Mux, Remuxing, Source};
use crate::plan::PlanContext;
use crate::probe::{AviH264Start, AviStreamFacts, FfprobeValue, MediaInfo, Track};
use crate::spec::RemuxSpec;
use crate::testing::{audio, info, plan_context, subtitle, video};

/// `track` of `codec` as ffprobe prints it. It starts at `start_ticks` of
/// 90 kHz. The decoder holds `held_back` of its frames back before it shows
/// one, where ffprobe prints such a count
fn printed(mut track: Track, codec: &str, start_ticks: i64, held_back: Option<u64>) -> Track {
    let scalar = |value: serde_json::Value| FfprobeValue::Scalar(value);
    let mut members = vec![
        ("start_pts".to_owned(), scalar(start_ticks.into())),
        ("time_base".to_owned(), scalar("1/90000".into())),
    ];
    if let Some(held_back) = held_back {
        members.push(("has_b_frames".to_owned(), scalar(held_back.into())));
    }
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(start_ticks as f64 / 90_000.0);
    common.ffprobe = Some(Arc::new(members));

    track
}

/// A file of `format`, ffprobe's name of its kind, with a picture track of
/// `picture` that starts at `starts[0]` and a sound track of `sound` that
/// starts at `starts[1]`, in ticks of 90 kHz. The decoder holds `held_back`
/// frames of the picture back
fn film_at(
    format: &str,
    (picture, sound): (&str, &str),
    held_back: u64,
    starts: [i64; 2],
) -> MediaInfo {
    let mut film = info(vec![
        printed(video(0), picture, starts[0], Some(held_back)),
        printed(audio(1), sound, starts[1], None),
    ]);
    film.container.format = Some(format.to_owned());
    film.container.start_secs = Some(starts[0].min(starts[1]) as f64 / 90_000.0);
    film.container.duration_secs = Some(60.0);
    if format == "avi" {
        film.container.avi_streams = Some(avi_header(picture));
    }

    film
}

/// What the probe reads of the header of an AVI file of a picture of
/// `picture`, which ffprobe names so, and of sound: a picture at a frame
/// rate whose format is a BITMAPINFOHEADER, and sound. H.264 starts with an
/// SPS of picture order count type 0 and a frame
fn avi_header(picture: &str) -> Vec<AviStreamFacts> {
    let h264 = AviH264Start {
        pic_order_cnt_type: Some(0),
        first_picture_a_field: false,
    };
    let picture = AviStreamFacts {
        picture: true,
        frame_rate: true,
        format_bytes: 40,
        h264: (picture == "h264").then_some(h264),
    };
    let sound = AviStreamFacts {
        picture: false,
        frame_rate: true,
        format_bytes: 18,
        h264: None,
    };

    vec![picture, sound]
}

/// `film_at`, with both tracks starting at 0
fn film(format: &str, picture: &str, sound: &str, held_back: u64) -> MediaInfo {
    film_at(format, (picture, sound), held_back, [0, 0])
}

fn keeping(film: &MediaInfo, tracks: &[usize]) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(film, "in", "out.mkv");
    let all = std::mem::take(&mut spec.tracks);
    spec.tracks = tracks.iter().map(|place| all[*place].clone()).collect();

    spec
}

/// Whether the muxer writes the output that keeps `tracks` of `film`
fn taken(film: &MediaInfo, tracks: &[usize]) -> bool {
    muxes(&keeping(film, tracks), std::slice::from_ref(film))
}

/// The mux that the plan of `spec` over `film` has
fn planned(spec: &RemuxSpec, film: &MediaInfo) -> Mux {
    let context = PlanContext {
        sources: vec![film.clone()],
        ..plan_context(film)
    };
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// What ffmpeg's pipe of the input of `spec` over `film` takes
fn remuxing(spec: &RemuxSpec, film: &MediaInfo) -> Remuxing {
    match planned(spec, film).sources.remove(0) {
        Source::Remuxed(remuxing) => *remuxing,
        other => panic!("{other:?}"),
    }
}

/// A DVD's program stream and an FLV file go to the muxer with the codecs
/// each was tested with, and are kept from it with any other kept track. A
/// track the job drops does not count
#[test]
fn a_program_stream_or_an_flv_goes_to_the_muxer_with_the_codecs_tested() {
    for (picture, sound) in [("mpeg2video", "ac3"), ("mpeg1video", "mp2")] {
        assert!(
            taken(&film("mpeg", picture, sound, 1), &[0, 1]),
            "{picture}"
        );
    }
    let mut dvd = film("mpeg", "mpeg2video", "ac3", 1);
    dvd.tracks.push(printed(audio(2), "pcm_dvd", 0, None));
    dvd.tracks
        .push(printed(subtitle(3), "dvd_subtitle", 0, None));
    assert!(!taken(&dvd, &[0, 1, 2]), "LPCM of a DVD");
    assert!(!taken(&dvd, &[0, 1, 3]), "a DVD's subpictures");
    assert!(taken(&dvd, &[0, 1]), "both dropped");

    // FLV states the time each frame is shown at, B frames or not
    for (picture, sound) in [("h264", "aac"), ("flv1", "mp3")] {
        assert!(taken(&film("flv", picture, sound, 2), &[0, 1]), "{picture}");
    }
    assert!(!taken(&film("flv", "vp6f", "mp3", 0), &[0, 1]), "VP6");
    assert!(taken(&film("flv", "vp6f", "mp3", 0), &[1]), "VP6 dropped");
}

/// An AVI's MPEG-4 part 2 goes to the muxer whether the decoder holds frames
/// back or not, and its AC-3 or MP3 with it or by itself. mkvmerge writes
/// such a picture, B pictures and all, at the place of each chunk. A
/// picture or a sound of another codec keeps the file from the muxer
#[test]
fn an_avis_mpeg4_goes_to_the_muxer_with_b_pictures_and_without() {
    for held_back in [0, 1, 2] {
        assert!(taken(&film("avi", "mpeg4", "ac3", held_back), &[0, 1]));
        assert!(taken(&film("avi", "mpeg4", "mp3", held_back), &[0, 1]));
        assert!(taken(&film("avi", "mpeg4", "ac3", held_back), &[1]));
    }
    let mut untold = film("avi", "mpeg4", "ac3", 0);
    untold.tracks[0] = printed(video(0), "mpeg4", 0, None);
    assert!(taken(&untold, &[0, 1]), "ffprobe printed no count");

    // ffmpeg's Matroska muxer writes VC-1 and WMV3 at their decode times.
    // MPEG-2 has no test
    for picture in ["vc1", "wmv3", "mpeg2video"] {
        assert!(
            !taken(&film("avi", picture, "ac3", 0), &[0, 1]),
            "{picture}"
        );
    }
    assert!(!taken(&film("avi", "mpeg4", "pcm_s16le", 0), &[0, 1]));
}

/// mkvmerge writes an AVI's DivX 3 as Video for Windows, each chunk at its
/// place (`src/input/r_avi.cpp`). Such a picture goes to the muxer with its
/// AC-3 or MP3, timed at its chunks' places, and the read writes it as
/// Video for Windows
#[test]
fn an_avis_divx3_goes_to_the_muxer_as_video_for_windows() {
    for sound in ["ac3", "mp3"] {
        let avi = film("avi", "msmpeg4v3", sound, 0);
        assert!(taken(&avi, &[0, 1]), "{sound}");
        let remuxing = remuxing(&keeping(&avi, &[0, 1]), &avi);
        assert_eq!(remuxing.filters, [(0, "setts=pts=DTS")], "{sound}");
        assert_eq!(remuxing.avi_pictures, [(0, AviPicture::DivX3)], "{sound}");
    }
    assert!(!taken(&film("avi", "msmpeg4v3", "pcm_s16le", 0), &[0, 1]));
}

/// `film`, whose picture ffprobe prints under the four-character code
/// `code`
fn coded(mut film: MediaInfo, code: &str) -> MediaInfo {
    let common = film.tracks[0].common_mut().unwrap();
    let mut members = common.ffprobe.as_deref().cloned().unwrap_or_default();
    let code = FfprobeValue::Scalar(code.into());
    members.push(("codec_tag_string".to_owned(), code));
    common.ffprobe = Some(Arc::new(members));

    film
}

/// An AVI's H.264 goes to the muxer under every code ffprobe reads as
/// H.264, timed at its chunks' places, B pictures and all, and the read
/// takes it as H.264. mkvmerge reads it as H.264 under a code that starts
/// with `avc`, `h264` or `x264` alone (`src/common/avc/util.cpp`), and
/// writes it under another code as Video for Windows
#[test]
fn an_avis_h264_goes_to_the_muxer_as_h264_under_every_code() {
    let coded_films = ["H264", "h264", "X264", "avc1", "AVC1", "SMV2", "DAVC", ""]
        .map(|code| (code, coded(film("avi", "h264", "mp3", 2), code)));
    let untold = ("no code printed", film("avi", "h264", "mp3", 0));
    for (code, avi) in coded_films.into_iter().chain([untold]) {
        assert!(taken(&avi, &[0, 1]), "{code}");
        let remuxing = remuxing(&keeping(&avi, &[0, 1]), &avi);
        assert_eq!(remuxing.filters, [(0, "setts=pts=DTS")], "{code}");
        assert_eq!(remuxing.avi_pictures, [(0, AviPicture::H264)], "{code}");
    }
}

/// ffmpeg's AVI reader gives each packet of a picture the place of its
/// chunk as its decode time, and no time it is shown at (`setts`, ffmpeg's
/// manual). The plan has ffmpeg take that place as the time of each
/// packet of a kept MPEG-4 picture, and the read write the picture as
/// Video for Windows. The sound takes neither, nor a file of another kind.
/// The plan's debug text names the filter
#[test]
fn an_avis_kept_mpeg4_is_timed_at_its_chunks_places_as_video_for_windows() {
    let avi = film("avi", "mpeg4", "ac3", 2);
    let both = remuxing(&keeping(&avi, &[0, 1]), &avi);
    assert_eq!(both.filters, [(0, "setts=pts=DTS")]);
    assert_eq!(both.avi_pictures, [(0, AviPicture::VideoForWindows)]);
    let sound = remuxing(&keeping(&avi, &[1]), &avi);
    assert_eq!(sound.filters, []);
    assert_eq!(sound.avi_pictures, []);

    let lines = mux_lines(&planned(&keeping(&avi, &[0, 1]), &avi));
    let line = "the input read by ffmpeg, stream 0 through setts=pts=DTS";
    assert!(lines.iter().any(|of_mux| of_mux == line), "{lines:?}");

    for (format, picture, sound) in [("flv", "h264", "aac"), ("mpegts", "h264", "ac3")] {
        let film = film(format, picture, sound, 0);
        let other = remuxing(&keeping(&film, &[0, 1]), &film);
        assert_eq!(other.filters, [], "{format}");
        assert_eq!(other.avi_pictures, [], "{format}");
    }
}

/// The arguments ffmpeg reads the input of `spec` over `film` with, up to
/// the input
fn ahead_of_the_input(spec: &RemuxSpec, film: &MediaInfo) -> Vec<String> {
    let remuxing = remuxing(spec, film);
    let streams = [PipedStream {
        stream: 0,
        codec: None,
        filter: None,
        keeps_frames_ahead_of_a_keyframe: false,
    }];
    let file = PipedInput::File(Path::new("in"));
    let args = matroska_pipe_args(file, &remuxing.input_options, &streams);
    let input = args.iter().position(|arg| arg == "-i").unwrap();

    (args[..input].iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// ffmpeg gives a program stream's frames whose PES packets state no time
/// the times the frames after them give, where it reads with `+genpts`.
/// Without it, its Matroska muxer stops at the first such frame [measured,
/// ffmpeg n8.1]. The other kinds take no option. An AVI's picture takes
/// the place of its chunk as its time through a filter of its stream
#[test]
fn a_program_stream_is_read_with_genpts_and_the_other_kinds_with_no_option() {
    let program_stream = film("mpeg", "mpeg2video", "ac3", 1);
    let spec = keeping(&program_stream, &[0, 1]);
    assert_eq!(
        remuxing(&spec, &program_stream).input_options,
        ["-fflags", "+genpts"]
    );
    assert_eq!(
        ahead_of_the_input(&spec, &program_stream),
        ["-copyts", "-fflags", "+genpts"]
    );
    let lines = mux_lines(&planned(&spec, &program_stream));
    let line = "the input read by ffmpeg -fflags +genpts";
    assert!(lines.iter().any(|of_mux| of_mux == line), "{lines:?}");

    for (format, picture, sound) in [
        ("avi", "mpeg4", "ac3"),
        ("flv", "h264", "aac"),
        ("mpegts", "h264", "ac3"),
    ] {
        let other = film(format, picture, sound, 0);
        let spec = keeping(&other, &[0, 1]);
        assert_eq!(remuxing(&spec, &other).input_options, Vec::<String>::new());
        assert_eq!(ahead_of_the_input(&spec, &other), ["-copyts"], "{format}");
    }
}

/// A program stream starts where the earliest of its kept tracks of sound
/// and picture does, in ffmpeg's milliseconds, as a transport stream does.
/// mkvmerge puts the tracks of each such file the same distance apart
/// [measured, mkvmerge v100]
#[test]
fn a_program_stream_starts_with_its_earliest_kept_sound_or_picture() {
    let moved_ms = |film: &MediaInfo, tracks: &[usize]| {
        let moved = remuxing(&keeping(film, tracks), film).moved_nanos;
        assert_eq!(moved % 1_000_000, 0, "a whole millisecond");
        moved / 1_000_000
    };
    let tracks = ("mpeg2video", "ac3");

    // the sound starts first: 45422 ticks are 504.69 ms, 63902 are 710.02
    let sound_first = film_at("mpeg", tracks, 1, [63_902, 45_422]);
    assert_eq!(moved_ms(&sound_first, &[0, 1]), -505);
    assert_eq!(moved_ms(&sound_first, &[0]), -710);
    // the picture starts first: 45000 ticks are 500 ms, 72000 are 800
    let picture_first = film_at("mpeg", tracks, 1, [45_000, 72_000]);
    assert_eq!(moved_ms(&picture_first, &[0, 1]), -500);
    assert_eq!(moved_ms(&picture_first, &[1]), -800);
}
