use std::ops::Range;

use crate::probe::{FirstFrame, ac3_syncframe_bytes, dts_frame_bytes, starts_with_a_major_sync};

/// The sync word of a DTS core of 16 bits in each 16, big-endian (ETSI TS
/// 102 114)
const DTS_CORE_SYNC: [u8; 4] = [0x7F, 0xFE, 0x80, 0x01];

/// The sync words of the forms of a DTS core that are not read: the form of
/// 14 bits in each 16, big-endian, and the 16-bit and the 14-bit forms
/// little-endian
const DTS_CORES_NOT_READ: [[u8; 4]; 3] = [
    [0x1F, 0xFF, 0xE8, 0x00],
    [0xFE, 0x7F, 0x01, 0x80],
    [0xFF, 0x1F, 0x00, 0xE8],
];

/// The bytes of a TrueHD or MLP access unit's header: its length and its
/// input timing. No unit is shorter
const ACCESS_UNIT_HEADER_BYTES: usize = 4;

/// The bits of an access unit's first 16 that state its length in words of
/// 16 bits. The other 4 are a check nibble
const ACCESS_UNIT_WORDS: u16 = 0x0FFF;

/// The bit rates of MPEG-1 audio in kbit/s, of Layer I, II and III, by the
/// header's bit rate index from 1 to 14 (ISO/IEC 11172-3). Index 0 is a free
/// format, and 15 is not allowed
const MPEG1_BIT_RATES: [[usize; 14]; 3] = [
    [
        32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
];

/// The bit rates of MPEG-2 audio at its lower rates in kbit/s, of Layer I,
/// II and III, by the header's bit rate index from 1 to 14 (ISO/IEC
/// 13818-3). MPEG-2.5 takes them too
const MPEG2_BIT_RATES: [[usize; 14]; 3] = [
    [
        32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];

/// The rates of MPEG-1 audio by the header's rate index (ISO/IEC 11172-3).
/// MPEG-2 halves each, and MPEG-2.5 quarters each
const MPEG1_RATES: [usize; 3] = [44_100, 48_000, 32_000];

/// The header's version bits of MPEG-1 audio, of MPEG-2 at its lower rates,
/// and of MPEG-2.5. The fourth value is reserved
const MPEG1: u8 = 3;
const MPEG2: u8 = 2;
const MPEG2_5: u8 = 0;

/// The codecs whose packets the read of a pipe holds to the whole frames in
/// them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FramedCodec {
    /// AC-3 and E-AC-3 each read the syncframes of both. A packet of a
    /// Blu-ray's E-AC-3 holds an AC-3 syncframe and E-AC-3 ones after it
    Ac3,
    Eac3,
    /// MPEG audio of Layer I, II or III
    MpegAudio {
        layer: u8,
    },
    TrueHd,
    Mlp,
    /// DTS. `cored` says that each frame of the track holds a core. A
    /// packet of an extension substream alone then holds no frame
    Dts {
        cored: bool,
    },
}

impl FramedCodec {
    /// The codec of a track of the CodecID `codec_id`, whose first frame's
    /// header the probe read as `first_frame`. A DTS track whose first
    /// frames held a core has a header of it. `None` for a codec whose
    /// frames are not read
    pub(super) fn of_track(
        codec_id: &[u8],
        first_frame: Option<FirstFrame>,
    ) -> Option<FramedCodec> {
        match codec_id {
            b"A_AC3" => Some(FramedCodec::Ac3),
            b"A_EAC3" => Some(FramedCodec::Eac3),
            b"A_MPEG/L1" => Some(FramedCodec::MpegAudio { layer: 1 }),
            b"A_MPEG/L2" => Some(FramedCodec::MpegAudio { layer: 2 }),
            b"A_MPEG/L3" => Some(FramedCodec::MpegAudio { layer: 3 }),
            b"A_TRUEHD" => Some(FramedCodec::TrueHd),
            b"A_MLP" => Some(FramedCodec::Mlp),
            b"A_DTS" => Some(FramedCodec::Dts {
                cored: first_frame.is_some(),
            }),
            _ => None,
        }
    }

    /// The codec as the job's messages name it
    pub(super) fn name(self) -> &'static str {
        match self {
            FramedCodec::Ac3 => "AC-3",
            FramedCodec::Eac3 => "E-AC-3",
            FramedCodec::MpegAudio { layer: 1 } => "MP1",
            FramedCodec::MpegAudio { layer: 2 } => "MP2",
            FramedCodec::MpegAudio { .. } => "MP3",
            FramedCodec::TrueHd => "TrueHD",
            FramedCodec::Mlp => "MLP",
            FramedCodec::Dts { .. } => "DTS",
        }
    }
}

