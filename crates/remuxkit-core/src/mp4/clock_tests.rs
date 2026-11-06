use std::io::Cursor;

use super::clock::{
    CarryEditRefusal, Move, Packing, TimedBlock, TrackClock, millis_of_nearest_tick,
    nanos_of_nearest_tick, truncated_nanos,
};
use super::edits::EditRefusal;
use super::movie::{Movie, Refusal};
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Sample, Mp4Track, hvcc, mp4_box, sound_entry, visual_entry,
};

/// The frame each sample of `video` shows, in decode order. A P-frame
/// comes before the two B-frames it ends
const SHOWN: [i32; 10] = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8];

/// A tick of 24000 a second, as nanoseconds round it
const TICK_1001: i64 = 41_708_333;

fn movie(file: &Mp4File) -> Movie {
    Movie::read(&mut Cursor::new(file.bytes())).unwrap()
}

/// Ten frames of B-frames at 24000/1001 a second, each presented a frame
/// late. Sync samples are the first and the eighth. `edits` is the edit
/// list
fn video(edits: Option<Vec<Mp4Edit>>) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);
    let samples = (SHOWN.iter().enumerate())
        .map(|(n, &shown)| Mp4Sample {
            composition_offset: (shown + 1 - n as i32) * 1001,
            sync: n == 0 || n == 7,
            ..Mp4Sample::new(&[n as u8; 3], 1001)
        })
        .collect();
    let mut track = Mp4Track::new(1, b"vide", entry, 24000, samples);
    track.edits = edits;

    track
}

/// Twelve AAC frames at 48 kHz, their priming taken out by `edits`
fn audio(edits: Option<Vec<Mp4Edit>>) -> Mp4Track {
    let entry = sound_entry(b"mp4a", 0, 2, 16, 48000, &[]);
    let samples = (0..12).map(|n| Mp4Sample::new(&[n; 5], 1024)).collect();
    let mut track = Mp4Track::new(2, b"soun", entry, 48000, samples);
    track.edits = edits;

    track
}

fn clock(movie: &Movie, track: usize) -> TrackClock<'_> {
    TrackClock::of(&movie.tracks[track], movie.timescale, Packing::Samples).unwrap()
}

fn times(clock: &TrackClock, moved: Move) -> Vec<i64> {
    clock.blocks(moved).map(|block| block.time).collect()
}

/// Where each sample of `video` is presented, in nanoseconds
fn presented() -> Vec<i64> {
    (0..10)
        .map(|n: i32| {
            let offset = (SHOWN[n as usize] + 1 - n) * 1001;
            truncated_nanos((n * 1001).into(), 24000) + truncated_nanos(offset.into(), 24000)
        })
        .collect()
}

#[test]
fn ticks_become_nanoseconds_rounded_toward_zero() {
    assert_eq!(truncated_nanos(1, 3), 333_333_333);
    assert_eq!(truncated_nanos(-1, 3), -333_333_333);
    assert_eq!(truncated_nanos(1001, 24000), TICK_1001);
    assert_eq!(truncated_nanos(i128::MAX, 1), i64::MAX);
}

#[test]
fn a_decode_time_and_a_composition_offset_each_turn_to_nanoseconds() {
    let mut track = video(None);
    track.timescale = 7;
    track.samples.truncate(1);
    track.samples[0].composition_offset = 2;
    track.samples.insert(0, Mp4Sample::new(&[9], 3));
    let read = movie(&Mp4File::new(vec![track]));

    // 3/7 s and 2/7 s, each rounded down, not 5/7 s
    let blocks: Vec<TimedBlock> = clock(&read, 0).blocks(Move::default()).collect();
    assert_eq!(blocks[1].time, 428_571_428 + 285_714_285);
    assert_eq!(blocks[0].duration, 428_571_428);
}

