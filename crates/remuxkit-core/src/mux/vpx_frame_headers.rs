use bitstream_io::{BigEndian, BitRead, BitReader};

/// The bit of a VP8 frame tag that is 0 for a key frame (RFC 6386, 9.1)
const VP8_INTER_FRAME: u8 = 0b1;

/// The bit of a VP8 frame tag that is `show_frame` (RFC 6386, 9.1)
const VP8_SHOW_FRAME: u8 = 0b1_0000;

/// The start code of a VP8 key frame, which follows its 3 bytes of frame
/// tag (RFC 6386, 9.1)
const VP8_START_CODE: [u8; 3] = [0x9D, 0x01, 0x2A];

/// The bytes of a VP8 key frame's header: the frame tag, the start code,
/// then the width and the height in 2 bytes each (RFC 6386, 9.1)
const VP8_KEY_FRAME_HEADER_LEN: usize = 10;

/// The bits of a VP8 key frame's width and height. The 2 bits above them
/// scale the picture (RFC 6386, 9.1)
const VP8_SIDE: u16 = 0x3FFF;

/// The `frame_marker` each VP9 frame starts with (VP9 6.2)
const VP9_FRAME_MARKER: u8 = 2;

/// The `frame_sync_code` of a VP9 key frame (VP9 6.2.1)
const VP9_SYNC_CODE: u32 = 0x49_83_42;

/// The `color_space` of a VP9 picture in RGB (VP9 7.2.2)
const VP9_RGB: u8 = 7;

/// The 3 bits that start the last byte of a VP9 superframe index (VP9
/// annex B.3)
const SUPERFRAME_MARKER: u8 = 0b110;

/// The ID of each of WebM's VP9 codec features in a VP9 CodecPrivate
const FEATURE_PROFILE: u8 = 1;
const FEATURE_BIT_DEPTH: u8 = 3;
const FEATURE_CHROMA_SUBSAMPLING: u8 = 4;

/// WebM's codes of chroma subsampling in a VP9 CodecPrivate. 4:2:0 is
/// sited with luma (0,0). WebM has no code for 4:4:0
const CHROMA_420: u8 = 1;
const CHROMA_422: u8 = 2;
const CHROMA_444: u8 = 3;

/// The codec of an IVF file's track that is not AV1
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VpxCodec {
    Vp8,
    Vp9,
}

impl VpxCodec {
    /// The codec ffprobe names `name`, where it is VP8 or VP9
    pub(crate) fn of(name: &str) -> Option<VpxCodec> {
        match name {
            "vp8" => Some(VpxCodec::Vp8),
            "vp9" => Some(VpxCodec::Vp9),
            _ => None,
        }
    }

    /// The fourcc of an IVF file of the codec
    pub(super) fn fourcc(self) -> [u8; 4] {
        match self {
            VpxCodec::Vp8 => *b"VP80",
            VpxCodec::Vp9 => *b"VP90",
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            VpxCodec::Vp8 => "VP8",
            VpxCodec::Vp9 => "VP9",
        }
    }

    pub(super) fn codec_id(self) -> &'static [u8] {
        match self {
            VpxCodec::Vp8 => b"V_VP8",
            VpxCodec::Vp9 => b"V_VP9",
        }
    }

    /// What the header of `frame`, a frame of an IVF file of the codec,
    /// says
    pub(crate) fn frame_header(self, frame: &[u8]) -> VpxFrameHeader {
        match self {
            VpxCodec::Vp8 => vp8_frame_header(frame),
            VpxCodec::Vp9 => vp9_packet_header(frame),
        }
    }
}

/// What the header of a frame of an IVF file of VP8 or VP9 says. A frame
/// of a VP9 file is a packet of one frame or more
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VpxFrameHeader {
    /// Whether the frame is a key frame. A VP9 packet is one where its first
    /// frame is one, as mkvmerge counts it [measured: mkvmerge v100]
    pub(super) keyframe: bool,
    /// Whether the frame shows a picture. A VP9 packet shows one where a
    /// frame of it does. A frame whose header does not read counts as
    /// shown
    pub(crate) shown: bool,
    /// What a key frame states of its stream. `None` for a frame of
    /// another type, and for a key frame whose header does not read
    pub(crate) stream: Option<KeyFrameFacts>,
}