/// Where the whole frames of a packet of sound lie
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FramesInPacket {
    /// The packet is whole frames from end to end
    Whole,
    /// Whole frames lie in this part of the packet. The bytes ahead of them
    /// or after them are no frame
    Part(Range<usize>),
    /// The packet holds no whole frame
    NoFrame,
    /// The packet's frames are of a form that is not read
    NotRead,
}

/// What the bytes at a place of a packet start with
enum Start {
    /// A frame of this many bytes. It may run past the packet's end
    Frame(usize),
    /// A frame of a form that is not read
    NotRead,
    Nothing,
}

/// Where the whole frames of `packet`, a packet of `codec`, lie
/// (`whole_frames_in_packet`).
///
/// Of a DTS track whose frames hold a core, whole frames without a core
/// are no frame. ffmpeg's stream of a Blu-ray file cut at a packet of the
/// stream starts with an extension substream alone [measured]. ffmpeg's
/// decoder refuses such a packet: "Residual encoded channels are present
/// without core" [measured]. mkvmerge writes it as a block [measured]
pub(super) fn frames_in_packet(codec: FramedCodec, packet: &[u8]) -> FramesInPacket {
    let found = whole_frames_in_packet(codec, packet);
    let frames = match &found {
        FramesInPacket::Whole => packet,
        FramesInPacket::Part(frames) => &packet[frames.clone()],
        FramesInPacket::NoFrame | FramesInPacket::NotRead => return found,
    };

    match codec == (FramedCodec::Dts { cored: true }) && !holds_a_dts_core(frames) {
        true => FramesInPacket::NoFrame,
        false => found,
    }
}

/// Whether one of the DTS frames that lie end to end in `frames` is a core
fn holds_a_dts_core(frames: &[u8]) -> bool {
    let mut at = 0;
    while let Some(bytes) = dts_frame_bytes(&frames[at..]).filter(|bytes| *bytes > 0) {
        if frames[at..].starts_with(&DTS_CORE_SYNC) {
            return true;
        }

        at = (at + bytes).min(frames.len());
    }

    false
}

/// Where the whole frames of `packet`, a packet of `codec`, lie.
///
/// A packet that starts with a whole frame keeps the frames that follow it
/// end to end. The bytes after them are no frame.
///
/// In a packet that does not, each place where a frame starts starts a
/// reading of frames end to end. The reading that leaves out the fewest
/// bytes is taken. Of two that leave out as many, the earlier is taken. A
/// syncword in bytes that are no frame starts a reading too. A TrueHD or
/// MLP access unit states its length and no sync word. A reading of TrueHD
/// or MLP starts only at a unit that has a major sync
fn whole_frames_in_packet(codec: FramedCodec, packet: &[u8]) -> FramesInPacket {
    let first_frames_end = match frame_at(codec, packet) {
        Start::NotRead => return FramesInPacket::NotRead,
        Start::Frame(_) => end_of_whole_frames(codec, packet, 0),
        Start::Nothing => 0,
    };
    if first_frames_end > 0 {
        return match first_frames_end == packet.len() {
            true => FramesInPacket::Whole,
            false => FramesInPacket::Part(0..first_frames_end),
        };
    }

    let mut taken: Option<Range<usize>> = None;
    let mut not_read = false;
    for at in 1..packet.len() {
        let rest = &packet[at..];
        match frame_at(codec, rest) {
            Start::Frame(_) => {}
            Start::NotRead => {
                not_read = true;
                continue;
            }
            Start::Nothing => continue,
        }
        if matches!(codec, FramedCodec::TrueHd | FramedCodec::Mlp)
            && !starts_with_a_major_sync(rest, ffprobe_format_of(codec))
        {
            continue;
        }

        let end = end_of_whole_frames(codec, packet, at);
        if end > at && taken.as_ref().is_none_or(|taken| end - at > taken.len()) {
            taken = Some(at..end);
        }
    }

    match taken {
        Some(frames) => FramesInPacket::Part(frames),
        None if not_read => FramesInPacket::NotRead,
        None => FramesInPacket::NoFrame,
    }
}

/// ffprobe's name of the format of a bare file of TrueHD or of MLP
fn ffprobe_format_of(codec: FramedCodec) -> &'static str {
    match codec {
        FramedCodec::Mlp => "mlp",
        _ => "truehd",
    }
}

