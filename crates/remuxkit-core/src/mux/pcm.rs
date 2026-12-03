use std::time::Duration;

use muxkit::Packet;

/// How long a block of PCM lasts. An MP4 file may hold a track's PCM in
/// chunks of any length, and a whole track in one. ffmpeg's pipe gives a
/// WAV file's PCM in packets of 4096 samples [measured]. mkvmerge writes
/// PCM in packets of 40 ms (`src/output/p_pcm.cpp:41-42`)
pub(super) const PCM_BLOCK: Duration = Duration::from_millis(40);

/// The nanoseconds of a second
const NANOS_PER_SECOND: u64 = 1_000_000_000;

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

    /// Takes `pcm`, which follows what came before
    pub(super) fn take(&mut self, pcm: &[u8]) {
        self.held.drain(..self.given_bytes);
        self.given_bytes = 0;
        self.held.extend_from_slice(pcm);
    }

    /// The bytes of the next block: a whole block, or at `the_end` what is
    /// left. 0 while the block is not whole
    fn next_bytes(&self, the_end: bool) -> usize {
        let held = self.held.len() - self.given_bytes;
        let block = self.block_samples as usize * self.sample_bytes;
        match held >= block {
            true => block,
            false if the_end => held - held % self.sample_bytes,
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
        let samples = (bytes / self.sample_bytes) as u64;
        let time = Duration::from_nanos(self.nanos(self.given));
        self.given += samples;
        let mut packet = Packet::new(time, &self.held[..bytes]);
        packet.keyframe = true;
        packet.duration = Some(Duration::from_nanos(self.nanos(samples)));

        Some(packet)
    }
}
