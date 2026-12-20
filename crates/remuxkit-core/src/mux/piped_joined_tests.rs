//! Program streams whose clock jumps, through ffmpeg's pipe and the muxer.
//! Each is joined of copies of a program stream, with their times moved by
//! the test. A copy's blocks lie in the file at the times of the blocks they
//! copy, moved as the test moved them. The output has the first part at the
//! times ffmpeg's stream gives it. The expected times after a jump come from
//! those by hand: each block after the jump lies at its file time less the
//! jump's length. The length is the shortest own step of the tracks. A
//! track's own step is the time of its first block after the jump, less the
//! end of its last block before it

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::piped::PipedFile;
use super::piped_clock_tests::{time_of, write_time};
use super::piped_picture_tests::fixture_in;
use super::piped_tests::{ac3_frames, packets, piped_job};
use super::remuxing::AskedOfPipe;
use super::tests::run;
use super::{Mux, MuxError, PipedClock, Source};
use crate::testing::{self, DVD_AC3, PS_PRIVATE_STREAM_1, PsStream, TsUnit, mpeg_ps};
use crate::watched::Watch;

/// The ticks of a second of a program stream's times
const TICKS_PER_SECOND: u64 = 90_000;

/// The ticks of 90 kHz that a frame of AC-3 at 48 kHz lasts: 1536 samples
const AC3_FRAME_TICKS: u64 = 2880;

/// The `stream_id` of the first video stream (ISO/IEC 13818-1, table 2-22)
const VIDEO_STREAM: u8 = 0xE0;

/// The fixture's tracks: MPEG-2 of 25 frames a second, AC-3 and MPEG audio
/// layer II at 48 kHz. What a frame of each lasts: 40, 32 and 24 ms
const FIXTURE_FRAMES: [Duration; 3] = [
    Duration::from_millis(40),
    Duration::from_millis(32),
    Duration::from_millis(24),
];

/// What a copy of the fixture holds: by a PES packet's `stream_id`, how
/// many ticks of 90 kHz its times are moved later. `None` leaves the packet
/// out
type Copy<'a> = &'a dyn Fn(u8) -> Option<u64>;

/// `millis` milliseconds
fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The ticks of 90 kHz of `time`
fn ticks(time: Duration) -> u64 {
    time.as_millis() as u64 * TICKS_PER_SECOND / 1000
}

/// `vob`, a program stream, with the PTS and the DTS of each PES packet
/// moved later by what `copy` gives its `stream_id`, and each packet it
/// gives `None` left out. Each pack header is kept. A pack header's
/// stuffing length is the low three bits of its 14th byte (ISO/IEC
/// 13818-1, 2.5.3). A PES header's second flags byte starts with
/// PTS_DTS_flags, and the PTS and the DTS follow its length byte (2.4.3.7).
/// The system header, the padding stream and the second private stream
/// have no PES header
fn copied(vob: &[u8], copy: Copy<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= vob.len() {
        let stream = vob[at + 3];
        let length = match stream {
            0xBA => 14 + usize::from(vob[at + 13] & 0x07),
            0xB9 => 4,
            _ => 6 + usize::from(u16::from_be_bytes([vob[at + 4], vob[at + 5]])),
        };
        let mut packet = vob[at..at + length].to_vec();
        at += length;
        if matches!(stream, 0xBA | 0xB9 | 0xBB | 0xBE | 0xBF) {
            out.extend(packet);
            continue;
        }

        let Some(moved) = copy(stream) else {
            continue;
        };
        let flags = packet[7] >> 6;
        let times = [0, 0, 1, 2][usize::from(flags)];
        for nth in 0..times {
            let time = &mut packet[9 + 5 * nth..14 + 5 * nth];
            write_time(time, time_of(time) + moved);
        }

        out.extend(packet);
    }

    out
}

