//! A file that ffmpeg reads, written by the muxer: what the output holds of
//! it is held against the file the test made and the move the job names

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{children, read_uint, write_element, write_uint};
use muxkit::{BlockAdditionMapping, EntryEdits, TrackEntry, id};

use super::piped::{AskedOfPipe, PipeLog, PipedFile, ReadOfStream, as_the_output_takes_it};
use super::tests::{output, run};
use super::{Mux, MuxError, MuxedTrack, PipedClock, Remuxing, Source, mux};
use crate::spec::{Edit, TrackSync};
use crate::testing::{
    self, TS_AC3, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream, TsUnit, ffmpeg_to_file,
    mpeg_ts,
};
use crate::watched::Watch;

/// The bytes of a frame of AC-3 at 192 kb/s and 48 kHz (ATSC A/52, table
/// 5.18)
const AC3_FRAME_BYTES: usize = 768;

/// The ticks of 90 kHz that a frame of AC-3 at 48 kHz lasts: 1536 samples
pub(super) const AC3_FRAME_TICKS: u64 = 2880;

/// What a frame of AC-3 at 48 kHz lasts
pub(super) const AC3_FRAME: Duration = Duration::from_millis(32);

/// The frames of a second of AC-3 that ffmpeg encodes of a tone
pub(super) fn ac3_frames(dir: &Path) -> Vec<Vec<u8>> {
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let file = ffmpeg_to_file(
        dir,
        "tone.ac3",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "ac3", "-b:a", "192k", "-f", "ac3",
        ],
    );
    let bytes = std::fs::read(file).unwrap();
    let frames: Vec<Vec<u8>> = bytes.chunks(AC3_FRAME_BYTES).map(<[u8]>::to_vec).collect();
    // each frame starts with the syncword (ATSC A/52, 5.4.1.1)
    assert!(frames.iter().all(|frame| frame.starts_with(&[0x0B, 0x77])));
    assert!(frames.len() > 20);

    frames
}

/// A stream of AC-3 on `pid` whose frames start at `start`, in ticks of 90
/// kHz
pub(super) fn ac3_stream(pid: u16, start: u64, frames: &[Vec<u8>]) -> TsStream {
    let timed = frames.iter().enumerate();

    TsStream {
        pid,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: timed
            .map(|(n, frame)| TsUnit::at(start + n as u64 * AC3_FRAME_TICKS, frame.clone()))
            .collect(),
    }
}

pub(super) fn piped_track(place: usize, stream: u64) -> MuxedTrack {
    MuxedTrack {
        source: 0,
        number: stream,
        label: stream.to_string(),
        uid: 500 + place as u64,
        named: None,
        entry: EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
    }
}

/// The mux of `streams` of the file at `path`, which ffmpeg reads, with
/// its times moved by `moved`, into `out.mkv` beside it. The file's start
/// and end are not known
pub(super) fn piped_job(path: PathBuf, moved_nanos: i64, streams: &[u64]) -> Mux {
    let output = path.with_file_name("out.mkv");
    let remuxing = Remuxing {
        path,
        input_options: Vec::new(),
        codecs: Vec::new(),
        moved_nanos,
        starts_nanos: 0,
        ends_nanos: None,
        sound: Vec::new(),
        subtitles: None,
        scratch: None,
        dolby_vision: Vec::new(),
        clock: PipedClock::TransportStream,
        in_decode_order: Vec::new(),
    };
    let tracks = streams.iter().enumerate();

    Mux {
        sources: vec![Source::Remuxed(remuxing)],
        output,
        webm: false,
        tracks: tracks
            .map(|(place, stream)| piped_track(place, *stream))
            .collect(),
        title: Edit::Keep,
        keep_chapters: true,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// `job`, whose piped file starts at `starts` and ends at `ends` in its own
/// times
pub(super) fn spanning(mut job: Mux, starts: Duration, ends: Duration) -> Mux {
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        panic!("{:?}", job.sources[0]);
    };
    remuxing.starts_nanos = starts.as_nanos() as u64;
    remuxing.ends_nanos = Some(ends.as_nanos() as u64);

    job
}

/// Each packet of the output: its track's number there, its time and its
/// bytes
pub(super) fn packets(job: &Mux) -> Vec<(u64, Duration, Vec<u8>)> {
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        out.push((
            number,
            packet.time,
            packet.frames.iter().collect::<Vec<_>>().concat(),
        ));
    }

    out
}