#[test]
fn without_an_edit_list_the_times_stay() {
    let read = movie(&Mp4File::new(vec![video(None)]));
    let clock = clock(&read, 0);

    assert_eq!(times(&clock, Move::default()), presented());
    assert_eq!(clock.start(), Some(TICK_1001));
    // the frame shown last lasts a frame
    let last_shown = presented().into_iter().max().unwrap();
    assert_eq!(clock.end(), Some(last_shown + TICK_1001));
    assert_eq!((clock.block_count(), clock.bytes()), (10, 30));
    let keyframes: Vec<bool> = clock.blocks(Move::default()).map(|b| b.keyframe).collect();
    assert_eq!(
        keyframes,
        (0..10).map(|n| n == 0 || n == 7).collect::<Vec<_>>()
    );
}

#[test]
fn one_media_edit_moves_every_time_back_and_trims_nothing() {
    // the edit ends after two frames, which is not read
    let edits = vec![Mp4Edit::new(80, 2002)];
    let read = movie(&Mp4File::new(vec![video(Some(edits))]));
    let clock = clock(&read, 0);

    let shift = truncated_nanos(2002, 24000);
    let expected: Vec<i64> = presented().iter().map(|time| time - shift).collect();
    assert_eq!(times(&clock, Move::default()), expected);
    assert_eq!(clock.block_count(), 10);
    // the first frame lands 41 ms before 0
    assert_eq!(clock.start(), Some(TICK_1001 - shift));
    // the frames past the edit's end are kept
    let last_shown = presented().into_iter().max().unwrap();
    assert_eq!(clock.end(), Some(last_shown + TICK_1001 - shift));
}

#[test]
fn an_empty_edit_delays_the_frames_from_the_sync_sample_before_the_media_time() {
    // the media from the frame shown fifth, for 200 ms, after 500 ms
    let edits = vec![Mp4Edit::new(500, -1), Mp4Edit::new(200, 5 * 1001)];
    let read = movie(&Mp4File::new(vec![video(Some(edits))]));
    let delayed = clock(&read, 0);

    // the frames from the sync sample ahead of the media time, up to the
    // first in decode order shown after the edit's end
    let shift = 500_000_000 - truncated_nanos(5 * 1001, 24000);
    let expected: Vec<i64> = presented()[..7].iter().map(|time| time + shift).collect();
    assert_eq!(times(&delayed, Move::default()), expected);
    assert_eq!(delayed.block_count(), 7);
    // the first frame lands before the empty edit ends
    assert_eq!(delayed.start(), Some(TICK_1001 + shift));

    // a media time past the second sync sample keeps from there. A
    // duration of 0 runs to the last frame
    let edits = vec![Mp4Edit::new(500, -1), Mp4Edit::new(0, 9 * 1001)];
    let read = movie(&Mp4File::new(vec![video(Some(edits))]));
    let delayed = clock(&read, 0);
    assert_eq!(delayed.block_count(), 3);
    let first = delayed.blocks(Move::default()).next().unwrap();
    assert_eq!(
        first.time,
        presented()[7] + 500_000_000 - truncated_nanos(9 * 1001, 24000)
    );
}

/// mkvmerge's copy holds no block of a sample of no bytes. Every other
/// block keeps its time and its key. The empty sample's time counts in the
/// start, as in mkvmerge's move, and its number in `stss`
#[test]
fn a_sample_of_no_bytes_makes_no_block() {
    let mut track = video(None);
    // the frame shown first, and the last before the second sync sample
    track.samples[0].bytes.clear();
    track.samples[6].bytes.clear();
    let read = movie(&Mp4File::new(vec![track]));
    let whole = clock(&read, 0);

    let blocks: Vec<TimedBlock> = whole.blocks(Move::default()).collect();
    let kept = |n: &usize| *n != 0 && *n != 6;
    let expected: Vec<i64> = (0..10).filter(kept).map(|n| presented()[n]).collect();
    assert_eq!(blocks.iter().map(|b| b.time).collect::<Vec<_>>(), expected);
    let keyframes: Vec<bool> = blocks.iter().map(|block| block.keyframe).collect();
    let sync: Vec<bool> = (0..10).filter(kept).map(|n| n == 7).collect();
    assert_eq!(keyframes, sync);
    assert_eq!((whole.block_count(), whole.bytes()), (8, 24));
    assert_eq!(whole.start(), Some(TICK_1001));

    // the edit keeps from the second sync sample, past the empty sample
    let edits = vec![Mp4Edit::new(500, -1), Mp4Edit::new(0, 9 * 1001)];
    let mut track = video(Some(edits));
    track.samples[8].bytes.clear();
    let read = movie(&Mp4File::new(vec![track]));
    let delayed = clock(&read, 0);
    assert_eq!(delayed.block_count(), 2);
    let shift = 500_000_000 - truncated_nanos(9 * 1001, 24000);
    let expected = [presented()[7] + shift, presented()[9] + shift];
    assert_eq!(times(&delayed, Move::default()), expected);
}

