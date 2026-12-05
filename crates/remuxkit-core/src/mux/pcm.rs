use std::time::Duration;

use muxkit::Packet;

/// How long a block of PCM lasts. An MP4 file may hold a track's PCM in
/// chunks of any length, and a whole track in one. ffmpeg's pipe gives a
/// WAV file's PCM in packets of 4096 samples [measured]. mkvmerge writes
/// PCM in packets of 40 ms (`src/output/p_pcm.cpp:41-42`)
pub(super) const PCM_BLOCK: Duration = Duration::from_millis(40);

/// The nanoseconds of a second
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// How far a track's first PCM may lie after 0 for the count of its samples
/// to start at 0, as mkvmerge counts (`src/output/p_pcm.cpp`)
const COUNTED_FROM_0_WITHIN: Duration = Duration::from_millis(1);

/// How far the time of later PCM may lie from the end of the PCM before it
/// for the count of samples to go on. mkvmerge counts on where the source's
/// time lies 1 ms or less from its count, and counts anew from PCM further
/// off (`src/output/p_pcm.cpp`) [measured]. ffmpeg's stream rounds a time
/// to a whole millisecond, so a time 1 ms off in the source lies up to
/// 1.5 ms off in it
const COUNTED_ON_WITHIN: Duration = Duration::from_micros(1500);

/// How far the pipe's next packet may lie past the end of the blocks a
/// track of PCM has given, while the PCM the track holds waits for a whole
/// block. ffmpeg's stream holds its packets in the order of their decode
/// times. A picture's time lies a few frames after its decode time
const HELD_BEHIND_AT_MOST: Duration = Duration::from_secs(1);

/// A track's PCM cut into blocks of `PCM_BLOCK`, counted from the track's
/// start, as mkvmerge cuts it. The last block holds what is left
#[derive(Debug)]
pub(super) struct PcmBlocks {
    /// The bytes of one sample of every channel
    sample_bytes: usize,
    /// The samples of each channel that a block holds
    block_samples: u64,
    rate: u64,
    /// The samples of each channel in the blocks given
    given: u64,
    /// The PCM that has come and is not given yet
    held: Vec<u8>,
    /// The bytes of the block given last. They leave `held` with the next
    /// call that changes it
    given_bytes: usize,
    /// Whether a time of the track's PCM was taken (`time_next`)
    timed: bool,
    /// Whether the PCM held goes out as a short block (`end_held_behind`)
    ended_short: bool,
    /// The bytes of the PCM taken next that lie over the PCM taken before.
    /// They are left out
    overlapping_bytes: usize,
    /// The packets of PCM that lay over the PCM taken before them, and the
    /// time of the first. Each is told once (`take_overlaps`)
    overlaps: Option<(u64, Duration)>,
    /// The bytes of PCM that `take` left out since the overlaps were last
    /// told
    bytes_left_out: u64,
}

/// The PCM that lay over the PCM taken before it, as `PcmBlocks::take_overlaps`
/// tells it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Overlaps {
    /// The packets that lay over the PCM before them
    pub(super) packets: u64,
    /// The time of the first of them
    pub(super) first: Duration,
    /// How long the samples left out of them last, in all
    pub(super) left_out: Duration,
}

impl PcmBlocks {
    /// The blocks of PCM at `rate` whose sample of every channel takes
    /// `sample_bytes`. `None` where a block would hold no sample
    pub(super) fn new(rate: u64, sample_bytes: usize) -> Option<PcmBlocks> {
        let millis = PCM_BLOCK.as_millis() as u64;
        let block_samples = rate * millis / 1000;

        (block_samples > 0 && sample_bytes > 0).then_some(PcmBlocks {
            sample_bytes,
            block_samples,
            rate,
            given: 0,
            held: Vec::new(),
            given_bytes: 0,
            timed: false,
            ended_short: false,
            overlapping_bytes: 0,
            overlaps: None,
            bytes_left_out: 0,
        })
    }

    /// Gives the PCM held as a short block next, where `time`, the time of
    /// the pipe's next packet, lies more than a second past the end of the
    /// blocks given. A track that ends before the file does then has its
    /// last block near its place. mkvmerge writes it in place [measured].
    /// PCM of the track that comes later starts a block of its own
    pub(super) fn end_held_behind(&mut self, time: Duration) {
        let ends = Duration::from_nanos(self.nanos(self.given));
        let holds = self.held.len() - self.given_bytes >= self.sample_bytes;
        self.ended_short |= holds && time > ends + HELD_BEHIND_AT_MOST;
    }

    /// Gives the PCM held as a short block next, where `time`, the time of
    /// the track's next PCM, lies more than `COUNTED_ON_WITHIN` after the
    /// end of the PCM held. That PCM then counts anew (`time_next`). Gives
    /// whether the block ends so. mkvmerge ends the block before a gap so
    /// [measured]
    pub(super) fn end_before_a_gap(&mut self, time: Duration) -> bool {
        let held = (self.held.len() - self.given_bytes) / self.sample_bytes;
        let ends = Duration::from_nanos(self.nanos(self.given + held as u64));
        let gap = self.timed && held > 0 && time > ends + COUNTED_ON_WITHIN;
        self.ended_short |= gap;

        gap
    }

