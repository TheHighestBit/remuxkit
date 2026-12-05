use crate::ebml::{
    Header, int_length, uint_length, vint_length, write_element, write_int, write_uint, write_vint,
};
use crate::id::{self, Id};
use crate::{Error, Frames, Packet};

/// The most frames a lace holds: their count less one takes one byte (RFC
/// 9559, 10.3)
const MOST_LACED_FRAMES: usize = 256;

/// The flag of a SimpleBlock that is a keyframe, and the one of a block
/// nobody sees (RFC 9559, 10.1 and 10.2)
const KEYFRAME: u8 = 0x80;
const INVISIBLE: u8 = 0x08;
/// The flag of a SimpleBlock that a decoder may drop. A Block has none
const DISCARDABLE: u8 = 0x01;

/// How a block's frames are laced, as the flags say it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lacing {
    None = 0x00,
    Xiph = 0x02,
    Fixed = 0x04,
    Ebml = 0x06,
}

/// One block to write
#[derive(Debug, Clone, Copy)]
pub(crate) struct Block<'a> {
    pub(crate) track: u64,
    /// Ticks from the cluster's Timestamp
    pub(crate) timecode: i16,
    pub(crate) packet: &'a Packet<'a>,
    /// The BlockDuration to write, in ticks
    pub(crate) duration: Option<u64>,
    /// Each ReferenceBlock to write, in ticks
    pub(crate) references: &'a [i64],
    /// The BlockAddIDs whose BlockMores are left out
    pub(crate) left_out: &'a [u64],
}

/// Where a block's parts lie in the bytes it was written to, and what it
/// held
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Written {
    /// Where its two bytes of timecode lie
    pub(super) timecode_at: usize,
    /// Where its CodecState element starts
    pub(super) codec_state_at: Option<usize>,
    /// The highest BlockAddID written
    pub(super) highest_add_id: Option<u64>,
    /// The bytes of the BlockAdditionals written
    pub(super) addition_bytes: u64,
    pub(super) laced: bool,
}