/// What a key frame states of its stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyFrameFacts {
    /// The picture's width and height
    pub(super) size: (u32, u32),
    /// `None` for VP8
    pub(super) vp9: Option<Vp9Samples>,
}

/// What a VP9 key frame states of its samples (VP9 6.2.2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Vp9Samples {
    pub(super) profile: u8,
    pub(super) bit_depth: u8,
    /// `subsampling_x` and `subsampling_y`
    pub(super) subsampling: (bool, bool),
}

/// The header of the VP8 frame `frame`: its frame tag, and a key frame's
/// size after its start code (RFC 6386, 9.1)
fn vp8_frame_header(frame: &[u8]) -> VpxFrameHeader {
    let Some(&tag) = frame.first() else {
        return VpxFrameHeader {
            keyframe: false,
            shown: true,
            stream: None,
        };
    };
    let keyframe = tag & VP8_INTER_FRAME == 0;
    let stream = frame
        .get(..VP8_KEY_FRAME_HEADER_LEN)
        .filter(|header| keyframe && header[3..6] == VP8_START_CODE)
        .map(|header| {
            let side = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]) & VP8_SIDE;
            KeyFrameFacts {
                size: (side(6).into(), side(8).into()),
                vp9: None,
            }
        });

    VpxFrameHeader {
        keyframe,
        shown: tag & VP8_SHOW_FRAME != 0,
        stream,
    }
}

/// The header of the VP9 packet `packet`, by the headers of its frames
fn vp9_packet_header(packet: &[u8]) -> VpxFrameHeader {
    let frames = superframe_frames(packet);
    let headers: Vec<Option<VpxFrameHeader>> =
        frames.iter().map(|frame| vp9_frame_header(frame)).collect();
    let first = headers.first().copied().flatten();

    VpxFrameHeader {
        keyframe: first.is_some_and(|first| first.keyframe),
        shown: headers.iter().any(|header| header.is_none_or(|h| h.shown)),
        stream: first.and_then(|first| first.stream),
    }
}

/// The uncompressed header of the VP9 frame `frame` (VP9 6.2). A frame
/// that shows an existing frame is shown, and is no key frame. `None` for
/// a frame that does not start with the frame marker, and for one that
/// ends inside the fields read
fn vp9_frame_header(frame: &[u8]) -> Option<VpxFrameHeader> {
    let mut r = BitReader::endian(frame, BigEndian);
    if r.read::<2, u8>().ok()? != VP9_FRAME_MARKER {
        return None;
    }

    let low = u8::from(r.read_bit().ok()?);
    let high = u8::from(r.read_bit().ok()?);
    let profile = high << 1 | low;
    if profile == 3 {
        // reserved_zero
        r.skip(1).ok()?;
    }
    // show_existing_frame
    if r.read_bit().ok()? {
        return Some(VpxFrameHeader {
            keyframe: false,
            shown: true,
            stream: None,
        });
    }

    // a frame_type of 0 is KEY_FRAME
    let keyframe = !r.read_bit().ok()?;
    let shown = r.read_bit().ok()?;
    // error_resilient_mode
    r.skip(1).ok()?;
    let stream = keyframe
        .then(|| vp9_key_frame_facts(&mut r, profile))
        .flatten();

    Some(VpxFrameHeader {
        keyframe,
        shown,
        stream,
    })
}