/// The fixture's program stream of a second, `copies` of it joined, written
/// as `in.vob` in `dir`
fn joined(dir: &Path, copies: &[Copy<'_>]) -> PathBuf {
    let vob = std::fs::read(fixture_in(dir, "program-stream.vob")).unwrap();
    let joined: Vec<u8> = copies.iter().flat_map(|copy| copied(&vob, *copy)).collect();
    let path = dir.join("in.vob");
    std::fs::write(&path, joined).unwrap();

    path
}

/// A copy with every packet `millis` later
fn at(millis: u64) -> impl Fn(u8) -> Option<u64> {
    move |_| Some(ticks(ms(millis)))
}

/// The base of 33 bits of the SCR in the six bytes of `field` (ISO/IEC
/// 13818-1, 2.5.3.4)
fn scr_of(field: &[u8]) -> u64 {
    let byte = |at: usize| u64::from(field[at]);

    (byte(0) >> 3 & 0x07) << 30
        | (byte(0) & 0x03) << 28
        | byte(1) << 20
        | (byte(2) >> 3) << 15
        | (byte(2) & 0x03) << 13
        | byte(3) << 5
        | byte(4) >> 3
}

/// Writes `scr` into the six bytes of `field`, with its markers and its
/// extension kept
fn write_scr(field: &mut [u8], scr: u64) {
    field[0] = field[0] & 0xC4 | ((scr >> 27) & 0x38) as u8 | ((scr >> 28) & 0x03) as u8;
    field[1] = (scr >> 20) as u8;
    field[2] = field[2] & 0x04 | ((scr >> 12) & 0xF8) as u8 | ((scr >> 13) & 0x03) as u8;
    field[3] = (scr >> 5) as u8;
    field[4] = field[4] & 0x07 | ((scr << 3) & 0xF8) as u8;
}

/// `vob`, an MPEG-2 program stream, with the SCR of each pack header
/// `millis` later. The SCR lies in a pack header's bytes 4 to 9 (ISO/IEC
/// 13818-1, 2.5.3.3)
fn scr_later(mut vob: Vec<u8>, millis: u64) -> Vec<u8> {
    let mut at = 0;
    while at + 4 <= vob.len() {
        let length = match vob[at + 3] {
            0xBA => {
                let field = &mut vob[at + 4..at + 10];
                write_scr(field, scr_of(field) + ticks(ms(millis)));
                14 + usize::from(vob[at + 13] & 0x07)
            }
            0xB9 => 4,
            _ => 6 + usize::from(u16::from_be_bytes([vob[at + 4], vob[at + 5]])),
        };
        at += length;
    }

    vob
}

/// The fixture's program stream of a second, joined of `cells`, written as
/// `in.vob` in `dir`. A cell is the fixture with the times of its PES
/// packets and the SCRs of its pack headers later by the milliseconds given.
/// A DVD's cell moves both by one
pub(super) fn cells(dir: &Path, cells: &[(u64, u64)]) -> PathBuf {
    let vob = std::fs::read(fixture_in(dir, "program-stream.vob")).unwrap();
    let joined: Vec<u8> = (cells.iter())
        .flat_map(|(times, scr)| scr_later(copied(&vob, &at(*times)), *scr))
        .collect();
    let path = dir.join("in.vob");
    std::fs::write(&path, joined).unwrap();

    path
}

/// The longest span of `blocks`, the blocks of each track, whose frames
/// last as `FIXTURE_FRAMES` says: from the first block to the end of the
/// last one
fn longest_span(blocks: &[&[Duration]]) -> Duration {
    let spans = blocks.iter().zip(FIXTURE_FRAMES).map(|(blocks, frame)| {
        let (first, end) = span(blocks, frame);
        end - first
    });

    spans.max().unwrap()
}

/// Holds the output of `job`, a program stream of two parts whose clock
/// steps back `step` from the first part's start to the second's. The step
/// is written ahead, and closed as a jump: the track that ends last goes
/// straight on, and each other track pauses for its own step less the
/// length. So each track's second part lies at its first part's times,
/// later by the longest span of a track. The job is told of the step back
/// the file has: `step`, and that span
fn assert_closed_step_back(job: &Mux, warnings: &[String], step: Duration) {
    let tracks = times_of(job, 3);
    let parts = cut_into(&tracks, 2);
    let before: Vec<&[Duration]> = parts.iter().map(|parts| parts[0]).collect();
    let longest = longest_span(&before);
    for (track, parts) in parts.iter().enumerate() {
        assert_copied(track, (parts[0], parts[1]), longest, Duration::ZERO);
        assert_rises(&tracks[track], track == 0);
    }

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let said = format!("step back {:.3} s", (step + longest).as_secs_f64());
    assert!(warnings[0].contains(&said), "{said}: {warnings:?}");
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

/// The times of the blocks of each of the output's `tracks`, in the
/// output's order, to the millisecond. ffmpeg's stream counts in
/// milliseconds
fn times_of(job: &Mux, tracks: u64) -> Vec<Vec<Duration>> {
    let out = packets(job);
    let to_the_millisecond = |time: &Duration| ms(((time.as_nanos() + 500_000) / 1_000_000) as u64);
    let of_track = |number: u64| {
        let own = out.iter().filter(|(of, ..)| *of == number);
        own.map(|(_, time, _)| to_the_millisecond(time)).collect()
    };

    (1..=tracks).map(of_track).collect()
}

/// Each track's blocks of `tracks` cut into `parts` parts of as many blocks
fn cut_into<'a>(tracks: &'a [Vec<Duration>], parts: usize) -> Vec<Vec<&'a [Duration]>> {
    let cut = |blocks: &'a Vec<Duration>| {
        assert_eq!(blocks.len() % parts, 0, "{blocks:?}");
        blocks.chunks(blocks.len() / parts).collect()
    };

    tracks.iter().map(cut).collect()
}

