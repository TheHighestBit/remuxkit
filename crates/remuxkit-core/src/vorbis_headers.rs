use std::panic::{self, AssertUnwindSafe};

use lewton::audio::get_decoded_sample_count;
use lewton::header::{IdentHeader, SetupHeader, read_header_ident, read_header_setup};

/// What a Vorbis track's CodecPrivate holds
pub(crate) struct VorbisHeaders {
    /// The identification, comment and setup headers
    pub(crate) packets: [Vec<u8>; 3],
    pub(crate) ident: IdentHeader,
    setup: SetupHeader,
}

impl VorbisHeaders {
    /// The headers of the decoded CodecPrivate `codec_private`, the three
    /// packets in Xiph lacing. Fails naming why they cannot be read
    pub(crate) fn parse(codec_private: &[u8]) -> Result<VorbisHeaders, String> {
        let unreadable = || "has Vorbis headers that cannot be read".to_owned();
        let packets = xiph_packets(codec_private).ok_or_else(unreadable)?;
        let ident = read_header_ident(&packets[0]).map_err(|_| unreadable())?;
        let blocksizes = (ident.blocksize_0, ident.blocksize_1);
        let setup = read_header_setup(&packets[2], ident.audio_channels, blocksizes)
            .map_err(|_| unreadable())?;

        Ok(VorbisHeaders {
            packets,
            ident,
            setup,
        })
    }

    /// The samples of the stream's short block
    pub(crate) fn short_block(&self) -> u64 {
        1 << self.ident.blocksize_0
    }

    /// The samples of the stream's long block
    pub(crate) fn long_block(&self) -> u64 {
        1 << self.ident.blocksize_1
    }

    /// The block size of the audio packet `packet`. `None` for a packet
    /// that cannot be read. lewton keeps the modes private, so the size
    /// comes from the sample count it reports. A short block reports
    /// exactly `short / 2`, and no other block does
    pub(crate) fn block_size(&self, packet: &[u8]) -> Option<u64> {
        // lewton indexes the modes by a damaged packet's mode number
        // unchecked
        let decoded = panic::catch_unwind(AssertUnwindSafe(|| {
            get_decoded_sample_count(&self.ident, &self.setup, packet)
        }));
        let decoded = decoded.ok()?.ok()?;
        let short = self.short_block();

        Some(if decoded as u64 == short / 2 {
            short
        } else {
            self.long_block()
        })
    }
}

/// The three packets of a CodecPrivate in Xiph lacing: the count less 1,
/// the sizes of all but the last as bytes that add up, then the packets
pub(crate) fn xiph_packets(data: &[u8]) -> Option<[Vec<u8>; 3]> {
    let (&count, mut rest) = data.split_first()?;
    if count != 2 {
        return None;
    }

    let mut sizes = [0; 2];
    for size in &mut sizes {
        loop {
            let (&byte, after) = rest.split_first()?;
            rest = after;
            *size += usize::from(byte);
            if byte != 255 {
                break;
            }
        }
    }

    let (first, rest) = rest.split_at_checked(sizes[0])?;
    let (second, third) = rest.split_at_checked(sizes[1])?;

    Some([first.to_vec(), second.to_vec(), third.to_vec()])
}
