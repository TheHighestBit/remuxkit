use crate::vorbis_headers::VorbisHeaders;

/// The count of a Vorbis stream's packets in an Ogg file, as mkvmerge
/// counts them. mkvmerge reads no granule position of the stream.
///
/// mkvmerge's packet 0 lies at 0 and lasts a quarter of its block. Each
/// later packet lasts a quarter of its block and of the block before it
/// (`src/output/p_vorbis.cpp`)
pub(super) struct VorbisTimes {
    headers: Box<VorbisHeaders>,
    /// The rate the stream counts its samples at, in Hz
    rate: u64,
    /// The block size of the packet counted last
    previous_block: Option<u64>,
}

impl VorbisTimes {
    pub(super) fn new(headers: Box<VorbisHeaders>) -> VorbisTimes {
        let rate = u64::from(headers.ident.audio_sample_rate);

        VorbisTimes {
            headers,
            rate,
            previous_block: None,
        }
    }

    /// The rate the stream counts its samples at, in Hz
    pub(super) fn rate(&self) -> u64 {
        self.rate
    }

    /// The samples of `packet`, as mkvmerge counts them, where the samples
    /// of the packets before it are `counted`. Fails by name for a packet
    /// whose block size does not read
    pub(super) fn count(&mut self, packet: &[u8], counted: u64) -> Result<u64, String> {
        let Some(block) = self.headers.block_size(packet) else {
            return Err(format!(
                "the block size of a Vorbis packet cannot be read, after {counted} samples"
            ));
        };

        let samples = (block + self.previous_block.unwrap_or(0)) / 4;
        self.previous_block = Some(block);

        Ok(samples)
    }
}