/// The first block of `blocks`, a track's, and the end of its last block.
/// Its frames last `frame`
fn span(blocks: &[Duration], frame: Duration) -> (Duration, Duration) {
    let first = blocks.iter().min().copied().unwrap_or_default();
    let last = blocks.iter().max().copied().unwrap_or_default();

    (first, last + frame)
}

/// The shortest own step of the tracks whose blocks ahead of a jump are
/// `before`, and whose first blocks after it lie `jumps` after the first
/// blocks they copy. Each track's frames last as `frames` says
fn length_of(before: &[&[Duration]], frames: &[Duration], jumps: &[Duration]) -> Duration {
    let own = |((blocks, frame), jump): ((&&[Duration], &Duration), &Duration)| {
        let (first, end) = span(blocks, *frame);
        first + *jump - end
    };

    before.iter().zip(frames).zip(jumps).map(own).min().unwrap()
}

/// Holds `after`, the blocks after a jump of the track at `place`, to
/// `before`, the blocks they copy, each `shift` later within `within`.
///
/// Most of the fixture's pictures have no PES packet of their own that
/// states a time. ffmpeg's read with `+genpts` times such a picture by the
/// pictures after it. The last picture ahead of a jump is then timed by the
/// copy's first pictures [measured, ffmpeg n8.1]. So the picture's last
/// block before the jump is left out of the comparison
fn assert_copied(
    place: usize,
    (before, after): (&[Duration], &[Duration]),
    shift: Duration,
    within: Duration,
) {
    assert_eq!(before.len(), after.len(), "track {place}");
    let compared = before.len() - usize::from(place == 0);
    for (nth, (block, copy)) in before.iter().zip(after).take(compared).enumerate() {
        let expected = *block + shift;
        assert!(
            copy.abs_diff(expected) <= within,
            "track {place} block {nth}: {copy:?} for {expected:?}"
        );
    }
}

/// No block of `blocks`, a track's in the output's order, lies at or
/// before the one ahead of it. A picture's blocks come in the order they
/// are decoded, so the picture's are held to that in the order shown
fn assert_rises(blocks: &[Duration], picture: bool) {
    let mut shown = blocks.to_vec();
    if picture {
        shown.sort();
    }

    let falls = shown.windows(2).position(|pair| pair[1] <= pair[0]);
    assert_eq!(falls, None, "{shown:?}");
}

/// The fixture and a copy of it whose clock lies 6 s later. The sound
/// outlasts the picture, and the AC-3 ends last. Its own step closes the
/// jump, so each track's copy lies at its file time less that step: the
/// first part's time, and 6 s less the length. The MPEG audio pauses 16 ms
/// at the join. Each track keeps the sync to the others that its part
/// before the jump has
#[test]
fn a_jump_of_6_s_is_closed_by_the_track_that_ends_last() {
    let dir = tempfile::tempdir().unwrap();
    let path = joined(dir.path(), &[&at(0), &at(6000)]);
    let job = program_stream_job(path, &[0, 1, 2]);

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 3);
    let parts = cut_into(&tracks, 2);
    let before: Vec<&[Duration]> = parts.iter().map(|parts| parts[0]).collect();
    let length = length_of(&before, &FIXTURE_FRAMES, &[ms(6000); 3]);
    assert_eq!(length, ms(4976));
    for (track, parts) in parts.iter().enumerate() {
        assert_copied(
            track,
            (parts[0], parts[1]),
            ms(6000) - length,
            Duration::ZERO,
        );
        assert_rises(&tracks[track], track == 0);
    }

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for said in ["jump 4.976 s ahead", "track 2 pauses 0.016 s"] {
        assert!(warnings[0].contains(said), "{said}: {warnings:?}");
    }
}