    /// Takes `time` as the start of the PCM that `take` takes next.
    ///
    /// PCM that comes where none is held starts the count of the track's
    /// samples at `time` where `time` lies off the end of the blocks given:
    /// by more than 1 ms for the track's first PCM, and after a gap by more
    /// than `COUNTED_ON_WITHIN`. mkvmerge counts so. It takes the samples of
    /// `time`, cut down to a whole one, and starts each block from them
    /// (`src/output/p_pcm.cpp`).
    ///
    /// Other PCM goes on with the count. So does PCM that follows a gap
    /// while PCM is held. The read ends the PCM held ahead of a gap first
    /// (`end_before_a_gap`).
    ///
    /// PCM that starts more than `COUNTED_ON_WITHIN` before the end of the
    /// PCM taken before it lies over that PCM. The samples that lie over it
    /// are left out of what `take` takes next, to the nearest whole sample.
    /// The rest of it goes on with the count, where it belongs. PCM that
    /// lies whole over the PCM before it is left out whole. mkvmerge counts
    /// anew from such PCM, and writes blocks over the blocks before them
    /// [measured, mkvmerge v100]
    pub(super) fn time_next(&mut self, time: Duration) {
        let held = ((self.held.len() - self.given_bytes) / self.sample_bytes) as u64;
        let ends = Duration::from_nanos(self.nanos(self.given + held));
        let off = time.abs_diff(ends);
        let first = !self.timed;
        self.timed = true;
        self.overlapping_bytes = 0;
        let within = match first {
            true => COUNTED_FROM_0_WITHIN,
            false => COUNTED_ON_WITHIN,
        };
        if off <= within || (!first && held > 0 && time > ends) {
            return;
        }
        if !first && time < ends {
            let nanos = u128::from(NANOS_PER_SECOND);
            let samples = (off.as_nanos() * u128::from(self.rate) + nanos / 2) / nanos;
            let samples = usize::try_from(samples).unwrap_or(usize::MAX);
            self.overlapping_bytes = samples.saturating_mul(self.sample_bytes);
            let (packets, _) = self.overlaps.get_or_insert((0, time));
            *packets += 1;
            return;
        }

        let nanos = u128::from(NANOS_PER_SECOND);
        self.given = (time.as_nanos() * u128::from(self.rate) / nanos) as u64;
    }

    /// The packets of PCM that lay over the PCM before them since the last
    /// call, the time of the first, and how long the samples that `take`
    /// left out of them last. `None` where none did
    pub(super) fn take_overlaps(&mut self) -> Option<Overlaps> {
        let (packets, first) = self.overlaps.take()?;
        let samples = std::mem::take(&mut self.bytes_left_out) / self.sample_bytes as u64;

        Some(Overlaps {
            packets,
            first,
            left_out: Duration::from_nanos(self.nanos(samples)),
        })
    }

    /// `samples` of each channel in nanoseconds, cut down to a whole one
    fn nanos(&self, samples: u64) -> u64 {
        (u128::from(samples) * u128::from(NANOS_PER_SECOND) / u128::from(self.rate)) as u64
    }

    /// How long a whole block lasts, in nanoseconds, cut down to a whole one
    pub(super) fn block_nanos(&self) -> u64 {
        self.nanos(self.block_samples)
    }

    /// Takes `pcm`, which follows what came before. Its bytes that lie over
    /// the PCM taken before are left out (`time_next`)
    pub(super) fn take(&mut self, pcm: &[u8]) {
        self.held.drain(..self.given_bytes);
        self.given_bytes = 0;
        let left_out = self.overlapping_bytes.min(pcm.len());
        self.overlapping_bytes -= left_out;
        self.bytes_left_out += left_out as u64;
        self.held.extend_from_slice(&pcm[left_out..]);
    }

    /// The bytes of the next block: a whole block, or at `the_end` what is
    /// left. A part of a sample that the PCM ends with is kept, as mkvmerge
    /// keeps it [measured]. 0 while the block is not whole
    fn next_bytes(&self, the_end: bool) -> usize {
        let held = self.held.len() - self.given_bytes;
        let block = self.block_samples as usize * self.sample_bytes;
        match held >= block {
            true => block,
            false if the_end || self.ended_short => held,
            false => 0,
        }
    }

    /// Where the next block starts, where it is there to give. `the_end`
    /// says that no more PCM comes
    pub(super) fn next_time(&self, the_end: bool) -> Option<Duration> {
        let time = Duration::from_nanos(self.nanos(self.given));

        (self.next_bytes(the_end) > 0).then_some(time)
    }

    /// The next block, where it is there to give: at its start, lasting
    /// its samples
    pub(super) fn next_block(&mut self, the_end: bool) -> Option<Packet<'_>> {
        let bytes = self.next_bytes(the_end);
        if bytes == 0 {
            return None;
        }

        self.held.drain(..self.given_bytes);
        self.given_bytes = bytes;
        self.ended_short = false;
        let samples = (bytes / self.sample_bytes) as u64;
        let time = Duration::from_nanos(self.nanos(self.given));
        self.given += samples;
        let mut packet = Packet::new(time, &self.held[..bytes]);
        packet.keyframe = true;
        packet.duration = Some(Duration::from_nanos(self.nanos(samples)));

        Some(packet)
    }
}