/// The packets of track `number` of the output, each with its time to the
/// millisecond. ffmpeg's stream counts in milliseconds, and an output of
/// sound alone counts in ticks that are finer and are no part of one
pub(super) fn of_track(job: &Mux, number: u64) -> Vec<(Duration, Vec<u8>)> {
    let all = packets(job).into_iter();
    let own = all.filter(|(of, ..)| *of == number);
    let to_the_millisecond = |time: Duration| {
        let millis = (time.as_nanos() + 500_000) / 1_000_000;
        Duration::from_millis(millis as u64)
    };

    own.map(|(_, time, bytes)| (to_the_millisecond(time), bytes))
        .collect()
}

/// A transport stream of two tracks of AC-3. The first starts 10 s into
/// the stream's clock, and the second a tenth of a second later
fn two_track_ts(dir: &Path) -> (PathBuf, Vec<Vec<u8>>) {
    let frames = ac3_frames(dir);
    let first = ac3_stream(0x100, 10 * TS_TICKS_PER_SECOND, &frames);
    let second = ac3_stream(0x101, 10 * TS_TICKS_PER_SECOND + 9_000, &frames);
    let path = dir.join("in.ts");
    std::fs::write(&path, mpeg_ts(&[first, second])).unwrap();

    (path, frames)
}

#[test]
fn the_tracks_of_a_piped_file_go_out_at_the_files_times_under_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let (path, frames) = two_track_ts(dir.path());
    let job = piped_job(path, -10_000_000_000, &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let timed = |start: Duration| -> Vec<(Duration, Vec<u8>)> {
        let frames = frames.iter().enumerate();
        frames
            .map(|(n, frame)| (start + AC3_FRAME * n as u32, frame.clone()))
            .collect()
    };
    assert_eq!(of_track(&job, 1), timed(Duration::ZERO));
    assert_eq!(of_track(&job, 2), timed(Duration::from_millis(100)));
}

#[test]
fn the_output_names_a_piped_track_by_the_stream_the_job_asks_for() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = two_track_ts(dir.path());
    // the second stream alone, and both in the other order
    let alone = piped_job(path.clone(), -10_000_000_000, &[1]);
    run(&alone).unwrap();
    let first = of_track(&alone, 1);
    assert_eq!(first[0].0, Duration::from_millis(100));

    let turned = piped_job(path, -10_000_000_000, &[1, 0]);
    run(&turned).unwrap();
    assert_eq!(of_track(&turned, 1)[0].0, Duration::from_millis(100));
    assert_eq!(of_track(&turned, 2)[0].0, Duration::ZERO);
    assert_eq!(output(&turned).tracks()[0].uid(), Some(500));
}

#[test]
fn a_packet_the_move_puts_before_0_is_left_out_and_the_job_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (path, frames) = two_track_ts(dir.path());
    // 50 ms more than the first track's start: its frames at 0 and at 32
    // ms land before 0
    let job = piped_job(path, -10_050_000_000, &[0, 1]);

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["track 0: 2 packets before the output's start left out"]
    );
    let first = of_track(&job, 1);
    assert_eq!(first.len(), frames.len() - 2);
    assert_eq!(first[0], (Duration::from_millis(14), frames[2].clone()));
    let second = of_track(&job, 2);
    assert_eq!(second.len(), frames.len());
    assert_eq!(second[0], (Duration::from_millis(50), frames[0].clone()));
}