/// The fixture, and a copy 6 s later whose sound lies 6.4 s later. After
/// the jump the picture's own step is the shortest, and it closes the jump.
/// The picture's copy follows its end. The sound's copy lies at its file
/// time less the length, and the sound pauses at the join
#[test]
fn a_jump_closed_by_the_picture_pauses_the_sound() {
    let dir = tempfile::tempdir().unwrap();
    let sound_later = |stream: u8| match stream {
        VIDEO_STREAM => Some(ticks(ms(6000))),
        _ => Some(ticks(ms(6400))),
    };
    let path = joined(dir.path(), &[&at(0), &sound_later]);
    let job = program_stream_job(path, &[0, 1, 2]);

    run(&job).unwrap();

    let tracks = times_of(&job, 3);
    let parts = cut_into(&tracks, 2);
    let before: Vec<&[Duration]> = parts.iter().map(|parts| parts[0]).collect();
    let jumps = [ms(6000), ms(6400), ms(6400)];
    let length = length_of(&before, &FIXTURE_FRAMES, &jumps);
    let (picture_first, picture_end) = span(before[0], FIXTURE_FRAMES[0]);
    assert_eq!(length, picture_first + ms(6000) - picture_end);
    assert_eq!(parts[0][1][0], picture_end);
    for (track, (parts, jump)) in parts.iter().zip(jumps).enumerate() {
        assert_copied(track, (parts[0], parts[1]), jump - length, Duration::ZERO);
    }
}

/// The fixture 30 s into the clock, then a copy of it 4 s into the clock.
/// Each pack header is kept, so the SCR steps back at the copy's first
/// pack. Each stream's decode time steps back after it
#[test]
fn a_step_back_of_26_s_is_written_ahead_and_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = joined(dir.path(), &[&at(30_000), &at(4000)]);
    let job = program_stream_job(path, &[0, 1, 2]);

    let warnings = run(&job).unwrap();

    assert_closed_step_back(&job, &warnings, ms(26_000));
}

/// The fixture 20 s into the clock, then a cell whose clock starts anew 3
/// s into the clock: its SCRs, PTSs and DTSs all lie 17 s below the first
/// cell's
#[test]
fn a_dvd_cell_whose_clock_starts_anew_is_written_ahead_and_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = cells(dir.path(), &[(20_000, 20_000), (3000, 3000)]);
    let job = program_stream_job(path, &[0, 1, 2]);

    let warnings = run(&job).unwrap();

    assert_closed_step_back(&job, &warnings, ms(17_000));
}

/// The fixture 30 s into the clock, then a copy whose times lie 4 s into
/// the clock while its SCRs run on from the first part's. A step back of
/// the times beside an SCR that runs on is not written ahead. ffmpeg's
/// stream copy changes each time of the copy that lies before the time
/// ahead of it ("Non-monotonic DTS"). The job fails at the end of ffmpeg's
/// read
#[test]
fn a_step_back_of_the_times_beside_an_scr_that_runs_on_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let path = cells(dir.path(), &[(30_000, 30_000), (4000, 31_300)]);

    match run(&program_stream_job(path, &[0, 1, 2])) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("ffmpeg changed a time"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// The fixture 100 s into the clock, then a copy whose times lie 4 s into
/// the clock while its SCRs run on, so the step back reaches ffmpeg. The
/// copy's times lie 96 s below the file's first time, more than 60 s.
/// libavformat moves them a period of the clock later, 2^33 ticks. The jump
/// in ffmpeg's stream is the period less the step back. The period is
/// 95,443,717.689 ms, and ffmpeg's stream rounds each time to the
/// millisecond. So each block after the jump lies within a millisecond of
/// its file time less the jump's length
#[test]
fn a_step_back_of_96_s_is_closed_as_a_jump() {
    let (first, copy) = (ms(100_000), ms(4000));
    let dir = tempfile::tempdir().unwrap();
    let path = cells(dir.path(), &[(100_000, 100_000), (4000, 101_300)]);
    let job = program_stream_job(path, &[0, 1, 2]);
    let period = Duration::from_nanos((1 << 33) * 1_000_000_000 / 90_000);

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 3);
    let parts = cut_into(&tracks, 2);
    let before: Vec<&[Duration]> = parts.iter().map(|parts| parts[0]).collect();
    let jump = period + copy - first;
    let length = length_of(&before, &FIXTURE_FRAMES, &[jump; 3]);
    for (track, parts) in parts.iter().enumerate() {
        assert_copied(track, (parts[0], parts[1]), jump - length, ms(1));
        assert_rises(&tracks[track], track == 0);
    }

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("step back"), "{warnings:?}");
}

