use std::io::{self, Write};

use ogg::writing::{PacketWriteEndInfo, PacketWriter};

use super::{DecodedFrame, ExtractError};
use crate::opus_packet::opus_packet_samples;
use crate::vorbis_headers::VorbisHeaders;

/// The page body after which a page ends, at the packet that passes it
const PAGE_BYTES: usize = 4096;

/// The magic the Opus comment header starts with
const OPUS_TAGS: &[u8] = b"OpusTags";

/// The vendor the Opus comment header names
const VENDOR: &[u8] = b"remuxkit";

/// The rate Opus granules count samples at
const OPUS_RATE: u64 = 48_000;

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
/// packet that RFC 6716 calls malformed, one too short to say among them
fn opus_samples(packet: &[u8]) -> u64 {
    opus_packet_samples(packet).map_or(0, u64::from)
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
}