#[test]
fn the_entry_of_a_piped_track_states_what_the_file_says_and_no_flag() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path());
    let mut german = ac3_stream(0x100, 0, &frames);
    german.language = Some(*b"deu");
    let unnamed = ac3_stream(0x101, 0, &frames);
    let path = dir.path().join("in.ts");
    std::fs::write(&path, mpeg_ts(&[german, unnamed])).unwrap();
    let job = piped_job(path, 0, &[0, 1]);

    run(&job).unwrap();

    let file = output(&job);
    let text = |entry: &muxkit::TrackEntry, id| {
        let data = entry.child(id).map(<[u8]>::to_vec);
        data.map(|data| String::from_utf8(data).unwrap())
    };
    let [german, unnamed] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };
    assert_eq!(german.uid(), Some(500));
    assert_eq!(text(german, id::CODEC_ID).as_deref(), Some("A_AC3"));
    // German in both of its forms (RFC 9559, 5.1.4.1.19 and 5.1.4.1.20)
    assert_eq!(text(german, id::LANGUAGE).as_deref(), Some("ger"));
    assert_eq!(text(german, id::LANGUAGE_BCP47).as_deref(), Some("de"));
    assert_eq!(text(unnamed, id::LANGUAGE).as_deref(), Some("und"));
    assert_eq!(text(unnamed, id::LANGUAGE_BCP47).as_deref(), Some("und"));
    for entry in [german, unnamed] {
        let flags = [
            id::FLAG_DEFAULT,
            id::FLAG_FORCED,
            id::FLAG_HEARING_IMPAIRED,
            id::FLAG_VISUAL_IMPAIRED,
            id::FLAG_TEXT_DESCRIPTIONS,
            id::FLAG_ORIGINAL,
            id::FLAG_COMMENTARY,
        ];
        assert!(flags.iter().all(|flag| entry.child(*flag).is_none()));
        // AC-3 has no bit depth to state
        let audio = children(entry.child(id::AUDIO).unwrap()).unwrap();
        assert!(audio.iter().all(|field| field.header.id != id::BIT_DEPTH));
        assert!(audio.iter().any(|field| field.header.id == id::CHANNELS));
    }
}

#[test]
fn a_file_ffmpeg_does_not_read_fails_the_job_with_ffmpegs_reason() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.ts");
    std::fs::write(&path, vec![0x55; 4000]).unwrap();
    let job = piped_job(path, 0, &[0]);

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(
                reason.starts_with("ffmpeg did not read the source: "),
                "{reason}"
            );
            assert!(reason.len() > "ffmpeg did not read the source: ".len());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_stream_the_file_does_not_have_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = two_track_ts(dir.path());
    let job = piped_job(path, 0, &[0, 7]);

    assert!(matches!(run(&job), Err(MuxError::Failed(_))));
}

#[test]
fn a_cancel_stops_the_read_of_a_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = two_track_ts(dir.path());
    let job = piped_job(path, 0, &[0, 1]);

    let cancelled = mux(
        &job,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(true),
    );

    assert!(
        matches!(cancelled, Err(MuxError::Cancelled)),
        "{cancelled:?}"
    );
}

#[test]
fn the_progress_of_a_piped_read_is_the_share_of_the_files_span_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let (path, frames) = two_track_ts(dir.path());
    // the file runs from 10 s to the end of the second track's last frame
    let starts = Duration::from_secs(10);
    let ends = starts + Duration::from_millis(100) + AC3_FRAME * frames.len() as u32;
    let job = spanning(piped_job(path, -10_000_000_000, &[0, 1]), starts, ends);
    let mut told = Vec::new();

    mux(
        &job,
        &testing::ffmpeg(),
        &mut |share| told.push(share),
        &AtomicBool::new(false),
    )
    .unwrap();

    assert!(told.is_sorted(), "{told:?}");
    assert_eq!(told.last(), Some(&1.0));
    // the mux tells of the file as its packets come, not at its end alone
    assert!(
        told.iter().any(|share| (0.2..0.8).contains(share)),
        "{told:?}"
    );
}

/// A FLAC file of a tone, with a title and an artist
fn tagged_flac(dir: &Path) -> PathBuf {
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    ffmpeg_to_file(
        dir,
        "in.flac",
        &[
            "-f",
            "lavfi",
            "-i",
            tone,
            "-c:a",
            "flac",
            "-metadata",
            "title=A song",
            "-metadata",
            "artist=A band",
            "-f",
            "flac",
        ],
    )
}

/// Whether `bytes` hold `text`
fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