#[test]
fn the_first_kept_block_past_the_first_sample_has_its_middle_in_the_media() {
    let past_a_sync_sample = vec![Mp4Edit::new(500, -1), Mp4Edit::new(0, 9 * 1001)];
    let read = movie(&Mp4File::new(vec![video(Some(past_a_sync_sample))]));
    let middle = clock(&read, 0).first_block_middle_in_media();
    assert_eq!(middle, Some(presented()[7] + TICK_1001 / 2));

    // the first sample is kept
    let before_a_sync_sample = vec![Mp4Edit::new(500, -1), Mp4Edit::new(0, 5 * 1001)];
    let one_media_edit = vec![Mp4Edit::new(80, 9 * 1001)];
    for edits in [None, Some(before_a_sync_sample), Some(one_media_edit)] {
        let read = movie(&Mp4File::new(vec![video(edits)]));
        assert_eq!(clock(&read, 0).first_block_middle_in_media(), None);
    }
}

#[test]
fn an_edit_that_keeps_no_frame_leaves_every_time_as_it_is() {
    let past_the_media = vec![Mp4Edit::new(500, -1), Mp4Edit::new(100, 100_000)];
    let read = movie(&Mp4File::new(vec![video(Some(past_the_media))]));
    assert_eq!(times(&clock(&read, 0), Move::default()), presented());

    // every frame ends before 0
    let mut early = video(Some(vec![Mp4Edit::new(100, 0)]));
    for sample in &mut early.samples {
        sample.composition_offset -= 30_000;
    }

    let read = movie(&Mp4File::new(vec![early]));
    let unedited = clock(&read, 0);
    assert_eq!(unedited.block_count(), 10);
    assert_eq!(
        unedited.start(),
        Some(truncated_nanos(1001 - 30_000, 24000))
    );
}

#[test]
fn a_refused_track_has_no_clock() {
    let edits = vec![Mp4Edit::new(100, 0), Mp4Edit::new(100, 2002)];
    let read = movie(&Mp4File::new(vec![video(Some(edits))]));
    let refused = TrackClock::of(&read.tracks[0], read.timescale, Packing::Samples);
    let expected = Refusal::Edits(EditRefusal::SeveralMediaEdits(2));
    assert_eq!(refused.unwrap_err(), expected);
}

#[test]
fn the_move_brings_the_earliest_time_of_its_tracks_to_0() {
    // the audio's priming of 1024 samples as one media edit, as ffmpeg
    // writes it
    let file = Mp4File::new(vec![
        video(Some(vec![Mp4Edit::new(417, 1001)])),
        audio(Some(vec![Mp4Edit::new(256, 1024)])),
    ]);
    let read = movie(&file);
    let (video, audio) = (clock(&read, 0), clock(&read, 1));
    assert_eq!(audio.start(), Some(-21_333_333));
    assert_eq!(video.start(), Some(0));

    let moved = Move::of([&video, &audio]);
    assert_eq!(moved, Move { nanos: 21_333_333 });
    // mkvmerge puts the video's first frame at 21 ms
    assert_eq!(times(&video, moved)[0], 21_333_333);
    assert_eq!(times(&audio, moved)[..3], [0, 21_333_333, 42_666_666]);

    assert_eq!(Move::of([&video]), Move::default());
    assert_eq!(Move::of(std::iter::empty()), Move::default());
}