impl Block<'_> {
    /// Whether `id`'s BlockMore is written
    fn keeps(&self, id: u64) -> bool {
        !self.left_out.contains(&id)
    }

    /// Whether the packet has a BlockMore that is written
    pub(super) fn has_additions(&self) -> bool {
        self.packet.additions.iter().any(|(id, _)| self.keeps(id))
    }

    /// Whether the block needs a BlockGroup. A block of frames and flags
    /// alone is a SimpleBlock
    pub(crate) fn grouped(&self) -> bool {
        let packet = self.packet;

        self.duration.is_some()
            || !self.references.is_empty()
            || self.has_additions()
            || packet.discard_padding.is_some()
            || packet.codec_state.is_some()
            || !packet.unnamed_children.is_empty()
    }

    /// The BlockMores that are written: each BlockAddID and its
    /// BlockAdditional
    fn kept_additions(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let additions = self.packet.additions.iter();

        additions.filter(|(id, _)| self.keeps(*id))
    }

    /// Writes the block at the end of `out`: a SimpleBlock, or a
    /// BlockGroup when it has more than frames and flags. Every size is
    /// known before a byte is written, so each byte is written once
    pub(crate) fn write(&self, out: &mut Vec<u8>) -> Result<Written, Error> {
        let packet = self.packet;
        let (lacing, lace_head) = lacing_of(&packet.frames)?;
        let frames: usize = packet.frames.iter().map(<[u8]>::len).sum();
        // as a size is written, so 127 takes two bytes: one byte of all
        // ones reads as an unknown size to a reader that takes it for one
        let track_length = vint_length(self.track);
        // the track, two bytes of timecode, the flags, the lace's head
        let payload = usize::from(track_length) + 3 + lace_head + frames;
        let mut written = Written {
            laced: lacing != Lacing::None,
            ..Written::default()
        };

        let grouped = self.grouped();
        let mut tail = Tail { mores: 0, whole: 0 };
        if grouped {
            tail = self.tail_length();
            let block = Header::new(id::BLOCK, payload as u64);
            let group = block.len() + payload + tail.whole;
            out.reserve(MOST_HEADER + group);
            Header::new(id::BLOCK_GROUP, group as u64).write(out);
            block.write(out);
        } else {
            out.reserve(MOST_HEADER + payload);
            Header::new(id::SIMPLE_BLOCK, payload as u64).write(out);
        }

        write_vint(out, self.track, track_length);
        written.timecode_at = out.len();
        out.extend_from_slice(&self.timecode.to_be_bytes());
        let mut flags = lacing as u8;
        if packet.invisible {
            flags |= INVISIBLE;
        }
        if !grouped && packet.keyframe {
            flags |= KEYFRAME;
        }
        if !grouped && packet.discardable {
            flags |= DISCARDABLE;
        }
        out.push(flags);
        write_lace_head(out, &packet.frames, lacing);
        for frame in packet.frames.iter() {
            out.extend_from_slice(frame);
        }

        if grouped {
            self.write_tail(out, tail, &mut written);
        }

        Ok(written)
    }

    /// The bytes the children of the block's group take that follow its
    /// Block, as `write_tail` writes them
    fn tail_length(&self) -> Tail {
        let packet = self.packet;
        let mores: usize = (self.kept_additions())
            .map(|(id, additional)| element_length(id::BLOCK_MORE, more_length(id, additional)))
            .sum();
        let mut whole = match mores {
            0 => 0,
            mores => element_length(id::BLOCK_ADDITIONS, mores),
        };
        if let Some(duration) = self.duration {
            whole += element_length(id::BLOCK_DURATION, uint_length(duration));
        }
        for reference in self.references {
            whole += element_length(id::REFERENCE_BLOCK, int_length(*reference));
        }
        if let Some(state) = packet.codec_state {
            whole += element_length(id::CODEC_STATE, state.len());
        }
        if let Some(padding) = packet.discard_padding {
            whole += element_length(id::DISCARD_PADDING, int_length(padding));
        }
        whole += packet.unnamed_children.len();

        Tail { mores, whole }
    }

    /// The children of the block's group that follow its Block, written
    /// at the end of `out`. Notes in `written` where the CodecState lies
    fn write_tail(&self, out: &mut Vec<u8>, tail: Tail, written: &mut Written) {
        let packet = self.packet;
        if tail.mores > 0 {
            Header::new(id::BLOCK_ADDITIONS, tail.mores as u64).write(out);
            for (id, additional) in self.kept_additions() {
                Header::new(id::BLOCK_MORE, more_length(id, additional) as u64).write(out);
                write_element(out, id::BLOCK_ADDITIONAL, additional);
                write_uint(out, id::BLOCK_ADD_ID, id);

                let highest = written.highest_add_id.map_or(id, |highest| highest.max(id));
                written.highest_add_id = Some(highest);
                written.addition_bytes += additional.len() as u64;
            }
        }
        if let Some(duration) = self.duration {
            write_uint(out, id::BLOCK_DURATION, duration);
        }
        for reference in self.references {
            write_int(out, id::REFERENCE_BLOCK, *reference);
        }
        if let Some(state) = packet.codec_state {
            written.codec_state_at = Some(out.len());
            write_element(out, id::CODEC_STATE, state);
        }
        if let Some(padding) = packet.discard_padding {
            write_int(out, id::DISCARD_PADDING, padding);
        }
        out.extend_from_slice(packet.unnamed_children);
    }
}

/// The most bytes the headers of a BlockGroup and its Block take, or the
/// header of a SimpleBlock: a one-byte ID and a size of up to eight each
const MOST_HEADER: usize = 2 * (1 + 8);

/// The bytes the children of a group take that follow its Block
#[derive(Debug, Clone, Copy)]
struct Tail {
    /// The data of BlockAdditions: its BlockMores. 0 for a block without
    /// one that is written
    mores: usize,
    whole: usize,
}

/// The bytes element `id` takes with `data` bytes of data
fn element_length(id: Id, data: usize) -> usize {
    Header::new(id, data as u64).len() + data
}

/// The bytes the data of a BlockMore takes: its BlockAdditional, then its
/// BlockAddID
fn more_length(id: u64, additional: &[u8]) -> usize {
    element_length(id::BLOCK_ADDITIONAL, additional.len())
        + element_length(id::BLOCK_ADD_ID, uint_length(id))
}