#[test]
fn the_title_and_the_tags_of_a_piped_input_are_the_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let job = piped_job(tagged_flac(dir.path()), 0, &[0]);

    run(&job).unwrap();

    let file = output(&job);
    assert_eq!(file.info().title.as_deref(), Some("A song"));
    let tags = file.tags().unwrap().data();
    assert!(holds(tags, "ARTIST") && holds(tags, "A band"));
    // ffmpeg names itself in a tag of its own, which is not the file's
    assert!(!holds(tags, "ENCODER"));
    assert!(!holds(tags, "Lavf"));
}

#[test]
fn a_title_the_job_sets_stands_over_a_piped_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = piped_job(tagged_flac(dir.path()), 0, &[0]);
    job.title = Edit::Set("Another".to_owned());

    run(&job).unwrap();

    assert_eq!(output(&job).info().title.as_deref(), Some("Another"));
}

#[test]
fn the_tags_of_a_piped_track_name_the_track_the_output_has() {
    let dir = tempfile::tempdir().unwrap();
    // an Ogg file's comments are its stream's
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let ogg = ffmpeg_to_file(
        dir.path(),
        "in.ogg",
        &[
            "-f",
            "lavfi",
            "-i",
            tone,
            "-c:a",
            "libopus",
            "-metadata:s:a:0",
            "artist=A band",
            "-f",
            "ogg",
        ],
    );
    let job = piped_job(ogg, 0, &[0]);

    run(&job).unwrap();

    let file = output(&job);
    let of_track = file.tags().unwrap().simple_tags_of_track(500);
    let artist = ("ARTIST".to_owned(), "A band".to_owned());
    assert!(of_track.contains(&artist), "{of_track:?}");
}

/// The log of a run whose lines are `lines`
fn log_of(lines: &[&str]) -> PipeLog {
    let mut log = PipeLog::default();
    for line in lines {
        log.read(line);
    }

    log
}

/// What ffmpeg n8.1 writes of a packet without a time, at `level+info`
const UNTIMED: [&str; 2] = [
    "[matroska @ 0000023412] [error] Can't write packet with unknown timestamp",
    "[out#0/matroska @ 0000023413] [error] Error muxing a packet",
];

/// A read that came near the file's end, and whose subtitles' times rose
const AT_THE_END: ReadOfStream = ReadOfStream {
    at_the_end: true,
    subtitle_did_not_rise: false,
};

#[test]
fn a_run_that_stops_at_a_packet_without_a_time_ends_the_file_only_at_its_end() {
    let log = log_of(&UNTIMED);

    // near the file's end the file is cut inside a frame
    assert!(matches!(log.outcome(Some(1), AT_THE_END), Ok(true)));
    // earlier, frames with times follow the one without
    let earlier = ReadOfStream::default();
    assert!(matches!(
        log.outcome(Some(1), earlier),
        Err(MuxError::Failed(_))
    ));
}

#[test]
fn a_run_that_fails_for_another_reason_fails_the_job_at_the_files_end_too() {
    let log = log_of(&["[in#0 @ 0000023412] [error] Error opening input: Invalid data found"]);

    assert!(matches!(
        log.outcome(Some(1), AT_THE_END),
        Err(MuxError::Failed(_))
    ));
    assert!(matches!(
        log_of(&[]).outcome(Some(0), AT_THE_END),
        Ok(false)
    ));
}

/// What ffmpeg n8.1 writes at `level+info` where a read of the source fails
/// midway. It exits with 0 [measured, on a file of which another process
/// locked a range of bytes]
const READ_FAILED: &str =
    "[in#0/mpegts @ 000002A3703F08C0] [error] Error during demuxing: Permission denied";

#[test]
fn a_read_of_the_source_that_fails_midway_fails_a_run_that_exited_with_0() {
    match log_of(&[READ_FAILED]).outcome(Some(0), AT_THE_END) {
        Err(MuxError::Failed(reason)) => assert!(reason.ends_with("Permission denied"), "{reason}"),
        other => panic!("{other:?}"),
    }

    // a stream that starts amid a group of pictures has frames no decoder
    // takes, and ffmpeg logs an error of each
    let undecodable = "[h264 @ 000001C20D51B340] [error] non-existing PPS 0 referenced";
    let outcome = log_of(&[undecodable]).outcome(Some(0), AT_THE_END);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
}

