use std::path::Path;

use crc::{CRC_16_UMTS, Crc};
use muxkit::{Frames, Packet};

use super::MuxError;
use crate::probe::{EndTag, end_tags_of_file};

/// The CRC-16 that a FLAC frame ends with, of the frame's bytes ahead of
/// it. Its polynomial is x^16 + x^15 + x^2 + 1, and its initial value 0
/// (RFC 9639, 9.3)
static FRAME_CRC: Crc<u16> = Crc::<u16>::new(&CRC_16_UMTS);

/// Whether `frame` ends with the CRC-16 of the bytes ahead of it
fn ends_with_its_crc(frame: &[u8]) -> bool {
    let Some((ahead, crc)) = frame.split_last_chunk::<2>() else {
        return false;
    };

    FRAME_CRC.checksum(ahead) == u16::from_be_bytes(*crc)
}

/// `kinds` named as a message names them
fn named(kinds: &[EndTag]) -> String {
    let names = kinds.iter().map(|kind| match kind {
        EndTag::Id3v1 => "an ID3v1 tag",
        EndTag::Ape => "an APE tag",
        EndTag::Id3v2 => "an ID3v2 tag",
    });

    names.collect::<Vec<_>>().join(" and ")
}

/// The tags at the end of a FLAC file, which ffmpeg's stream holds in the
/// file's last packet [measured]. mkvmerge writes the file's frames without
/// them [measured]
#[derive(Debug)]
pub(super) struct FlacEndTags {
    /// The bytes the tags take
    bytes: usize,
    /// The kinds of the tags, in the file's order
    kinds: Vec<EndTag>,
    /// The file's last bytes, as many as the probe reads of its end. The
    /// packet that holds the tags ends with them
    tail: Vec<u8>,
    /// Whether the packet that ends with the file's last bytes was read
    last_read: bool,
}

impl FlacEndTags {
    /// The tags at the end of the FLAC file at `path`, where each states
    /// its length. `None` for a file that ends with no tag
    pub(super) fn of_file(path: &Path) -> Option<FlacEndTags> {
        let tags = end_tags_of_file(path)?;

        Some(FlacEndTags {
            bytes: usize::try_from(tags.bytes).ok()?,
            kinds: tags.kinds,
            tail: tags.tail,
            last_read: false,
        })
    }

    /// Cuts the tags off `packet` where it ends with the file's last bytes.
    /// A packet shorter than the bytes the probe read is compared with as
    /// many of the file's last bytes.
    ///
    /// The tags are cut where the packet without them is a FLAC frame whose
    /// CRC holds. A packet whose CRC holds whole keeps its bytes. Its own
    /// last bytes only read as a tag. Fails for any other packet that ends
    /// with the file's last bytes. Fails too for a packet after it. The
    /// packet before then was not the file's last
    pub(super) fn cut_off(&mut self, packet: &mut Packet<'_>) -> Result<(), MuxError> {
        if self.last_read {
            let reason = "ffmpeg's stream of the source has a packet after the one that ends with \
                          the file's last bytes";
            return Err(MuxError::Failed(reason.to_owned()));
        }

        let Some(frame) = packet.frames.only() else {
            return Ok(());
        };
        let held = &self.tail[self.tail.len().saturating_sub(frame.len())..];
        if !frame.ends_with(held) {
            return Ok(());
        }

        self.last_read = true;
        let without_tags = frame
            .len()
            .checked_sub(self.bytes)
            .map(|kept| &frame[..kept]);
        if let Some(kept) = without_tags.filter(|kept| ends_with_its_crc(kept)) {
            packet.frames = Frames::one(kept);
            return Ok(());
        }
        if ends_with_its_crc(frame) {
            return Ok(());
        }

        Err(MuxError::Failed(format!(
            "the source's last {} bytes read as {}, but no FLAC frame ends where they start, nor \
             at the file's end",
            self.bytes,
            named(&self.kinds)
        )))
    }

    /// Fails where no packet of ffmpeg's stream ended with the file's last
    /// bytes. The stream's last frame then holds the tags, or a part of
    /// them
    pub(super) fn check_cut(&self) -> Result<(), MuxError> {
        match self.last_read {
            true => Ok(()),
            false => Err(MuxError::Failed(format!(
                "no packet of ffmpeg's stream of the source ends with the {} bytes of {} at the \
                 file's end",
                self.bytes,
                named(&self.kinds)
            ))),
        }
    }
}
