//! Where blocks of PCM start, held against mkvmerge's count of a track's
//! samples (`src/output/p_pcm.cpp`): from the samples of the track's first
//! time, cut down to a whole one, where that time lies more than 1 ms after
//! 0

use std::time::Duration;

use super::pcm::PcmBlocks;

/// The start of the first block of 40 ms of stereo PCM of 16 bits at 48
/// kHz, whose first PCM lies at `first`
fn first_block_at(first: Duration) -> Option<Duration> {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(first).unwrap();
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

/// PCM that follows within half a millisecond of where the PCM before it
/// ends goes on with the count. ffmpeg's whole milliseconds put a time no
/// further off. PCM further off is a gap, which is reported with how far
/// off it lies
#[test]
fn later_pcm_more_than_half_a_millisecond_from_the_end_of_the_pcm_before_is_a_gap() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.time_next(Duration::ZERO).unwrap();
    blocks.take(&[0; 480 * 4]);
    // 480 samples end at 10 ms
    assert_eq!(blocks.time_next(Duration::from_micros(10_500)), Ok(()));
    blocks.take(&[0; 480 * 4]);

    let off = blocks.time_next(Duration::from_micros(20_600));
    assert_eq!(off, Err(Duration::from_micros(600)));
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
    blocks.time_next(Duration::ZERO).unwrap();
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

    blocks.time_next(Duration::from_millis(50)).unwrap();
    blocks.take(&[0; 480 * 4]);
    assert!(blocks.next_block(false).is_none());
}

/// A track that holds no PCM yet, such as one that starts late, has no
/// block to end. Its first PCM waits to be a whole block
#[test]
fn a_track_that_holds_no_pcm_has_no_short_block() {
    let mut blocks = PcmBlocks::new(48_000, 4).unwrap();
    blocks.end_held_behind(Duration::from_secs(5));
    blocks.time_next(Duration::from_secs(6)).unwrap();
    blocks.take(&[0; 480 * 4]);

    assert!(blocks.next_block(false).is_none());
}