/// The fixture's first two packs: its first picture and a frame of AC-3
fn first_picture(dir: &Path) -> Vec<u8> {
    let vob = std::fs::read(fixture_in(dir, "program-stream.vob")).unwrap();
    // each pack of the fixture is 2,048 bytes long
    assert_eq!(vob[2048..2052], [0, 0, 1, 0xBA]);
    assert_eq!(vob[4096..4100], [0, 0, 1, 0xBA]);

    vob[..4096].to_vec()
}

/// The fixture 20 s into the clock, then two cells of its first picture
/// alone, 3 s into the clock. The clock steps back at each cell, and the
/// picture of the second cell lies at the time of the first. Each is
/// written: the picture has the fixture's blocks and one for each cell,
/// each at a time of its own, rising in the order they are shown. The job
/// is told of two steps back
#[test]
fn cells_of_one_picture_each_are_written_one_after_another() {
    let dir = tempfile::tempdir().unwrap();
    let vob = std::fs::read(fixture_in(dir.path(), "program-stream.vob")).unwrap();
    let one = first_picture(dir.path());
    let cell = |bytes: &[u8], millis: u64| scr_later(copied(bytes, &at(millis)), millis);
    let alone = dir.path().join("alone.vob");
    std::fs::write(&alone, cell(&vob, 20_000)).unwrap();
    let alone = program_stream_job(alone, &[0, 1]);
    run(&alone).unwrap();
    let pictures_alone = times_of(&alone, 1)[0].len();
    let joined = [cell(&vob, 20_000), cell(&one, 3000), cell(&one, 3000)].concat();
    let path = dir.path().join("in.vob");
    std::fs::write(&path, joined).unwrap();
    let job = program_stream_job(path, &[0, 1]);

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 2);
    assert_eq!(tracks[0].len(), pictures_alone + 2);
    assert_rises(&tracks[0], true);
    let steps = warnings.iter().filter(|said| said.contains("step back"));
    assert_eq!(steps.count(), 2, "{warnings:?}");
}

/// The fixture, and copies of it 6 s and 20 s later. Each jump closes by
/// its own length, and the lengths add up. The AC-3 ends last in each
/// part, so each copy follows the part ahead of it at the AC-3's span
#[test]
fn two_jumps_each_close_by_the_track_that_ends_last() {
    let dir = tempfile::tempdir().unwrap();
    let path = joined(dir.path(), &[&at(0), &at(6000), &at(20_000)]);
    let job = program_stream_job(path, &[0, 1, 2]);

    let warnings = run(&job).unwrap();

    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let tracks = times_of(&job, 3);
    let parts = cut_into(&tracks, 3);
    let (ac3_first, ac3_end) = span(parts[1][0], FIXTURE_FRAMES[1]);
    let ac3_span = ac3_end - ac3_first;
    for (track, parts) in parts.iter().enumerate() {
        assert_copied(track, (parts[0], parts[1]), ac3_span, Duration::ZERO);
        assert_copied(track, (parts[1], parts[2]), ac3_span, Duration::ZERO);
    }
}

/// The fixture, and a copy 6 s later without its AC-3. The AC-3 ends before
/// the jump and has no block after it. It takes no part in the length. The
/// picture's and the MPEG audio's own steps give it, at the stream's end
#[test]
fn a_track_that_ends_before_the_jump_takes_no_part_in_its_length() {
    let dir = tempfile::tempdir().unwrap();
    let without_ac3 = |stream: u8| (stream != PS_PRIVATE_STREAM_1).then_some(ticks(ms(6000)));
    let path = joined(dir.path(), &[&at(0), &without_ac3]);
    let job = program_stream_job(path, &[0, 1, 2]);

    run(&job).unwrap();

    let tracks = times_of(&job, 3);
    assert_eq!(tracks[1].len(), 32);
    let (picture, mp2) = (cut_into(&tracks[..1], 2), cut_into(&tracks[2..], 2));
    let (picture, mp2) = (&picture[0], &mp2[0]);
    let frames = [FIXTURE_FRAMES[0], FIXTURE_FRAMES[2]];
    let length = length_of(&[picture[0], mp2[0]], &frames, &[ms(6000); 2]);
    for (track, parts) in [(0, picture), (2, mp2)] {
        assert_copied(
            track,
            (parts[0], parts[1]),
            ms(6000) - length,
            Duration::ZERO,
        );
    }
}