/// Where the frames of `packet` that follow each other end to end from
/// `from` end. A frame that runs past the packet's end ends them
fn end_of_whole_frames(codec: FramedCodec, packet: &[u8], from: usize) -> usize {
    let mut at = from;
    while let Start::Frame(bytes) = frame_at(codec, &packet[at..]) {
        if bytes == 0 || bytes > packet.len() - at {
            break;
        }

        at += bytes;
    }

    at
}

/// What `bytes` start with, as `codec` reads them
fn frame_at(codec: FramedCodec, bytes: &[u8]) -> Start {
    let frame = match codec {
        FramedCodec::Ac3 | FramedCodec::Eac3 => ac3_syncframe_bytes(bytes),
        FramedCodec::MpegAudio { layer } => return mpeg_audio_frame_at(bytes, layer),
        FramedCodec::TrueHd | FramedCodec::Mlp => access_unit_bytes(bytes),
        FramedCodec::Dts { .. } => {
            let not_read = |sync: &[u8; 4]| bytes.starts_with(sync);
            if DTS_CORES_NOT_READ.iter().any(not_read) {
                return Start::NotRead;
            }

            dts_frame_bytes(bytes)
        }
    };

    frame.map_or(Start::Nothing, Start::Frame)
}

/// Where each TrueHD or MLP access unit of `bytes` lies, where `bytes`
/// holds whole units and nothing else. `None` for a unit whose length is
/// below a unit's header or runs past the end
pub(super) fn access_units(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    let mut units = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let end = at + access_unit_bytes(&bytes[at..])?;
        if end > bytes.len() {
            return None;
        }

        units.push(at..end);
        at = end;
    }

    (!units.is_empty()).then_some(units)
}

/// The bytes of the TrueHD or MLP access unit that `bytes` starts with: the
/// low 12 bits of its first 16, in words of 16 bits. `None` for a length
/// below a unit's header
fn access_unit_bytes(bytes: &[u8]) -> Option<usize> {
    let words = u16::from_be_bytes(*bytes.first_chunk()?) & ACCESS_UNIT_WORDS;
    let unit = usize::from(words) * 2;

    (unit >= ACCESS_UNIT_HEADER_BYTES).then_some(unit)
}

/// What `bytes` start with, read as a frame of MPEG audio of Layer `layer`.
///
/// A header starts with 11 bits of sync. Its version, its layer, its bit
/// rate, its rate and its padding give the frame's bytes (ISO/IEC 11172-3,
/// ISO/IEC 13818-3). A frame of Layer I is made of slots of 4 bytes. A frame
/// of another layer counts in bytes. A header of another layer, or of a
/// reserved version, layer, bit rate or rate, starts no frame. A free format
/// states no bit rate, and is not read
fn mpeg_audio_frame_at(bytes: &[u8], layer: u8) -> Start {
    let Some(&[b0, b1, b2, _]) = bytes.first_chunk::<4>() else {
        return Start::Nothing;
    };
    if b0 != 0xFF || b1 & 0xE0 != 0xE0 {
        return Start::Nothing;
    }

    let version = (b1 >> 3) & 0x03;
    // 3 is Layer I, 2 Layer II and 1 Layer III. 0 is reserved
    let of_layer = 4 - ((b1 >> 1) & 0x03);
    let bit_rate_index = usize::from(b2 >> 4);
    let padding = usize::from((b2 >> 1) & 0x01);
    let (bit_rates, halved) = match version {
        MPEG1 => (&MPEG1_BIT_RATES, 0),
        MPEG2 => (&MPEG2_BIT_RATES, 1),
        MPEG2_5 => (&MPEG2_BIT_RATES, 2),
        _ => return Start::Nothing,
    };
    let Some(rate) = MPEG1_RATES.get(usize::from((b2 >> 2) & 0x03)) else {
        return Start::Nothing;
    };
    let Some(bit_rates) = bit_rates.get(usize::from(layer).wrapping_sub(1)) else {
        return Start::Nothing;
    };
    if of_layer != layer || bit_rate_index >= 15 {
        return Start::Nothing;
    }
    let Some(kbps) = bit_rate_index.checked_sub(1).map(|index| bit_rates[index]) else {
        return Start::NotRead;
    };

    let rate = rate >> halved;
    let bits = kbps * 1000;
    // the samples of a frame over 8 bits a byte: 384, 1152, and 576 for
    // Layer III at MPEG-2's rates
    let frame = match (layer, version) {
        (1, _) => (12 * bits / rate + padding) * 4,
        (2, _) | (_, MPEG1) => 144 * bits / rate + padding,
        _ => 72 * bits / rate + padding,
    };

    Start::Frame(frame)
}
