//! A program stream whose clock steps ahead by more than a second. The step
//! is closed: the track that shows it first gives its length by its own
//! count of frames, and every track is moved back by that length from its
//! own first packet after the step. The rule is held on its own with times
//! worked out by hand, and through ffmpeg's pipe on copies of a program
//! stream joined with their times moved

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::write_uint;
use muxkit::{TrackEntry, id};

use super::piped::PipedFile;
use super::piped_clock::StepsAhead;
use super::piped_clock_tests::later;
use super::piped_picture_tests::fixture_in;
use super::piped_tests::{packets, piped_job};
use super::remuxing::AskedOfPipe;
use super::tests::run;
use super::{Mux, MuxError, PipedClock, Source};
use crate::testing;
use crate::watched::Watch;

/// The ticks of a second of a program stream's times
const TICKS_PER_SECOND: u64 = 90_000;

/// An entry of a track of `track_type`, 1 for video and 2 for audio (RFC
/// 9559, 5.1.4.1.3), whose frames last `frame`, where it is given
fn entry_of(track_type: u64, frame: Option<Duration>) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, track_type);
    let mut entry = TrackEntry::from_source(&data).unwrap();
    entry.set_default_duration(frame);

    entry
}

/// A picture of 25 frames a second, and AC-3 at 48 kHz: 1536 samples, 32 ms
fn picture_and_sound() -> [TrackEntry; 2] {
    let ms = Duration::from_millis;

    [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))]
}

/// Takes the times `at`, in milliseconds, of the track at `place`
fn record(steps: &mut StepsAhead, place: usize, at: &[u64]) -> Result<(), MuxError> {
    let mut times = at.iter().map(|millis| Duration::from_millis(*millis));

    times.try_for_each(|time| steps.record_packet_time(place, time, "x"))
}

/// The picture's frames end at 1,000 ms, and the next lies at 6,000 ms: the
/// picture's count puts it 5 s earlier. The sound's frames end at 1,024 ms,
/// and its next lies at 6,024 ms. Each track is moved back by the picture's
/// step from its own first packet after it, and the job warns once with
/// the step and where the output has it
#[test]
fn a_step_of_5_s_moves_each_track_back_by_the_step_the_first_track_shows() {
    let mut steps = StepsAhead::new(PipedClock::ProgramStream, &picture_and_sound(), 0);
    record(&mut steps, 0, &[0, 40, 960]).unwrap();
    record(&mut steps, 1, &[0, 32, 992]).unwrap();

    record(&mut steps, 0, &[6000]).unwrap();
    assert_eq!(steps.closed_nanos(0), 5_000_000_000);
    // a packet of the sound ahead of its own step is not moved
    assert_eq!(steps.closed_nanos(1), 0);
    record(&mut steps, 1, &[6024, 6056]).unwrap();
    assert_eq!(steps.closed_nanos(1), 5_000_000_000);
    record(&mut steps, 0, &[6040]).unwrap();
    assert_eq!(steps.closed_nanos(0), 5_000_000_000);

    assert_eq!(
        steps.take_warnings(),
        [
            "the source's times step 5.000 s ahead at 1.000 s, and every track is moved back by the \
          step"
        ]
    );
}

/// The sound's packet after the step comes first. Its count gives the step:
/// 6,000 less 1,024, 4,976 ms. The picture's own count gives 5,000 ms, which
/// is less than a frame of the picture from it. The picture is moved by the
/// sound's step, so the sound keeps its place against the picture as the
/// file has it after the step. The file's move puts the step's place 2 s
/// earlier
#[test]
fn a_step_the_sound_shows_first_moves_the_picture_by_the_sounds_step() {
    let mut steps = StepsAhead::new(
        PipedClock::ProgramStream,
        &picture_and_sound(),
        -2_000_000_000,
    );
    record(&mut steps, 0, &[2000, 2960]).unwrap();
    record(&mut steps, 1, &[2000, 2992]).unwrap();

    record(&mut steps, 1, &[8000]).unwrap();
    record(&mut steps, 0, &[8000]).unwrap();

    assert_eq!(steps.closed_nanos(1), 4_976_000_000);
    assert_eq!(steps.closed_nanos(0), 4_976_000_000);
    let warnings = steps.take_warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("4.976 s ahead at 1.024 s"),
        "{warnings:?}"
    );
}

/// A second step closes as the first does, and the steps add up. A file of
/// sound alone closes its steps by the count of its frames
#[test]
fn two_steps_of_a_file_of_sound_alone_each_close_by_the_count_of_its_frames() {
    let sound = [entry_of(2, Some(Duration::from_millis(32)))];
    let mut steps = StepsAhead::new(PipedClock::ProgramStream, &sound, 0);

    record(&mut steps, 0, &[0, 32, 64]).unwrap();
    record(&mut steps, 0, &[5096, 5128]).unwrap();
    assert_eq!(steps.closed_nanos(0), 5_000_000_000);
    record(&mut steps, 0, &[20_160]).unwrap();

    // 20,160 less where the count puts it, 5,160: 15 s
    assert_eq!(steps.closed_nanos(0), 20_000_000_000);
    assert_eq!(steps.take_warnings().len(), 2);
}