/// What a VP9 key frame of `profile` states of its stream, read from its
/// `frame_sync_code` on: its `color_config` and its `frame_size` (VP9
/// 6.2.1, 6.2.2, 6.2.3). `None` where the sync code is wrong, where a
/// picture in RGB is of profile 0 or 2, and where the header ends early
fn vp9_key_frame_facts(r: &mut BitReader<&[u8], BigEndian>, profile: u8) -> Option<KeyFrameFacts> {
    if r.read::<24, u32>().ok()? != VP9_SYNC_CODE {
        return None;
    }

    let bit_depth = match profile >= 2 {
        true if r.read_bit().ok()? => 12,
        true => 10,
        false => 8,
    };
    // profiles 1 and 3 state their subsampling
    let stated_subsampling = profile & 1 == 1;
    let subsampling = match r.read::<3, u8>().ok()? {
        VP9_RGB if stated_subsampling => {
            // reserved_zero
            r.skip(1).ok()?;
            (false, false)
        }
        VP9_RGB => return None,
        _ => {
            // color_range
            r.skip(1).ok()?;
            match stated_subsampling {
                true => {
                    let sides = (r.read_bit().ok()?, r.read_bit().ok()?);
                    // reserved_zero
                    r.skip(1).ok()?;
                    sides
                }
                false => (true, true),
            }
        }
    };
    let width = r.read::<16, u32>().ok()? + 1;
    let height = r.read::<16, u32>().ok()? + 1;

    Some(KeyFrameFacts {
        size: (width, height),
        vp9: Some(Vp9Samples {
            profile,
            bit_depth,
            subsampling,
        }),
    })
}

/// The frames of the VP9 packet `packet`: those its superframe index lists,
/// in order, or the packet whole (VP9 annex B). The index's last byte
/// starts with the superframe marker, and states how many frames it lists
/// and how many bytes each frame's size takes. Its first byte repeats it.
/// The sizes are little-endian. A packet whose index does not read so, or
/// whose sizes run past the index, is one frame
fn superframe_frames(packet: &[u8]) -> Vec<&[u8]> {
    let whole = vec![packet];
    let Some(&marker) = packet.last() else {
        return whole;
    };
    if marker >> 5 != SUPERFRAME_MARKER {
        return whole;
    }

    let size_bytes = usize::from(marker >> 3 & 0b11) + 1;
    let count = usize::from(marker & 0b111) + 1;
    let Some(index) = packet.len().checked_sub(2 + size_bytes * count) else {
        return whole;
    };
    if packet[index] != marker {
        return whole;
    }

    let sizes = packet[index + 1..packet.len() - 1].chunks_exact(size_bytes);
    let mut frames = Vec::with_capacity(count);
    let mut at = 0;
    for size in sizes {
        let size = (size.iter().rev()).fold(0, |size, &byte| size << 8 | usize::from(byte));
        let Some(frame) = packet.get(at..at + size).filter(|_| at + size <= index) else {
            return whole;
        };
        frames.push(frame);
        at += size;
    }

    frames
}

/// The CodecPrivate of a VP9 track whose first key frame states `samples`:
/// WebM's VP9 codec features, each an ID, a length of 1 and a value. They
/// are the profile, the bit depth and the chroma subsampling, as mkvmerge
/// writes them, with no level [measured: mkvmerge v100]. mkvmerge writes
/// the code of 4:4:4 for a stream of 4:2:2 or 4:4:0 too [measured:
/// mkvmerge v100]. The code here is the stream's own. A stream of 4:4:0,
/// which WebM has no code for, states none
pub(super) fn vp9_codec_private(samples: Vp9Samples) -> Vec<u8> {
    let chroma = match samples.subsampling {
        (true, true) => Some(CHROMA_420),
        (true, false) => Some(CHROMA_422),
        (false, false) => Some(CHROMA_444),
        (false, true) => None,
    };
    let mut features = vec![
        FEATURE_PROFILE,
        1,
        samples.profile,
        FEATURE_BIT_DEPTH,
        1,
        samples.bit_depth,
    ];
    if let Some(chroma) = chroma {
        features.extend([FEATURE_CHROMA_SUBSAMPLING, 1, chroma]);
    }

    features
}
