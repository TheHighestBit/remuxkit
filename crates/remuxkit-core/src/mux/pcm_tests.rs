//! Where blocks of PCM start, held against mkvmerge's count of a track's
//! samples (`src/output/p_pcm.cpp`): from the samples of the track's first
//! time, cut down to a whole one, where that time lies more than 1 ms after
//! 0

use std::time::Duration;

use super::pcm::{Overlaps, PcmBlocks};

/// The start of the first block of 40 ms of stereo PCM of 16 bits at 48
/// kHz, whose first PCM lies at `first`
fn first_block_at(first: Duration) -> Option<Duration> {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(first);
    blocks.take(&[0; 1920 * 4]);

    blocks.next_block(false).map(|block| block.time)
}

/// 100.3 ms at 48 kHz is 4,814.4 samples. mkvmerge counts from 4,814, which
/// lie at 100,291,666 ns, cut down to a nanosecond
#[test]
fn the_first_block_of_pcm_starts_at_the_whole_samples_of_its_tracks_first_time() {
    let first = Duration::from_micros(100_300);

    assert_eq!(
        first_block_at(first),
        Some(Duration::from_nanos(100_291_666))
    );
}

/// A first time of 1 ms or less lies no more than 1 ms from 0, where the
/// count starts
#[test]
fn pcm_whose_first_time_is_1_ms_or_less_is_counted_from_0() {
    for first in [Duration::ZERO, Duration::from_millis(1)] {
        assert_eq!(first_block_at(first), Some(Duration::ZERO), "{first:?}");
    }

    let later = Duration::from_millis(1) + Duration::from_nanos(1);
    assert_eq!(first_block_at(later), Some(Duration::from_nanos(1_000_000)));
}

/// PCM of `samples` samples of 4 bytes, from sample `from` of a count of
/// samples whose every byte is the sample's number, cut to a byte
fn counted_pcm(from: usize, samples: usize) -> Vec<u8> {
    (from..from + samples).flat_map(|n| [n as u8; 4]).collect()
}

/// PCM that follows within 1.5 ms of where the PCM before it ends goes on
/// with the count. mkvmerge counts on within 1 ms of the source's time, and
/// ffmpeg's whole milliseconds put such a time up to 1.5 ms off. Here 480
/// samples end at 10 ms, and the PCM at 11.5 ms goes on from them. No PCM
/// lay over other PCM
#[test]
fn later_pcm_within_1_5_ms_counts_on() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO);
    blocks.take(&counted_pcm(0, 480));
    blocks.time_next(Duration::from_micros(11_500));
    blocks.take(&counted_pcm(480, 1440));

    let block = blocks.next_block(false).unwrap();
    assert_eq!(block.time, Duration::ZERO);
    assert!(block.frames.only() == Some(&counted_pcm(0, 1920)[..]));
    assert_eq!(blocks.take_overlaps(), None);
}

/// PCM that starts more than 1.5 ms before the end of the PCM taken before
/// it lies over that PCM. Its samples over it are left out, to the nearest
/// sample, and the rest goes on with the count, held or given. PCM that
/// lies whole over it is left out whole. The count of such packets, the
/// time of the first, and how long the samples left out last are told once.
///
/// Here 1920 samples go out as a block that ends at 40 ms. 480 samples at
/// 38 ms lie 96 samples over it, and 384 go on. A packet of 240 samples at
/// 42 ms lies whole over the 384, which end at 48 ms. 480 samples at 48 ms
/// go on. The 336 samples left out last 7 ms. At 48 kHz a sample lasts
/// 20.83 µs, and 38.4 ms lies 76.8 samples over 40 ms: 77 are left out
#[test]
fn pcm_that_lies_over_the_pcm_before_it_is_left_out_where_it_lies_over_it() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO);
    blocks.take(&counted_pcm(0, 1920));
    assert_eq!(
        blocks.next_block(false).map(|block| block.time),
        Some(Duration::ZERO)
    );

    blocks.time_next(Duration::from_millis(38));
    blocks.take(&counted_pcm(1824, 480));
    blocks.time_next(Duration::from_millis(42));
    blocks.take(&counted_pcm(2016, 240));
    blocks.time_next(Duration::from_millis(48));
    blocks.take(&counted_pcm(2304, 1536));

    let block = blocks.next_block(false).unwrap();
    assert_eq!(block.time, Duration::from_millis(40));
    let expected = [counted_pcm(1920, 384), counted_pcm(2304, 1536)].concat();
    assert!(block.frames.only() == Some(&expected[..]));
    let told = Overlaps {
        packets: 2,
        first: Duration::from_millis(38),
        left_out: Duration::from_millis(7),
    };
    assert_eq!(blocks.take_overlaps(), Some(told));
    assert_eq!(blocks.take_overlaps(), None);

    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO);
    blocks.take(&counted_pcm(0, 1920));
    blocks.next_block(false).unwrap();
    blocks.time_next(Duration::from_micros(38_400));
    blocks.take(&counted_pcm(0, 1920));
    blocks.time_next(Duration::from_micros(78_400));
    blocks.take(&counted_pcm(1920, 77));
    let block = blocks.next_block(false).unwrap();
    let expected = [counted_pcm(77, 1843), counted_pcm(1920, 77)].concat();
    assert!(block.frames.only() == Some(&expected[..]));
}