/// A gap of a second or less is kept as the file states it
#[test]
fn a_gap_of_a_second_or_less_is_not_closed() {
    let mut steps = StepsAhead::new(PipedClock::ProgramStream, &picture_and_sound(), 0);

    record(&mut steps, 0, &[0, 40, 1040]).unwrap();
    record(&mut steps, 1, &[0, 32, 1032]).unwrap();

    assert_eq!([steps.closed_nanos(0), steps.closed_nanos(1)], [0, 0]);
    assert_eq!(steps.take_warnings(), Vec::<String>::new());
}

/// A step cannot be closed by a track whose frame length is not known. Nor
/// by two tracks whose counts put the step more than a frame of the picture
/// apart: 5,000 ms by the picture and 4,950 ms by the sound
#[test]
fn a_step_that_cannot_be_closed_fails_by_name() {
    let unknown = [entry_of(1, None)];
    let mut steps = StepsAhead::new(PipedClock::ProgramStream, &unknown, 0);
    record(&mut steps, 0, &[0, 40]).unwrap();
    match record(&mut steps, 0, &[5000]) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("not known"), "{reason}"),
        other => panic!("{other:?}"),
    }

    let mut steps = StepsAhead::new(PipedClock::ProgramStream, &picture_and_sound(), 0);
    record(&mut steps, 0, &[0, 960, 6000]).unwrap();
    record(&mut steps, 1, &[0, 500, 1010]).unwrap();
    match record(&mut steps, 1, &[5992]) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("another track steps 5.000 s"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// The picture's step gives the file's: 5,000 ms. MP2's frames last 24 ms,
/// its latest lies at 984 ms, and its count puts its next at 1,008 ms. Its
/// own step of 4,980 ms lies 20 ms short of the file's, within a frame of
/// the picture. Moved by the file's step, its packet lies at 988 ms, after
/// 984: its block starts 20 ms before the block ahead of it ends. An own
/// step of 4,976 or 4,970 ms puts the packet at 984 or 978 ms, at or before
/// the track's latest, and the step is not closed
#[test]
fn a_step_that_would_put_a_tracks_packet_at_or_before_its_latest_fails_by_name() {
    let ms = Duration::from_millis;
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(24)))];
    let stepped = |own_step: u64| {
        let mut steps = StepsAhead::new(PipedClock::ProgramStream, &entries, 0);
        record(&mut steps, 0, &[0, 960, 6000]).unwrap();
        record(&mut steps, 1, &[0, 500, 984]).unwrap();
        let closed = record(&mut steps, 1, &[1008 + own_step]);
        closed.map(|()| steps.closed_nanos(1))
    };

    assert_eq!(stepped(4980).unwrap(), 5_000_000_000);
    for own_step in [4976, 4970] {
        match stepped(own_step) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains("at or before"), "{own_step} {reason}");
            }
            other => panic!("{own_step} {other:?}"),
        }
    }
}

/// The fixture's program stream, and a copy of it moved by each of
/// `copies`, written as `in.vob` in `dir`
fn copies_of_the_fixture(dir: &Path, copies: &[Duration]) -> PathBuf {
    let vob = std::fs::read(fixture_in(dir, "program-stream.vob")).unwrap();
    let ticks = |later: &Duration| later.as_millis() as u64 * TICKS_PER_SECOND / 1000;
    let joined: Vec<u8> = copies
        .iter()
        .flat_map(|copy| later(&vob, ticks(copy)))
        .collect();
    let path = dir.join("in.vob");
    std::fs::write(&path, joined).unwrap();

    path
}

/// The mux of `streams` of the program stream at `path`, read as the plan
/// reads a program stream, at its own times
fn program_stream_job(path: PathBuf, streams: &[u64]) -> Mux {
    let mut job = piped_job(path, 0, streams);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.input_options = ["-fflags", "+genpts"].map(str::to_owned).to_vec();
    remuxing.clock = PipedClock::ProgramStream;

    job
}

/// The output's packets of each of its `tracks`, split into the parts the
/// file joined: each part's packets, with their times to the millisecond.
/// ffmpeg's stream counts in milliseconds, and an output of sound alone
/// counts in ticks that are finer and are no part of one
fn parts(job: &Mux, tracks: u64, parts: usize) -> Vec<Vec<Vec<Duration>>> {
    let out = packets(job);
    let to_the_millisecond = |time: &Duration| {
        let millis = (time.as_nanos() + 500_000) / 1_000_000;
        Duration::from_millis(millis as u64)
    };
    let of_track = |number: u64| {
        let times: Vec<Duration> = (out.iter())
            .filter(|(of, ..)| *of == number)
            .map(|(_, time, _)| to_the_millisecond(time))
            .collect();
        let per_part = times.len() / parts;
        assert_eq!(per_part * parts, times.len(), "track {number}");
        times.chunks(per_part).map(<[Duration]>::to_vec).collect()
    };

    (1..=tracks).map(of_track).collect()
}