/// The PES packets of a stream of AC-3, a frame in each, in runs of
/// `count` frames from `start`, in ticks of 90 kHz. `frames` are the
/// frames, given in turn
fn ac3_units(frames: &[Vec<u8>], runs: &[(u64, u64)]) -> Vec<TsUnit> {
    let at =
        |&(start, count): &(u64, u64)| (0..count).map(move |nth| start + nth * AC3_FRAME_TICKS);
    let times = runs.iter().flat_map(at);
    let frame = |nth: usize| frames[nth % frames.len()].clone();

    (times.enumerate())
        .map(|(nth, time)| TsUnit::at(time, frame(nth)))
        .collect()
}

/// A program stream of two tracks of AC-3, a frame in each PES packet, in
/// the runs `first` and `second` give each track. `in.vob` in `dir`
fn two_ac3_tracks(dir: &Path, first: &[(u64, u64)], second: &[(u64, u64)]) -> PathBuf {
    let frames = ac3_frames(dir);
    let track = |sub_stream: u8, runs: &[(u64, u64)]| PsStream {
        stream_id: PS_PRIVATE_STREAM_1,
        sub_stream: Some(sub_stream),
        units: ac3_units(&frames, runs),
    };
    let path = dir.join("in.vob");
    let tracks = [track(DVD_AC3, first), track(DVD_AC3 + 1, second)];
    std::fs::write(&path, mpeg_ps(&tracks)).unwrap();

    path
}

/// A program stream of two tracks of AC-3. The first track has 32 frames
/// from 1 s, and 100 frames from 10 s. The second has `count` frames from 1
/// s, and 20 frames from 12.5 s, more than 2 s after the jump's first
/// block. `in.vob` in `dir`
fn ac3_with_a_late_track(dir: &Path, count: u64) -> PathBuf {
    let second = TICKS_PER_SECOND;
    let first = [(second, 32), (10 * second, 100)];

    two_ac3_tracks(dir, &first, &[(second, count), (125 * second / 10, 20)])
}

/// The second track's first block after the jump comes more than 2 s
/// after the jump's first block. The first track's own step closed the
/// jump: 10,000 less 2,024 ms. Where the second track ends at 2,024 ms, the
/// length puts its first block after the jump at 12,500 less 7,976 ms,
/// after its end. It pauses there, at the place the file's times give it
#[test]
fn a_track_past_the_bound_pauses_where_its_times_put_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = ac3_with_a_late_track(dir.path(), 32);
    let job = program_stream_job(path, &[0, 1]);

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 2);
    assert_eq!(tracks[0][32], ms(2024));
    assert_eq!(tracks[1][32], ms(12_500 - 7976));
    assert_eq!(tracks[1][33], ms(12_532 - 7976));
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[1].contains("a pause of 2.500 s"), "{warnings:?}");
}

/// The second track has 117 frames ahead of the jump, and ends at 4,744 ms.
/// The jump's length, 7,976 ms, would put its first block after the jump at
/// 4,524 ms, before its end. It goes straight on from its end. Against the
/// first track it then lies 220 ms later than the file's times put it
#[test]
fn a_track_past_the_bound_that_would_overlap_goes_straight_on_from_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = ac3_with_a_late_track(dir.path(), 117);
    let job = program_stream_job(path, &[0, 1]);

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 2);
    assert_eq!(tracks[0][32], ms(2024));
    assert_eq!(tracks[1][117], ms(4744));
    for blocks in &tracks {
        assert_rises(blocks, false);
    }

    assert!(warnings[1].contains("0.220 s later"), "{warnings:?}");
}

/// The mux places each packet by the time `next_time` tells, ahead of
/// taking it. Across a jump that the read holds what follows of, the time
/// told is the time of the packet given
#[test]
fn a_piped_read_tells_the_time_of_the_packet_it_gives_next_across_a_jump() {
    let dir = tempfile::tempdir().unwrap();
    let path = joined(dir.path(), &[&at(0), &at(6000)]);
    let job = program_stream_job(path, &[0, 1, 2]);
    let Source::Remuxed(remuxing) = &job.sources[0] else {
        unreachable!();
    };
    let asked: Vec<AskedOfPipe> = ["0", "1", "2"]
        .into_iter()
        .zip(0..)
        .map(|(label, stream)| AskedOfPipe { stream, label })
        .collect();
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let mut file = PipedFile::open(&testing::ffmpeg(), remuxing, &asked, 0, &watch).unwrap();

    let mut given = 0;
    while let Some(told) = file.next_time().unwrap() {
        let (_, packet) = file.next_packet().unwrap().unwrap();
        assert_eq!(told, packet.time);
        given += 1;
    }

    assert_eq!(given, 2 * (20 + 32 + 42));
}

