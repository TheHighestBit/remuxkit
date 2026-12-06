use super::Error;
use super::ebml::read_vint;

/// The bits of a block's flags that say how its frames are laced. Both
/// are 0 for a block of one frame
const LACED: u8 = 0x06;

/// The longest block head: an eight-byte track number, the timecode and
/// the flags
pub(super) const MAX_BLOCK_HEAD: usize = 8 + 2 + 1;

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