/// The track's second packet may lie over its first. Here 480 samples from
/// 0 end at 10 ms, and 480 samples at 7 ms lie 144 samples over them: 3 ms.
/// The first block holds the 480, the 336 after them, and the 1104 that
/// follow at 17 ms
#[test]
fn pcm_that_lies_over_the_tracks_first_pcm_is_left_out_where_it_lies_over_it() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO);
    blocks.take(&counted_pcm(0, 480));
    blocks.time_next(Duration::from_millis(7));
    blocks.take(&counted_pcm(336, 480));
    blocks.time_next(Duration::from_millis(17));
    blocks.take(&counted_pcm(816, 1104));

    let block = blocks.next_block(false).unwrap();
    assert_eq!(block.time, Duration::ZERO);
    assert!(block.frames.only() == Some(&counted_pcm(0, 1920)[..]));
    let told = Overlaps {
        packets: 1,
        first: Duration::from_millis(7),
        left_out: Duration::from_millis(3),
    };
    assert_eq!(blocks.take_overlaps(), Some(told));
}

/// PCM that follows more than 1.5 ms after the PCM held ends the block in
/// the making short at its count. That PCM then starts the count anew at
/// its time, cut down to a whole sample. mkvmerge writes a gap so
/// [measured]. Here one block ends at 40 ms, and 480 samples wait until
/// 50 ms
#[test]
fn pcm_after_a_gap_ends_the_block_before_it_short_and_counts_anew() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO);
    blocks.take(&[0; (1920 + 480) * 4]);
    assert_eq!(
        blocks.next_block(false).map(|block| block.time),
        Some(Duration::ZERO)
    );

    assert!(!blocks.end_before_a_gap(Duration::from_micros(51_500)));
    assert!(blocks.next_block(false).is_none());
    assert!(blocks.end_before_a_gap(Duration::from_micros(51_501)));
    let short = blocks.next_block(false).unwrap();
    assert_eq!(short.time, Duration::from_millis(40));
    assert_eq!(short.frames.only().map(<[u8]>::len), Some(480 * 4));

    // 100.3 ms is 4,814.4 samples, cut down to 4,814
    blocks.time_next(Duration::from_micros(100_300));
    blocks.take(&[0; 1920 * 4]);
    let anew = blocks.next_block(false).map(|block| block.time);
    assert_eq!(anew, Some(Duration::from_nanos(100_291_666)));
}

/// The PCM a track holds, short of a block, goes out as a short block once
/// another track's packet lies more than a second past the end of the
/// blocks given. Here one block ends at 40 ms, and 480 samples wait. A
/// packet at 1.04 s keeps them waiting, and one a nanosecond later gives
/// them at 40 ms, lasting 10 ms. PCM that follows starts a block of its
/// own, which waits to be whole
#[test]
fn held_pcm_goes_out_short_once_another_track_lies_a_second_past_it() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO);
    blocks.take(&[0; (1920 + 480) * 4]);
    let whole = blocks.next_block(false).map(|block| block.time);
    assert_eq!(whole, Some(Duration::ZERO));
    assert!(blocks.next_block(false).is_none());

    blocks.end_held_behind(Duration::from_millis(1040));
    assert!(blocks.next_block(false).is_none());
    blocks.end_held_behind(Duration::from_millis(1040) + Duration::from_nanos(1));
    let short = blocks.next_block(false).unwrap();
    assert_eq!(short.time, Duration::from_millis(40));
    assert_eq!(short.duration, Some(Duration::from_millis(10)));
    assert_eq!(short.frames.only().map(<[u8]>::len), Some(480 * 4));

    blocks.time_next(Duration::from_millis(50));
    blocks.take(&[0; 480 * 4]);
    assert!(blocks.next_block(false).is_none());
}

/// A track that holds no PCM yet, such as one that starts late, has no
/// block to end. Its first PCM waits to be a whole block
#[test]
fn a_track_that_holds_no_pcm_has_no_short_block() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.end_held_behind(Duration::from_secs(5));
    blocks.time_next(Duration::from_secs(6));
    blocks.take(&[0; 480 * 4]);

    assert!(blocks.next_block(false).is_none());
}