/// Two tracks of AC-3 jump from about 2 s to 10 s. The first track's frame
/// at 10 s opens the jump. Its own step is 10,000 less its end at 1,960
/// ms, the second track's 10,000 less 2,024 ms. The read holds no more
/// than a byte after the jump, so the jump closes at the first track's
/// frame alone, by its own step. The second track's first frame after the
/// jump comes once the length is known. The length would put it before its
/// end, and it goes straight on from its end
#[test]
fn the_hold_after_a_jump_closes_at_its_bound_of_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let second = TICKS_PER_SECOND;
    let path = two_ac3_tracks(
        dir.path(),
        &[(second, 30), (10 * second, 40)],
        &[(second, 32), (10 * second, 40)],
    );
    let mut job = program_stream_job(path, &[0, 1]);
    job.most_held_bytes = 1;

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 2);
    assert_eq!(tracks[0][30], ms(1960));
    assert_eq!(tracks[1][32], ms(2024));
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("jump 8.040 s ahead"), "{warnings:?}");

    // the hold of the mux's own bound waits for the second track
    let mut job = program_stream_job(dir.path().join("in.vob"), &[0, 1]);
    job.output = dir.path().join("held.mkv");
    run(&job).unwrap();
    let tracks = times_of(&job, 2);
    assert_eq!([tracks[0][30], tracks[1][32]], [ms(2024), ms(2024)]);
}

/// The first track of AC-3 jumps from 1,960 ms to 10 s, and has 5 frames
/// after the jump. The second track ends before the jump. The file ends
/// while the read holds what follows the jump, which closes it by the
/// first track's own step. Its frames after the jump follow its end
#[test]
fn a_file_that_ends_while_a_jump_is_held_closes_it() {
    let dir = tempfile::tempdir().unwrap();
    let second = TICKS_PER_SECOND;
    let path = two_ac3_tracks(
        dir.path(),
        &[(second, 30), (10 * second, 5)],
        &[(second, 32)],
    );
    let job = program_stream_job(path, &[0, 1]);

    let warnings = run(&job).unwrap();

    let tracks = times_of(&job, 2);
    assert_eq!(tracks[0][30..], [1960, 1992, 2024, 2056, 2088].map(ms));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    // the second track has a hole at the join, so not each track goes on
    assert!(!warnings[0].contains("straight on"), "{warnings:?}");
}

/// A picture of the fixture's bare MPEG-2 stream, in the order of decoding
struct Picture {
    /// From its sequence or group header, where it has one, to the next
    /// picture's
    bytes: Vec<u8>,
    /// picture_coding_type: 1 for I, 2 for P, 3 for B (ISO/IEC 13818-2,
    /// table 6-12)
    coded_type: u8,
    /// Its place in the order shown
    shown: u64,
}

/// The pictures of `stream`, a bare MPEG-2 stream whose groups of pictures
/// each hold as many pictures in the order shown as in the order decoded.
/// A picture's place in the order shown is the place of its group's first
/// picture decoded, and its temporal_reference (ISO/IEC 13818-2, 6.3.9)
fn pictures_of(stream: &[u8]) -> Vec<Picture> {
    let codes: Vec<(usize, u8)> = (0..stream.len().saturating_sub(4))
        .filter(|at| stream[*at..*at + 3] == [0, 0, 1])
        .map(|at| (at, stream[at + 3]))
        .collect();
    let mut pictures: Vec<Picture> = Vec::new();
    let (mut from, mut group_first, mut has_a_picture) = (0, 0, false);
    for (nth, &(at, code)) in codes.iter().enumerate() {
        let starts_a_unit = matches!(code, 0xB3 | 0xB8 | 0x00);
        if starts_a_unit && has_a_picture {
            pictures.last_mut().unwrap().bytes = stream[from..at].to_vec();
            (from, has_a_picture) = (at, false);
        }
        if code == 0xB8 {
            group_first = pictures.len() as u64;
        }
        if code == 0x00 {
            let header = &stream[at + 4..at + 6];
            let temporal_reference = u64::from(header[0]) << 2 | u64::from(header[1] >> 6);
            pictures.push(Picture {
                bytes: Vec::new(),
                coded_type: (header[1] >> 3) & 0x07,
                shown: group_first + temporal_reference,
            });
            has_a_picture = true;
        }
        if nth + 1 == codes.len() && has_a_picture {
            pictures.last_mut().unwrap().bytes = stream[from..].to_vec();
        }
    }

    pictures
}

