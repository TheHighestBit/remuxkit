use std::path::Path;

use crc::{CRC_16_UMTS, Crc};
use muxkit::{Frames, Packet};

use super::MuxError;
use super::flac_frame_walk::flac_frame_length;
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
    /// The bits a sample that the file's STREAMINFO states
    stream_bits: u32,
    /// Whether the packet that ends with the file's last bytes was read
    last_read: bool,
    /// What the job warns of the file's last packet, once
    to_tell: Option<LastPacket>,
}

/// Where the packet that ends with a FLAC file's last bytes is cut
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastCut {
    /// Ahead of the tags, as long as they state. The packet keeps as many
    /// bytes
    AheadOfTheTags(usize),
    /// Nowhere. The packet's CRC holds whole
    Whole,
    /// Where the frame's subframes end. The packet keeps as many bytes
    WhereTheFrameEnds(usize),
}

/// What befell the packet that ends with a FLAC file's last bytes, where
/// the tags did not come off as long as they state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastPacket {
    /// It was cut where its frame ends, and lost as many bytes
    CutWhereTheFrameEnds(usize),
    /// Its frame does not read, and it was left out
    LeftOut,
}

impl FlacEndTags {
    /// The tags at the end of the FLAC file at `path`, where each states
    /// its length. The file's STREAMINFO states `stream_bits` bits a sample.
    /// `None` for a file that ends with no tag
    pub(super) fn of_file(path: &Path, stream_bits: u32) -> Option<FlacEndTags> {
        let tags = end_tags_of_file(path)?;

        Some(FlacEndTags {
            bytes: usize::try_from(tags.bytes).ok()?,
            kinds: tags.kinds,
            tail: tags.tail,
            stream_bits,
            last_read: false,
            to_tell: None,
        })
    }

    /// Whether `frame`, a packet's one frame, ends with the file's last
    /// bytes. A frame shorter than the bytes the probe read is compared with
    /// as many of the file's last bytes
    fn ends_the_file(&self, frame: &[u8]) -> bool {
        let held = &self.tail[self.tail.len().saturating_sub(frame.len())..];

        frame.ends_with(held)
    }

    /// Where `frame`, the frame of the packet that ends with the file's last
    /// bytes, is cut.
    ///
    /// The tags are cut where the packet without them is a FLAC frame whose
    /// CRC holds. A packet whose CRC holds whole keeps its bytes. Its own
    /// last bytes only read as a tag.
    ///
    /// Where neither holds, the tags state another length than they take.
    /// The packet is cut where its frame's subframes end
    /// (`flac_frame_length`), where the frame's CRC holds there. mkvmerge
    /// writes such a file's frames without the bytes after them [measured,
    /// mkvmerge v100]. `None` where no cut holds
    fn last_cut(&self, frame: &[u8]) -> Option<LastCut> {
        let without_tags = frame.len().checked_sub(self.bytes);
        if let Some(kept) = without_tags.filter(|kept| ends_with_its_crc(&frame[..*kept])) {
            return Some(LastCut::AheadOfTheTags(kept));
        }
        if ends_with_its_crc(frame) {
            return Some(LastCut::Whole);
        }

        let walked = flac_frame_length(frame, self.stream_bits);

        walked
            .filter(|kept| ends_with_its_crc(&frame[..*kept]))
            .map(LastCut::WhereTheFrameEnds)
    }

    /// Whether the read leaves out the packet of `frame`, the next packet's
    /// one frame. It does where the frame ends with the file's last bytes
    /// and no cut holds (`last_cut`). The frame then does not read. The
    /// track lacks the file's last frame, and the job warns of it once.
    /// mkvmerge leaves such a frame out too [measured, mkvmerge v100, on a
    /// frame with a byte changed ahead of an APE tag]
    pub(super) fn leaves_out_the_last_packet(&mut self, frame: &[u8]) -> bool {
        if self.last_read || !self.ends_the_file(frame) || self.last_cut(frame).is_some() {
            return false;
        }

        self.last_read = true;
        self.to_tell = Some(LastPacket::LeftOut);

        true
    }

    /// Cuts the tags off `packet` where it ends with the file's last bytes
    /// (`last_cut`). The job warns of the bytes cut off where the tags state
    /// another length than they take.
    ///
    /// Fails for a packet after it. The packet before then was not the
    /// file's last. Fails too for a packet that ends with the file's last
    /// bytes where no cut holds. The read leaves such a packet out ahead of
    /// this (`leaves_out_the_last_packet`)
    pub(super) fn cut_off(&mut self, packet: &mut Packet<'_>) -> Result<(), MuxError> {
        if self.last_read {
            let reason = "ffmpeg's stream of the source has a packet after the one that ends with \
                          the file's last bytes";
            return Err(MuxError::Failed(reason.to_owned()));
        }

        let Some(frame) = packet.frames.only() else {
            return Ok(());
        };
        if !self.ends_the_file(frame) {
            return Ok(());
        }

        self.last_read = true;
        match self.last_cut(frame) {
            Some(LastCut::AheadOfTheTags(kept)) => packet.frames = Frames::one(&frame[..kept]),
            Some(LastCut::Whole) => {}
            Some(LastCut::WhereTheFrameEnds(kept)) => {
                self.to_tell = Some(LastPacket::CutWhereTheFrameEnds(frame.len() - kept));
                packet.frames = Frames::one(&frame[..kept]);
            }
            None => {
                return Err(MuxError::Failed(format!(
                    "the source's last {} bytes read as {}, but no FLAC frame ends where they \
                     start, nor at the file's end",
                    self.bytes,
                    named(&self.kinds)
                )));
            }
        }

        Ok(())
    }

    /// A warning of the file's last packet, where the tags did not come off
    /// as long as they state: of the bytes cut off its frame, or of the
    /// frame left out. The track is `label` in the job's messages. `None`
    /// where the tags came off as long as they state
    pub(super) fn take_warning(&mut self, label: &str) -> Option<String> {
        let last_packet = self.to_tell.take()?;
        let states = match self.kinds.len() {
            1 => "states",
            _ => "state",
        };
        let tags = named(&self.kinds);
        let bytes = self.bytes;

        Some(match last_packet {
            LastPacket::CutWhereTheFrameEnds(cut) => format!(
                "track {label}: the source ends with {tags} that {states} {bytes} bytes, and its \
                 last FLAC frame ends {cut} bytes before the file's end. Those {cut} bytes are \
                 left out"
            ),
            LastPacket::LeftOut => format!(
                "track {label}: the source ends with {tags} that {states} {bytes} bytes. Its last \
                 FLAC frame does not read. That frame is left out"
            ),
        })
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