/// How `frames` are laced, and the bytes the lace's head takes: the count
/// of frames and the sizes of all but the last (RFC 9559, 10.3).
///
/// - One frame is no lace, whatever the packet says: "Lacing MUST NOT be
///   used to store a single frame".
/// - Frames of one size are a fixed-size lace.
/// - Others are an EBML lace, which takes the fewest bytes, but for a lace
///   with an empty frame ahead of its last. That one is a Xiph lace:
///   libmatroska, and so mkvmerge and VLC, drops an EBML lace with such a
///   frame whole
fn lacing_of(frames: &Frames) -> Result<(Lacing, usize), Error> {
    let count = frames.count();
    if !frames.is_laced() || count == 1 {
        return Ok((Lacing::None, 0));
    }
    if count == 0 || count > MOST_LACED_FRAMES {
        return Err(Error::Format(format!(
            "a lace of {count} frames, where a lace holds 1 to {MOST_LACED_FRAMES}"
        )));
    }

    let mut sizes = frames.iter().map(<[u8]>::len);
    let first = sizes.next().unwrap_or(0);
    if frames.iter().all(|frame| frame.len() == first) {
        return Ok((Lacing::Fixed, 1));
    }

    let but_last = || frames.iter().map(<[u8]>::len).take(count - 1);
    if but_last().any(|size| size == 0) {
        // each size as bytes of 255, then one below it
        let head: usize = but_last().map(|size| size / 255 + 1).sum();
        return Ok((Lacing::Xiph, 1 + head));
    }

    // the first size, then each next one as what it differs by. The last
    // frame takes what is left
    let mut head = 1 + usize::from(vint_length(first as u64));
    let mut before = first;
    for size in sizes.take(count - 2) {
        head += usize::from(signed_length(size as i64 - before as i64));
        before = size;
    }

    Ok((Lacing::Ebml, head))
}

/// The head of the lace of `frames`
fn write_lace_head(out: &mut Vec<u8>, frames: &Frames, lacing: Lacing) {
    if lacing == Lacing::None {
        return;
    }

    let count = frames.count();
    out.push((count - 1) as u8);
    let mut sizes = frames.iter().map(<[u8]>::len);
    match lacing {
        Lacing::None | Lacing::Fixed => {}
        Lacing::Xiph => {
            for size in sizes.take(count - 1) {
                out.resize(out.len() + size / 255, 255);
                out.push((size % 255) as u8);
            }
        }
        Lacing::Ebml => {
            let first = sizes.next().unwrap_or(0);
            write_vint(out, first as u64, vint_length(first as u64));
            let mut before = first;
            for size in sizes.take(count - 2) {
                let difference = size as i64 - before as i64;
                let length = signed_length(difference);
                // a signed number is stored above the half of its range
                let half = (1i64 << (7 * length - 1)) - 1;
                write_vint(out, (difference + half) as u64, length);
                before = size;
            }
        }
    }
}

/// The fewest bytes that hold `difference` as an EBML lace's signed
/// number. n bytes hold -(2^(7n-1) - 1) to 2^(7n-1) (RFC 9559, 10.3.3). The
/// highest is left out here: stored, it is a number of all ones, which
/// reads as an unknown size elsewhere in EBML
fn signed_length(difference: i64) -> u8 {
    let size = difference.unsigned_abs();

    (1..8)
        .find(|&length| size < (1u64 << (7 * length - 1)))
        .unwrap_or(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 9559, 10.3.3: a difference of n bytes lies between minus
    /// 2^(7n-1) - 1 and 2^(7n-1). That the muxer takes a byte more for the
    /// highest is its choice
    #[test]
    fn a_signed_lace_size_takes_the_bytes_its_range_asks() {
        assert_eq!(signed_length(0), 1);
        assert_eq!(signed_length(63), 1);
        assert_eq!(signed_length(-63), 1);
        assert_eq!(signed_length(64), 2);
        assert_eq!(signed_length(-64), 2);
        assert_eq!(signed_length(8191), 2);
        assert_eq!(signed_length(-8192), 3);
    }
}