/// The PES packets of `pictures`, each in one, from `start` in ticks of 90
/// kHz. A packet states the times of a picture whose type is among
/// `timed`. A picture is decoded a frame of 25 a second after the one
/// ahead of it, and shown a frame after its place in the order shown
fn picture_units(pictures: &[Picture], start: u64, timed: &[u8]) -> Vec<TsUnit> {
    let frame = TICKS_PER_SECOND / 25;

    (pictures.iter().zip(0..))
        .map(|(picture, decoded)| {
            let stated = timed.contains(&picture.coded_type);
            TsUnit {
                pts: stated.then_some(start + (picture.shown + 1) * frame),
                dts: stated.then_some(start + decoded * frame),
                bytes: picture.bytes.clone(),
            }
        })
        .collect()
}

/// 22 pictures of the fixture's bare MPEG-2 stream, from 1 s, and AC-3 of
/// 30 frames from 1 s, then the same 6 s later. The pictures' PES packets
/// state times on the picture types `timed`. In the order decoded the
/// pictures end with a P picture and two B pictures shown ahead of it.
/// `in.vob` in `dir`
fn joined_pictures(dir: &Path, timed: &[u8]) -> PathBuf {
    let stream = std::fs::read(fixture_in(dir, "open-gop.m2v")).unwrap();
    let pictures = pictures_of(&stream);
    let pictures = &pictures[..22];
    let types: Vec<u8> = pictures.iter().map(|picture| picture.coded_type).collect();
    assert_eq!(types[19..], [2, 3, 3], "the pictures decoded last");
    let second = TICKS_PER_SECOND;
    let frames = ac3_frames(dir);
    let picture = PsStream {
        stream_id: VIDEO_STREAM,
        sub_stream: None,
        units: [second, 7 * second]
            .into_iter()
            .flat_map(|start| picture_units(pictures, start, timed))
            .collect(),
    };
    let sound = PsStream {
        stream_id: PS_PRIVATE_STREAM_1,
        sub_stream: Some(DVD_AC3),
        units: ac3_units(&frames, &[(second, 30), (7 * second, 30)]),
    };
    let path = dir.join("in.vob");
    std::fs::write(&path, mpeg_ps(&[picture, sound])).unwrap();

    path
}

/// A DVD's pictures state their times on I pictures alone, or on I and P
/// pictures. The pictures are shown at 1,040 to 1,880 ms, and end at 1,920
/// ms. The AC-3 ends at 1,960 ms. After the jump the pictures are shown
/// from 7,040 ms and the AC-3 starts at 7,000 ms. The own steps are 5,120
/// and 5,040 ms, and the AC-3's closes the jump. The AC-3 goes straight on
/// at 1,960 ms, and the picture after the jump is shown from 2,000 ms. The
/// B pictures shown at 1,800 and 1,840 ms keep their times. With times on
/// I pictures alone, ffmpeg times the last P picture ahead of the jump by
/// the pictures after it [measured, ffmpeg n8.1]. It lands between the B
/// pictures and the picture after the jump
#[test]
fn a_jump_where_the_pictures_state_their_times_on_some_pictures_alone_is_closed() {
    for timed in [&[1][..], &[1, 2], &[1, 2, 3]] {
        let dir = tempfile::tempdir().unwrap();
        let job = program_stream_job(joined_pictures(dir.path(), timed), &[0, 1]);

        let warnings = run(&job).unwrap();

        let tracks = times_of(&job, 2);
        let mut shown = tracks[0].clone();
        shown.sort();
        let after: Vec<Duration> = (0..22).map(|nth| ms(2000 + 40 * nth)).collect();
        assert_eq!(shown[22..], after, "{timed:?}");
        let ahead: Vec<Duration> = (0..21).map(|nth| ms(1040 + 40 * nth)).collect();
        assert_eq!(shown[..21], ahead, "{timed:?}");
        assert!(
            ms(1880) <= shown[21] && shown[21] < ms(2000),
            "{timed:?} {shown:?}"
        );
        let sound_after: Vec<Duration> = (0..30).map(|nth| ms(1960 + 32 * nth)).collect();
        assert_eq!(tracks[1][30..], sound_after, "{timed:?}");
        assert_eq!(warnings.len(), 1, "{timed:?} {warnings:?}");
        assert!(
            warnings[0].contains("jump 5.040 s ahead"),
            "{timed:?} {warnings:?}"
        );
    }
}