/// What ffmpeg n8.1 writes at `level+info` of a transport stream whose
/// clock steps 2 h back. It moves every later time of the stream by the
/// offset it names [measured]
const MOVED_AT_A_STEP: &str = "[vist#0:0/h264 @ 000001C20D51B340] [warning] timestamp \
                               discontinuity (stream id=256): -88243717689, new offset= \
                               88243717689";

#[test]
fn a_run_that_moved_the_times_after_a_step_of_the_clock_fails() {
    let outcome = log_of(&[MOVED_AT_A_STEP]).outcome(Some(0), AT_THE_END);

    assert!(matches!(outcome, Err(MuxError::Failed(_))), "{outcome:?}");
}

/// What ffmpeg n8.1 writes after a stream's name where it changed a time
const CHANGED: &str = "[warning] Non-monotonic DTS; previous: 67, current: 0; changing to 68. \
                       This may result in incorrect timestamps in the output file.";

#[test]
fn a_changed_time_of_sound_or_picture_fails_a_run_that_exited_with_0() {
    for stream in ["vost#0:0/copy", "aost#0:1/copy"] {
        let line = format!("[{stream} @ 000001DBC63F9040] {CHANGED}");
        let outcome = log_of(&[&line]).outcome(Some(0), AT_THE_END);
        assert!(matches!(outcome, Err(MuxError::Failed(_))), "{stream}");
    }
}

/// ffmpeg says of each segment of a PGS picture that it changed its decode
/// time. It raises the time the picture is shown at only where that time
/// is earlier than the decode time of the packet before it. Such a
/// picture's time does not rise in ffmpeg's stream
#[test]
fn a_changed_time_of_subtitles_fails_a_run_only_where_a_subtitles_time_did_not_rise() {
    let line = format!("[sost#0:0/copy @ 000001DBC63F9040] {CHANGED}");
    let did_not_rise = ReadOfStream {
        subtitle_did_not_rise: true,
        ..AT_THE_END
    };

    let outcome = log_of(&[&line]).outcome(Some(0), AT_THE_END);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    let outcome = log_of(&[]).outcome(Some(0), did_not_rise);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    let outcome = log_of(&[&line]).outcome(Some(0), did_not_rise);
    assert!(matches!(outcome, Err(MuxError::Failed(_))), "{outcome:?}");
}

/// The second track of the transport stream moved by `shift_ms`
fn second_track_synced(dir: &Path, shift_ms: i64, alone: bool) -> (Mux, Vec<Vec<u8>>) {
    let (path, frames) = two_track_ts(dir);
    let mut job = piped_job(path, -10_000_000_000, &[0, 1]);
    job.tracks[1].sync = Some(TrackSync {
        shift_ms,
        stretch: None,
    });
    job.tracks[1].alone = alone;

    (job, frames)
}

#[test]
fn a_sync_moves_a_piped_track_from_where_its_file_has_it() {
    let dir = tempfile::tempdir().unwrap();
    // later and earlier, in the one read of its file and in a read of its
    // own
    for (shift_ms, alone) in [(200, false), (200, true), (-50, false), (-50, true)] {
        let (job, frames) = second_track_synced(dir.path(), shift_ms, alone);
        let case = format!("{shift_ms} ms, alone {alone}");

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{case}");

        let first = of_track(&job, 1);
        assert_eq!(first.len(), frames.len(), "{case}");
        assert_eq!(first[0].0, Duration::ZERO, "{case}");
        // a tenth of a second after the first track in the file, and the
        // shift
        let starts = Duration::from_millis((100 + shift_ms) as u64);
        let second = of_track(&job, 2);
        assert_eq!(second.len(), frames.len(), "{case}");
        assert_eq!(second[0], (starts, frames[0].clone()), "{case}");
        assert_eq!(second[1].0, starts + AC3_FRAME, "{case}");
        // the output's blocks lie in the order of their times
        let times: Vec<Duration> = packets(&job).iter().map(|(_, time, _)| *time).collect();
        assert!(times.is_sorted(), "{case}: {times:?}");
    }
}

