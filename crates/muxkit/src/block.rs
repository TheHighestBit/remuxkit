use std::collections::HashSet;

use super::ebml::{
    Child, children, first_child_of_all, read_vint, rebuild, uint_child, vint_length, write_vint,
};
use super::id;
use super::{Error, Frame};

/// The bits of a block's flags that say how its frames are laced. Both
/// are 0 for a block of one frame
const LACED: u8 = 0x06;

/// The longest block head: an eight-byte track number, the timecode and
/// the flags
pub(super) const MAX_BLOCK_HEAD: usize = 8 + 2 + 1;

/// `element`, a SimpleBlock or a BlockGroup, as a block of `track`, with
/// `frame` in place of its own where given, and without the BlockMores
/// whose BlockAddIDs `removed` holds
pub(super) fn write_block(
    out: &mut Vec<u8>,
    element: &Child,
    track: u64,
    frame: Option<Frame>,
    removed: Option<&HashSet<u64>>,
) -> Result<(), Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return write_frame(out, element, track, None, frame);
    }

    rebuild(out, element.header, element.data, |out, child| {
        match (child.header.id, removed) {
            (id::BLOCK, _) => write_frame(out, &child, track, None, frame)?,
            (id::BLOCK_ADDITIONS, Some(removed)) => write_additions(out, &child, removed)?,
            _ => out.extend_from_slice(child.bytes),
        }
        Ok(())
    })
}

/// `element`, a BlockAdditions, without the BlockMores whose BlockAddIDs
/// `removed` holds. Left out when none remains
fn write_additions(
    out: &mut Vec<u8>,
    element: &Child,
    removed: &HashSet<u64>,
) -> Result<(), Error> {
    let mut written = Vec::new();
    let mut kept = false;
    rebuild(&mut written, element.header, element.data, |out, more| {
        if more.header.id == id::BLOCK_MORE {
            let fields = children(more.data)?;
            // a BlockMore without a BlockAddID has 1
            if removed.contains(&uint_child(&fields, id::BLOCK_ADD_ID)?.unwrap_or(1)) {
                return Ok(());
            }
            kept = true;
        }
        out.extend_from_slice(more.bytes);
        Ok(())
    })?;
    if kept {
        out.extend(written);
    }

    Ok(())
}

/// `block`, a Block or a SimpleBlock, as a block of `track`, with
/// `timecode` and `frame` in place of its own where given. A new track
/// number takes as few bytes as it can
pub(super) fn write_frame(
    out: &mut Vec<u8>,
    block: &Child,
    track: u64,
    timecode: Option<i16>,
    frame: Option<Frame>,
) -> Result<(), Error> {
    let head = block_head(block.data)?;
    // the head stays as it is unless its track or its timecode changes
    let kept = track == head.track && timecode.is_none();
    let head_length = match kept {
        true => head.length,
        // the track number, the timecode in two bytes and the flags in one
        false => usize::from(vint_length(track)) + 3,
    };
    let frame = frame.unwrap_or(&block.data[head.length..]);

    block
        .header
        .resized((head_length + frame.len()) as u64)
        .write(out);
    if kept {
        out.extend_from_slice(&block.data[..head.length]);
    } else {
        write_vint(out, track, vint_length(track));
        out.extend(timecode.unwrap_or(head.timecode).to_be_bytes());
        // the flags are the head's last byte
        out.push(block.data[head.length - 1]);
    }
    out.extend_from_slice(frame);
    Ok(())
}

/// What a Block or SimpleBlock holds ahead of its frame
pub(super) struct BlockHead {
    pub(super) track: u64,
    pub(super) timecode: i16,
    flags: u8,
    /// The bytes the head takes
    pub(super) length: usize,
}

impl BlockHead {
    /// Whether the block's flags give it a lacing
    pub(super) fn laced(&self) -> bool {
        self.flags & LACED != 0
    }

    /// The lacing bits of the block's flags
    pub(super) fn lacing(&self) -> u8 {
        self.flags & LACED
    }

    /// The keyframe flag of a SimpleBlock. A Block has none
    pub(super) fn keyframe(&self) -> bool {
        self.flags & 0x80 != 0
    }

    /// The discardable flag of a SimpleBlock. A Block has none
    pub(super) fn discardable(&self) -> bool {
        self.flags & 0x01 != 0
    }

    /// Whether the block's frames are decoded and not shown
    pub(super) fn invisible(&self) -> bool {
        self.flags & 0x08 != 0
    }
}

pub(super) fn block_head(data: &[u8]) -> Result<BlockHead, Error> {
    let cut = || Error::Format("a block is cut short".to_owned());
    let (track, n) = read_vint(data).ok_or_else(cut)?;
    let n = usize::from(n);
    let rest = data.get(n..n + 3).ok_or_else(cut)?;

    Ok(BlockHead {
        track,
        timecode: i16::from_be_bytes([rest[0], rest[1]]),
        flags: rest[2],
        length: n + 3,
    })
}

/// The block of `element`, a SimpleBlock or a BlockGroup
pub(super) fn block_data<'a>(element: &Child<'a>) -> Result<&'a [u8], Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return Ok(element.data);
    }

    first_child_of_all(element.data, id::BLOCK)?
        .map(|block| block.data)
        .ok_or_else(|| Error::Format("a BlockGroup has no Block".to_owned()))
}