#[test]
fn pcm_chunks_become_blocks_timed_by_their_first_sample() {
    let entry = sound_entry(b"twos", 0, 2, 16, 48000, &[]);
    let samples = (0..11).map(|n| Mp4Sample::new(&[n; 4], 1)).collect();
    let mut track = Mp4Track::new(1, b"soun", entry, 48000, samples);
    track.constant_size = true;
    track.chunk_sizes = vec![4];
    track.edits = Some(vec![Mp4Edit::new(1, 2)]);
    let read = movie(&Mp4File::new(vec![track]));

    let packing = Packing::Chunks { sample_bytes: 4 };
    let clock = TrackClock::of(&read.tracks[0], read.timescale, packing).unwrap();
    let blocks: Vec<TimedBlock> = clock.blocks(Move::default()).collect();
    let sizes: Vec<u64> = blocks.iter().map(|block| block.size).collect();
    assert_eq!(sizes, [16, 16, 12]);
    let times: Vec<i64> = blocks.iter().map(|block| block.time).collect();
    let tick = |samples: i128| truncated_nanos(samples, 48000);
    assert_eq!(times, [-tick(2), tick(4) - tick(2), tick(8) - tick(2)]);
    assert_eq!(blocks[1].duration, tick(4) as u64);
    assert_eq!(blocks[1].offset, blocks[0].offset + 16);
    assert_eq!((clock.block_count(), clock.bytes()), (3, 44));
}

#[test]
fn the_carry_takes_no_edit_and_one_from_the_first_frame_past_the_last() {
    let refusal = |edits: Option<Vec<Mp4Edit>>| {
        let read = movie(&Mp4File::new(vec![video(edits)]));
        clock(&read, 0).carry_edit_refusal()
    };
    // the frames are presented from 1001 to 11011 ticks, 458.8 ms
    let first = 1001;

    assert_eq!(refusal(None), None);
    assert_eq!(refusal(Some(vec![Mp4Edit::new(417, first)])), None);
    // a duration rounded to the millisecond may end inside the last frame
    assert_eq!(refusal(Some(vec![Mp4Edit::new(416, first)])), None);

    // a lossless cut, and a media time ahead of the first frame
    let cut = Some(vec![Mp4Edit::new(300, first + 2002)]);
    assert_eq!(refusal(cut), Some(CarryEditRefusal::MovedStart));
    assert_eq!(
        refusal(Some(vec![Mp4Edit::new(500, 0)])),
        Some(CarryEditRefusal::MovedStart)
    );
    // an end trim, and a duration of 0
    let trimmed = Some(vec![Mp4Edit::new(200, first)]);
    assert_eq!(refusal(trimmed), Some(CarryEditRefusal::TrimmedEnd));
    assert_eq!(
        refusal(Some(vec![Mp4Edit::new(0, first)])),
        Some(CarryEditRefusal::TrimmedEnd)
    );
    let delayed = Some(vec![Mp4Edit::new(100, -1), Mp4Edit::new(417, first)]);
    assert_eq!(refusal(delayed), Some(CarryEditRefusal::EmptyEdit));
}

/// ffmpeg takes a file's start in microseconds off a track at the nearest
/// tick, a half away from 0. It rounds a time in ticks to the nearest
/// millisecond, a half up. A time on the reader's clock a nanosecond or two
/// off its tick takes that tick
#[test]
fn ffmpeg_counts_a_time_in_whole_ticks() {
    // 83,417 µs is 2,002.008 ticks of 24000
    assert_eq!(nanos_of_nearest_tick(83_417, 24_000), 2 * TICK_1001);
    assert_eq!(nanos_of_nearest_tick(-83_417, 24_000), -2 * TICK_1001);
    // a microsecond at 500,000 ticks a second is half a tick
    assert_eq!(nanos_of_nearest_tick(1, 500_000), 2_000);
    assert_eq!(nanos_of_nearest_tick(-1, 500_000), -2_000);

    // 12,012 ticks of 24000 are 500.5 ms
    for nanos in [500_499_998, 500_499_999, 500_500_000, 500_500_001] {
        assert_eq!(millis_of_nearest_tick(nanos, 24_000), 501, "{nanos}");
    }
    // 12,011 ticks are 500.458 ms
    assert_eq!(millis_of_nearest_tick(500_458_333, 24_000), 500);
    // a time on a millisecond's clock keeps it
    assert_eq!(millis_of_nearest_tick(41_000_000, 1_000), 41);
}