/// An MP4 file's AAC starts with the frames its encoder primes with, which
/// its edit list puts before 0. ffmpeg's Matroska muxer would move every
/// track of the file later by as much, and nothing would say so
#[test]
fn a_file_with_a_packet_before_0_fails_the_job_and_is_not_moved_by_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let primed = ffmpeg_to_file(
        dir.path(),
        "in.mp4",
        &["-f", "lavfi", "-i", tone, "-c:a", "aac", "-f", "mp4"],
    );
    let job = piped_job(primed, 0, &[0]);

    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("before 0"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// A picture entry of `codec_id` as ffmpeg writes one
fn picture_entry(codec_id: &str, codec_private: Option<&[u8]>) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_UID, 1);
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());
    write_uint(&mut data, id::TRACK_TYPE, 1);
    if let Some(codec_private) = codec_private {
        write_element(&mut data, id::CODEC_PRIVATE, codec_private);
    }

    TrackEntry::from_source(&data).unwrap()
}

/// A Matroska file holds H.264 and HEVC with each NAL unit behind its
/// length, as the CodecPrivate says (the Matroska codec specifications,
/// `V_MPEG4/ISO/AVC` and `V_MPEGH/ISO/HEVC`). An ffmpeg that made none
/// wrote the frames behind start codes
#[test]
fn a_piped_track_of_h264_or_hevc_without_a_codec_private_fails() {
    for codec_id in ["V_MPEG4/ISO/AVC", "V_MPEGH/ISO/HEVC"] {
        let bare = as_the_output_takes_it(&picture_entry(codec_id, None));
        assert!(matches!(bare, Err(muxkit::Error::Format(_))), "{codec_id}");
        let empty = as_the_output_takes_it(&picture_entry(codec_id, Some(&[])));
        assert!(matches!(empty, Err(muxkit::Error::Format(_))), "{codec_id}");
        let configured = as_the_output_takes_it(&picture_entry(codec_id, Some(&[1, 100, 0, 40])));
        assert!(configured.is_ok(), "{codec_id}");
    }
    // MPEG-2 has its headers in its frames
    assert!(as_the_output_takes_it(&picture_entry("V_MPEG2", None)).is_ok());
}

/// An audio entry of `codec_id` as ffmpeg writes one: a default track
/// flag of 0, the language's code of ISO 639-2, and a bit depth
fn entry_of_ffmpeg(codec_id: &str, bit_depth: u64) -> TrackEntry {
    let mut audio = Vec::new();
    write_uint(&mut audio, id::CHANNELS, 2);
    write_uint(&mut audio, id::BIT_DEPTH, bit_depth);
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_UID, 1);
    write_uint(&mut data, id::FLAG_DEFAULT, 0);
    write_uint(&mut data, id::FLAG_FORCED, 1);
    write_element(&mut data, id::LANGUAGE, b"fre");
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());
    write_uint(&mut data, id::TRACK_TYPE, 2);
    write_element(&mut data, id::AUDIO, &audio);

    TrackEntry::from_source(&data).unwrap()
}

fn bit_depth_of(entry: &TrackEntry) -> Option<u64> {
    let audio = children(entry.child(id::AUDIO)?).unwrap();
    let depth = audio
        .iter()
        .find(|field| field.header.id == id::BIT_DEPTH)?;

    read_uint(depth.data).ok()
}

/// ffmpeg writes the width of its decoder's samples as the bit depth of
/// any audio: 32 for AC-3. The output states one for audio whose samples
/// have one, as mkvmerge writes it. mkvmerge states none for TrueHD, MLP
/// and ALAC [measured]
#[test]
fn a_piped_entry_keeps_its_bit_depth_only_for_audio_whose_samples_have_one() {
    let sampled = [
        "A_PCM/INT/LIT",
        "A_PCM/FLOAT/IEEE",
        "A_FLAC",
        "A_TTA1",
        "A_WAVPACK4",
    ];
    for codec_id in sampled {
        let taken = as_the_output_takes_it(&entry_of_ffmpeg(codec_id, 24)).unwrap();
        assert_eq!(bit_depth_of(&taken), Some(24), "{codec_id}");
    }
    for codec_id in [
        "A_AC3",
        "A_EAC3",
        "A_DTS",
        "A_AAC",
        "A_MPEG/L3",
        "A_OPUS",
        "A_VORBIS",
        "A_TRUEHD",
        "A_MLP",
        "A_ALAC",
    ] {
        let taken = as_the_output_takes_it(&entry_of_ffmpeg(codec_id, 32)).unwrap();
        assert_eq!(bit_depth_of(&taken), None, "{codec_id}");
        // the rest of what the entry says of the sound stays
        let audio = children(taken.child(id::AUDIO).unwrap()).unwrap();
        assert!(audio.iter().any(|field| field.header.id == id::CHANNELS));
    }

    // French in both forms, and neither flag
    let taken = as_the_output_takes_it(&entry_of_ffmpeg("A_AC3", 32)).unwrap();
    assert_eq!(taken.child(id::LANGUAGE), Some(&b"fre"[..]));
    assert_eq!(taken.child(id::LANGUAGE_BCP47), Some(&b"fr"[..]));
    assert_eq!(taken.child(id::FLAG_DEFAULT), None);
    assert_eq!(taken.child(id::FLAG_FORCED), None);
}

