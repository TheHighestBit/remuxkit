use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};

use lewton::audio::get_decoded_sample_count;
use lewton::header::{IdentHeader, SetupHeader, read_header_ident, read_header_setup};
use ogg::writing::{PacketWriteEndInfo, PacketWriter};

use super::{DecodedFrame, ExtractError};

/// The page body after which a page ends, at the packet that passes it
const PAGE_BYTES: usize = 4096;

/// The magic the Opus comment header starts with
const OPUS_TAGS: &[u8] = b"OpusTags";

/// The vendor the Opus comment header names
const VENDOR: &[u8] = b"remuxkit";

/// The rate Opus granules count samples at
const OPUS_RATE: u64 = 48_000;

/// What a Vorbis track's CodecPrivate holds
pub(super) struct VorbisHeaders {
    /// The identification, comment and setup headers
    packets: [Vec<u8>; 3],
    ident: IdentHeader,
    setup: SetupHeader,
}

impl VorbisHeaders {
    /// The headers of the decoded CodecPrivate `codec_private`, the three
    /// packets in Xiph lacing. Fails naming why they cannot be read
    pub(super) fn parse(codec_private: &[u8]) -> Result<VorbisHeaders, String> {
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

    /// The block size of the audio packet `packet`. `None` for a packet
    /// that cannot be read. lewton keeps the modes private, so the size
    /// comes from the sample count it reports. A short block reports
    /// exactly `short / 2`, and no other block does
    pub(super) fn block_size(&self, packet: &[u8]) -> Option<u64> {
        // lewton indexes the modes by a damaged packet's mode number
        // unchecked
        let decoded = panic::catch_unwind(AssertUnwindSafe(|| {
            get_decoded_sample_count(&self.ident, &self.setup, packet)
        }));
        let decoded = decoded.ok()?.ok()?;
        let short = 1 << self.ident.blocksize_0;
        let long = 1 << self.ident.blocksize_1;

        Some(if decoded as u64 == short / 2 {
            short
        } else {
            long
        })
    }
}

/// The three packets of a CodecPrivate in Xiph lacing: the count less 1,
/// the sizes of all but the last as bytes that add up, then the packets
fn xiph_packets(data: &[u8]) -> Option<[Vec<u8>; 3]> {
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

/// How a stream counts its granule positions: the samples up to the end of
/// each packet. A packet's DiscardPadding comes off its granule
enum Granules {
    /// Samples at 48 kHz
    Opus,
    /// Samples. Each packet adds a quarter of its block and of the block
    /// before it. The first adds none
    Vorbis {
        headers: Box<VorbisHeaders>,
        previous_block: Option<u64>,
    },
}

/// Writes Opus or Vorbis into Ogg pages, one logical stream. The headers
/// take pages of their own. The last packet ends the stream
pub(super) struct OggWriter<W: Write> {
    pages: PacketWriter<'static, W>,
    serial: u32,
    /// The track as messages name it
    label: String,
    granules: Granules,
    /// The samples of the packets so far
    samples: u64,
    /// The packet held back with its granule, so the last one ends the
    /// stream
    held: Option<(Vec<u8>, u64)>,
    /// The bytes of the packets on the page being filled
    page_bytes: usize,
}

impl<W: Write> OggWriter<W> {
    /// An Opus stream of track `track`, whose CodecPrivate is `opus_head`.
    /// A comment header naming remuxkit follows it. Messages name the track
    /// as `label`
    pub(super) fn opus(
        out: W,
        opus_head: &[u8],
        track: u64,
        label: &str,
    ) -> io::Result<OggWriter<W>> {
        let mut writer = OggWriter::new(out, Granules::Opus, track, label);
        writer.header(opus_head.to_vec())?;

        let mut tags = OPUS_TAGS.to_vec();
        tags.extend((VENDOR.len() as u32).to_le_bytes());
        tags.extend(VENDOR);
        // no user comments
        tags.extend(0u32.to_le_bytes());
        writer.header(tags)?;

        Ok(writer)
    }

    /// A Vorbis stream of track `track`. The identification header takes
    /// the first page, the comment and setup headers the second. Messages
    /// name the track as `label`
    pub(super) fn vorbis(
        out: W,
        headers: Box<VorbisHeaders>,
        track: u64,
        label: &str,
    ) -> io::Result<OggWriter<W>> {
        let [ident, comment, setup] = headers.packets.clone();
        let granules = Granules::Vorbis {
            headers,
            previous_block: None,
        };
        let mut writer = OggWriter::new(out, granules, track, label);
        writer.header(ident)?;
        // the comment header leaves its page open for the setup header
        let open = PacketWriteEndInfo::NormalPacket;
        (writer.pages).write_packet(comment, writer.serial, open, 0)?;
        writer.header(setup)?;

        Ok(writer)
    }

    fn new(out: W, granules: Granules, track: u64, label: &str) -> OggWriter<W> {
        OggWriter {
            pages: PacketWriter::new(out),
            serial: track as u32,
            label: label.to_owned(),
            granules,
            samples: 0,
            held: None,
            page_bytes: 0,
        }
    }

    /// Writes `packet` and ends its page
    fn header(&mut self, packet: Vec<u8>) -> io::Result<()> {
        (self.pages).write_packet(packet, self.serial, PacketWriteEndInfo::EndPage, 0)
    }

    /// Writes the packet held back, and holds `frame`'s. Fails on a Vorbis
    /// packet that cannot be read, whose samples are unknown
    pub(super) fn frame(&mut self, frame: DecodedFrame) -> Result<(), ExtractError> {
        let rate = match &mut self.granules {
            Granules::Opus => {
                self.samples += opus_samples(frame.data);
                OPUS_RATE
            }
            Granules::Vorbis {
                headers,
                previous_block,
            } => {
                let unreadable = || ExtractError::Track {
                    track: self.label.clone(),
                    reason: "has a Vorbis packet that cannot be read".to_owned(),
                };
                let block = headers.block_size(frame.data).ok_or_else(unreadable)?;
                if let Some(previous) = previous_block.replace(block) {
                    self.samples += (previous + block) / 4;
                }

                u64::from(headers.ident.audio_sample_rate)
            }
        };
        let padding = padding_samples(frame.discard_padding, rate);
        let granule = self.samples.saturating_sub(padding);

        if let Some((packet, granule)) = self.held.take() {
            self.page_bytes += packet.len();
            let end = match self.page_bytes >= PAGE_BYTES {
                true => PacketWriteEndInfo::EndPage,
                false => PacketWriteEndInfo::NormalPacket,
            };
            if end == PacketWriteEndInfo::EndPage {
                self.page_bytes = 0;
            }

            self.pages.write_packet(packet, self.serial, end, granule)?;
        }

        self.held = Some((frame.data.to_vec(), granule));

        Ok(())
    }

    /// Ends the stream with the packet held back. Returns the output
    pub(super) fn finish(mut self) -> io::Result<W> {
        if let Some((packet, granule)) = self.held.take() {
            let end = PacketWriteEndInfo::EndStream;
            self.pages.write_packet(packet, self.serial, end, granule)?;
        }

        Ok(self.pages.into_inner())
    }
}

/// The samples at `rate` of `discard_padding` nanoseconds, to the nearest.
/// Padding at a block's start is none at its end
fn padding_samples(discard_padding: i64, rate: u64) -> u64 {
    let nanos = u128::from(discard_padding.max(0) as u64);

    ((nanos * u128::from(rate) + 500_000_000) / 1_000_000_000) as u64
}

/// The samples at 48 kHz an Opus packet holds, by its TOC byte. 0 for a
/// packet too short to say
fn opus_samples(packet: &[u8]) -> u64 {
    let Some(&toc) = packet.first() else {
        return 0;
    };

    // SILK, hybrid, then CELT configurations, in samples per frame
    let config = toc >> 3;
    let frame: u64 = match config {
        0..=11 => [480, 960, 1920, 2880][usize::from(config & 3)],
        12..=15 => [480, 960][usize::from(config & 1)],
        _ => [120, 240, 480, 960][usize::from(config & 3)],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map_or(0, |count| u64::from(count & 0x3F)),
    };

    frame * frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opus_packet_holds_its_frames_samples() {
        // SILK 20 ms, one frame
        assert_eq!(opus_samples(&[0x08, 0]), 960);
        // hybrid 10 ms, two frames
        assert_eq!(opus_samples(&[0x61, 0]), 960);
        // CELT 2.5 ms, a count of 6
        assert_eq!(opus_samples(&[0x83, 0x06]), 720);
        assert_eq!(opus_samples(&[0x83]), 0);
        assert_eq!(opus_samples(&[]), 0);
    }

    #[test]
    fn xiph_lacing_splits_the_three_headers() {
        let mut laced = vec![2, 255, 1, 3];
        laced.extend([1; 256]);
        laced.extend([2; 3]);
        laced.extend([3; 5]);
        let [first, second, third] = xiph_packets(&laced).unwrap();
        assert_eq!((first.len(), second.len(), third), (256, 3, vec![3; 5]));

        assert!(xiph_packets(&[1, 3, 0, 0, 0]).is_none());
        assert!(xiph_packets(&[2, 3, 3, 0]).is_none());
    }
}