/// The fixture's AC-3 and MP2, joined with a copy whose times lie 6 s
/// later. Each track's copy lies a second after the fixture's, and steps
/// about 5 s ahead. Both tracks' copies are moved back by one step, the
/// one of the track whose packet ffmpeg gives first. Its first packet
/// after the step follows its last before, as mkvmerge counts it: AC-3
/// lasts 32 ms and MP2 24 ms. The other track's lies within a frame of
/// that. Each copy keeps its own spacing
#[test]
fn the_sound_of_a_program_stream_whose_clock_steps_5_s_ahead_follows_on_after_the_step() {
    let dir = tempfile::tempdir().unwrap();
    let path = copies_of_the_fixture(dir.path(), &[Duration::ZERO, Duration::from_secs(6)]);
    let job = program_stream_job(path, &[1, 2]);

    let warnings = run(&job).unwrap();

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let tracks = parts(&job, 2, 2);
    let frames = [Duration::from_millis(32), Duration::from_millis(24)];
    let moved_back =
        |track: &Vec<Vec<Duration>>| track[0][0] + Duration::from_secs(6) - track[1][0];
    let steps: Vec<Duration> = tracks.iter().map(moved_back).collect();
    assert_eq!(steps[0], steps[1], "one step for the whole file");
    let followed = |(track, frame): (&Vec<Vec<Duration>>, &Duration)| {
        let counted = *track[0].last().unwrap() + *frame;
        track[1][0].abs_diff(counted)
    };
    let off: Vec<Duration> = tracks.iter().zip(&frames).map(followed).collect();
    assert!(off.contains(&Duration::ZERO), "{off:?}");
    assert!(off.iter().all(|off| *off <= frames[0]), "{off:?}");
    let step = format!("{:.3} s ahead", steps[0].as_secs_f64());
    assert!(warnings[0].contains(&step), "{warnings:?}");
    for track in &tracks {
        let spacing = |part: &Vec<Duration>| -> Vec<Duration> {
            part.windows(2).map(|pair| pair[1] - pair[0]).collect()
        };
        assert_eq!(spacing(&track[0]), spacing(&track[1]));
    }
}

/// The fixture's AC-3 alone, joined with copies 6 s and 20 s later. Each
/// step closes, and the AC-3 of each copy follows the last frame before it
#[test]
fn the_ac3_of_a_program_stream_whose_clock_steps_twice_follows_on_after_each_step() {
    let dir = tempfile::tempdir().unwrap();
    let copies = [
        Duration::ZERO,
        Duration::from_secs(6),
        Duration::from_secs(20),
    ];
    let path = copies_of_the_fixture(dir.path(), &copies);
    let job = program_stream_job(path, &[1]);

    let warnings = run(&job).unwrap();

    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let ac3 = &parts(&job, 1, 3)[0];
    for part in 1..3 {
        let counted = *ac3[part - 1].last().unwrap() + Duration::from_millis(32);
        assert_eq!(ac3[part][0], counted, "part {part}");
    }
}

/// The steps of two tracks may differ by a frame of the picture, though a
/// frame of the sound is longer: a picture of 50 frames a second, whose
/// count gives 5,000 ms, and AC-3, whose count gives 5,025 ms
#[test]
fn two_steps_are_held_to_a_frame_of_the_picture() {
    let ms = Duration::from_millis;
    let entries = [entry_of(1, Some(ms(20))), entry_of(2, Some(ms(32)))];
    let mut steps = StepsAhead::new(PipedClock::ProgramStream, &entries, 0);
    record(&mut steps, 0, &[0, 980, 6000]).unwrap();
    record(&mut steps, 1, &[0, 500, 1000]).unwrap();

    assert!(record(&mut steps, 1, &[6057]).is_err());
}

/// The mux places each packet by the time `next_time` tells, ahead of
/// taking it. Across a step that is closed, the time told is the time of
/// the packet given
#[test]
fn a_piped_read_tells_the_time_of_the_packet_it_gives_next_across_a_step() {
    let dir = tempfile::tempdir().unwrap();
    let path = copies_of_the_fixture(dir.path(), &[Duration::ZERO, Duration::from_secs(6)]);
    let job = program_stream_job(path, &[1]);
    let Source::Remuxed(remuxing) = &job.sources[0] else {
        unreachable!();
    };
    let asked = [AskedOfPipe {
        stream: 1,
        label: "1",
    }];
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let mut file = PipedFile::open(&testing::ffmpeg(), remuxing, &asked, 0, &watch).unwrap();

    let mut given = Vec::new();
    while let Some(told) = file.next_time().unwrap() {
        let (_, packet) = file.next_packet().unwrap().unwrap();
        assert_eq!(told, packet.time);
        given.push(packet.time);
    }
    // the copy follows the fixture, where the file has it 6 s later
    let half = given.len() / 2;
    assert!(given[half] < Duration::from_secs(2), "{:?}", given[half]);
}