/// The record ffmpeg wrote of a transport stream's descriptor has ones
/// after the compatibility id, where mkvmerge's of the same file has zeros
/// [measured]. A mapping of another type stays as it is
#[test]
fn a_piped_entrys_dolby_vision_record_is_as_mkvmerge_writes_it() {
    let dvvc = u64::from(u32::from_be_bytes(*b"dvvC"));
    let mut record = vec![0x01, 0x00, 0x10, 0x55, 0x1C];
    record.resize(24, 0);
    let mut data = entry_of_ffmpeg("A_AC3", 32).data().to_vec();
    let of_dolby = BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: dvvc,
        extra_data: record,
    };
    let other = BlockAdditionMapping {
        id_value: Some(4),
        name: None,
        id_type: 4,
        extra_data: vec![0x1C; 6],
    };
    of_dolby.write(&mut data);
    other.write(&mut data);

    let taken = as_the_output_takes_it(&TrackEntry::from_source(&data).unwrap()).unwrap();

    let fields = children(taken.data()).unwrap();
    let mappings = fields
        .iter()
        .filter(|field| field.header.id == id::BLOCK_ADDITION_MAPPING);
    let extra: Vec<Vec<u8>> = mappings
        .map(|mapping| {
            let inside = children(mapping.data).unwrap();
            let data = inside
                .iter()
                .find(|f| f.header.id == id::BLOCK_ADD_ID_EXTRA_DATA);
            data.unwrap().data.to_vec()
        })
        .collect();
    let mut plain = vec![0x01, 0x00, 0x10, 0x55, 0x10];
    plain.resize(24, 0);
    assert_eq!(extra, [plain, vec![0x1C; 6]]);
}

/// ffmpeg lists each code of a transport stream's ISO 639 descriptor in
/// the entry's Language, `eng,fre`. mkvmerge writes the first as the
/// track's language, and `und` for a code that names no language
/// [measured]
#[test]
fn a_piped_entrys_language_is_the_first_of_a_list_and_und_for_a_code_of_no_language() {
    let language_of = |code: &str| {
        let mut written = entry_of_ffmpeg("A_AC3", 32);
        written.set_child(id::LANGUAGE, Some(code.as_bytes()));
        let taken = as_the_output_takes_it(&written).unwrap();
        let text = |id| (taken.child(id)).map(|data| String::from_utf8(data.to_vec()).unwrap());
        (text(id::LANGUAGE), text(id::LANGUAGE_BCP47))
    };
    let forms = |iso_639_2: &str, bcp47: &str| (Some(iso_639_2.to_owned()), Some(bcp47.to_owned()));

    assert_eq!(language_of("eng,fre"), forms("eng", "en"));
    assert_eq!(language_of("e n"), forms("und", "und"));
    assert_eq!(language_of("zzz"), forms("und", "und"));
}

/// A picture entry as ffmpeg writes one, whose Video master holds
/// `fields`, each an ID and its value
fn picture_entry_with(fields: &[(id::Id, u64)]) -> TrackEntry {
    let mut video = Vec::new();
    for (id, value) in fields {
        write_uint(&mut video, *id, *value);
    }
    let mut data = picture_entry("V_MPEG2", None).data().to_vec();
    write_element(&mut data, id::VIDEO, &video);

    TrackEntry::from_source(&data).unwrap()
}

/// The display width, the display height and the display unit that the
/// output takes of a picture entry whose Video master holds `fields`
fn display_size_taken(fields: &[(id::Id, u64)]) -> [Option<u64>; 3] {
    let taken = as_the_output_takes_it(&picture_entry_with(fields)).unwrap();
    let video = children(taken.child(id::VIDEO).unwrap()).unwrap();
    let value = |id| {
        let field = video.iter().find(|field| field.header.id == id);
        field.map(|field| read_uint(field.data).unwrap())
    };

    [id::DISPLAY_WIDTH, id::DISPLAY_HEIGHT, id::DISPLAY_UNIT].map(value)
}

/// ffmpeg writes an anamorphic picture's display size as a ratio, with
/// DisplayUnit 3. The output states it in pixels, the DisplayUnit a reader
/// takes where none is stated (RFC 9559, 5.1.4.1.28.10). The height is the
/// picture's, its crops taken off, and the width is the one the ratio
/// gives it to the nearest pixel. mkvmerge writes 1047 by 576 for 720 by
/// 576 at 20:11, and 1024 by 576 at 16:9 [measured]
#[test]
fn a_piped_entrys_display_size_is_in_pixels() {
    let picture = [(id::PIXEL_WIDTH, 720), (id::PIXEL_HEIGHT, 576)];
    let at = |ratio: [(id::Id, u64); 3]| display_size_taken(&[&picture[..], &ratio[..]].concat());

    let ratio_of = |wide, high| {
        [
            (id::DISPLAY_WIDTH, wide),
            (id::DISPLAY_HEIGHT, high),
            (id::DISPLAY_UNIT, 3),
        ]
    };
    assert_eq!(at(ratio_of(20, 11)), [Some(1047), Some(576), None]);
    assert_eq!(at(ratio_of(16, 9)), [Some(1024), Some(576), None]);
    // 576 by 2.35 is 1353.6
    assert_eq!(at(ratio_of(235, 100)), [Some(1354), Some(576), None]);

    // 16 lines cropped off the top and the bottom of 720 by 608
    let cropped = [
        (id::PIXEL_WIDTH, 720),
        (id::PIXEL_HEIGHT, 608),
        (id::PIXEL_CROP_TOP, 16),
        (id::PIXEL_CROP_BOTTOM, 16),
    ];
    let cropped = display_size_taken(&[&cropped[..], &ratio_of(20, 11)[..]].concat());
    assert_eq!(cropped, [Some(1047), Some(576), None]);

    // a size in pixels stays as it is
    let pixels = [(id::DISPLAY_WIDTH, 1047), (id::DISPLAY_HEIGHT, 576)];
    let in_pixels = display_size_taken(&[&picture[..], &pixels[..]].concat());
    assert_eq!(in_pixels, [Some(1047), Some(576), None]);
}

/// The mux places a packet by the track that `next_track` names, ahead of
/// taking it
#[test]
fn a_piped_read_names_the_stream_of_the_packet_it_gives_next() {
    let dir = tempfile::tempdir().unwrap();
    let (path, frames) = two_track_ts(dir.path());
    let remuxing = Remuxing {
        path,
        input_options: Vec::new(),
        codecs: Vec::new(),
        moved_nanos: 0,
        starts_nanos: 0,
        ends_nanos: None,
        sound: Vec::new(),
        subtitles: None,
        scratch: None,
        dolby_vision: Vec::new(),
        clock: PipedClock::TransportStream,
        in_decode_order: Vec::new(),
    };
    let asked = [1, 0].map(|stream| AskedOfPipe { stream, label: "a" });
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let mut file = PipedFile::open(&testing::ffmpeg(), &remuxing, &asked, 0, &watch).unwrap();

    let mut given = [0usize; 2];
    while let Some(named) = file.next_track().unwrap() {
        let (stream, _) = file.next_packet().unwrap().unwrap();
        assert_eq!(named, stream);
        given[stream as usize] += 1;
    }
    assert_eq!(given, [frames.len(); 2]);
    assert!(file.next_packet().unwrap().is_none());
}
