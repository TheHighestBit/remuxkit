/// The bytes of an ADTS header without a CRC (ISO/IEC 13818-7, 6.2)
const HEADER_BYTES: usize = 7;

/// The bytes of a CRC, and of a raw_data_block_position (ISO/IEC 13818-7,
/// 6.2)
const CHECK_BYTES: usize = 2;

/// The rate of each sampling_frequency_index from 0 (ISO/IEC 14496-3,
/// table 1.18). 13 and 14 are reserved. 15 says that the rate follows in
/// full, which ADTS has no room for
pub(super) const SAMPLING_FREQUENCIES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// The bytes of an ID3v2 tag's header, and of its footer (ID3v2.4.0, 3.1
/// and 3.4)
const ID3V2_HEADER_BYTES: usize = 10;

/// The flag of an ID3v2 header that says a footer follows the tag
const ID3V2_FOOTER_FLAG: u8 = 0x10;

/// The bytes of an ID3v1 tag, which is the last of a file
const ID3V1_BYTES: usize = 128;

/// The bytes after an ID3v2 tag that tell whether a frame, another tag or
/// the file's end lies there (`tag_borne_out`). They are one more than an
/// ID3v1 tag's, so a read of them tells whether such a tag ends the file
pub(super) const AFTER_A_TAG_BYTES: usize = ID3V1_BYTES + 1;

/// What the header of an ADTS frame says (ISO/IEC 13818-7, 6.2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AdtsHeader {
    /// ID: MPEG-2 AAC where set, MPEG-4 AAC where not
    pub(super) mpeg2: bool,
    /// Whether the frame holds CRCs: protection_absent is 0
    pub(super) protected: bool,
    pub(super) configuration: Configuration,
    /// aac_frame_length: the frame's bytes, its header's among them
    pub(super) frame_length: usize,
    /// number_of_raw_data_blocks_in_frame, plus 1
    pub(super) raw_data_blocks: u8,
}

/// What every frame of one AAC stream has alike: what its
/// AudioSpecificConfig holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Configuration {
    /// profile_ObjectType. In MPEG-4 it is the audio object type less 1
    pub(super) profile: u8,
    pub(super) sampling_frequency_index: u8,
    pub(super) channel_configuration: u8,
}

impl Configuration {
    /// The rate of the sampling frequency index
    pub(super) fn sampling_frequency(&self) -> u32 {
        SAMPLING_FREQUENCIES[usize::from(self.sampling_frequency_index)]
    }
}

impl AdtsHeader {
    /// The header `bytes` start with. `None` where they hold less than a
    /// header, or no syncword and layer 0. `None` too where the sampling
    /// frequency index names no rate, and where the frame is shorter than
    /// its header
    pub(super) fn parse(bytes: &[u8]) -> Option<AdtsHeader> {
        let header: &[u8; HEADER_BYTES] = bytes.first_chunk()?;
        // the syncword 0xFFF, then the ID, and the layer that is always 0
        if header[0] != 0xFF || header[1] & 0xF6 != 0xF0 {
            return None;
        }

        let sampling_frequency_index = (header[2] >> 2) & 0x0F;
        if usize::from(sampling_frequency_index) >= SAMPLING_FREQUENCIES.len() {
            return None;
        }

        let frame_length = usize::from(header[3] & 0x03) << 11
            | usize::from(header[4]) << 3
            | usize::from(header[5] >> 5);
        let parsed = AdtsHeader {
            mpeg2: header[1] & 0x08 != 0,
            protected: header[1] & 0x01 == 0,
            configuration: Configuration {
                profile: header[2] >> 6,
                sampling_frequency_index,
                channel_configuration: (header[2] & 0x01) << 2 | header[3] >> 6,
            },
            frame_length,
            raw_data_blocks: (header[6] & 0x03) + 1,
        };

        (frame_length >= parsed.length()).then_some(parsed)
    }

    /// The bytes ahead of the frame's first raw data block. A frame with
    /// CRCs has a raw_data_block_position for each block after the first,
    /// then the header's CRC (ISO/IEC 13818-7, 6.2)
    pub(super) fn length(&self) -> usize {
        let positions = usize::from(self.raw_data_blocks - 1);

        match self.protected {
            true => HEADER_BYTES + CHECK_BYTES * (positions + 1),
            false => HEADER_BYTES,
        }
    }

    /// Where the frame's raw data lies in it: after its header, and after
    /// the CRC of a frame with CRCs. A frame of one block has no CRC after
    /// the block
    pub(super) fn raw_data(&self) -> std::ops::Range<usize> {
        self.length()..self.frame_length
    }
}

/// The bytes of the ADTS frame that `bytes` start with, as its header
/// states them. They may run past `bytes`. `None` where `bytes` start with
/// no header (`AdtsHeader::parse`)
pub(crate) fn adts_frame_bytes(bytes: &[u8]) -> Option<usize> {
    AdtsHeader::parse(bytes).map(|header| header.frame_length)
}

/// What the read of an ADTS stream finds next in its bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Found {
    /// A frame at `at` of the bytes, of the stream's configuration
    Frame { at: usize, header: AdtsHeader },
    /// An ID3 tag at `at` of the bytes, `length` bytes long. A frame of the
    /// stream, another tag or the file's end lies at its end
    Tag { at: usize, length: usize },
    /// The header of an ID3v2 tag at `at` of the bytes, which claims
    /// `length` bytes that reach past the bytes. It is a tag where a frame
    /// of the stream, another tag or the file's end lies at that length
    /// (`tag_borne_out`)
    TagPastTheBytes { at: usize, length: usize },
    /// A frame at `at` of the bytes whose configuration is not the
    /// stream's. The frame after it bears it out
    Changed { at: usize, header: AdtsHeader },
    /// A frame at `at` of the bytes of the stream's configuration that
    /// runs past the end of the file
    CutShort { at: usize },
    /// Nothing more until more of the file is read. The bytes ahead of
    /// `at` hold no frame
    More { at: usize },
    /// The end of the file. The bytes ahead of `at` hold no frame
    End { at: usize },
}

/// What `bytes` hold next. They start where a frame of an ADTS stream may
/// start. `ends` says that the file ends where `bytes` do. `stream` is the
/// configuration of the stream's first frame, and `None` ahead of that
/// frame.
///
/// A header of the stream's configuration starts a frame. A header of
/// another configuration is junk, unless its frame ends where the file
/// ends or where another header of its configuration starts. Junk is
/// passed over a byte at a time. The stream's first frame needs to be
/// borne out so too.
///
/// An ID3v2 tag may stand where a frame would start. An ID3v1 tag ends a
/// file. A tag is one where a frame of the stream, another tag or the
/// file's end lies at its end. The letters of another are junk
pub(super) fn next_frame(bytes: &[u8], ends: bool, stream: Option<Configuration>) -> Found {
    let mut at = 0;
    loop {
        let rest = &bytes[at..];
        if let Some(found) = tag(rest, ends) {
            let Some(length) = found else {
                return Found::More { at };
            };
            match rest.get(length..) {
                Some(after) => match borne_out(after, ends, stream) {
                    Some(true) => return Found::Tag { at, length },
                    Some(false) => {}
                    None => return Found::More { at },
                },
                None if !ends => return Found::TagPastTheBytes { at, length },
                // the file's end cuts the tag
                None => {}
            }

            at += 1;
            continue;
        }

        if rest.len() < HEADER_BYTES {
            return match ends {
                true => Found::End { at: bytes.len() },
                false => Found::More { at },
            };
        }

        let Some(header) = AdtsHeader::parse(rest) else {
            at += 1;
            continue;
        };
        let own = stream.is_none_or(|stream| stream == header.configuration);
        if rest.len() < header.frame_length {
            match (ends, own) {
                (false, _) => return Found::More { at },
                (true, true) => return Found::CutShort { at },
                (true, false) => {
                    at += 1;
                    continue;
                }
            }
        }

        if stream == Some(header.configuration) {
            return Found::Frame { at, header };
        }

        let configuration = Some(header.configuration);
        match borne_out(&rest[header.frame_length..], ends, configuration) {
            None => return Found::More { at },
            Some(true) if stream.is_none() => return Found::Frame { at, header },
            Some(true) => return Found::Changed { at, header },
            Some(false) => at += 1,
        }
    }
}

/// Whether `after`, the bytes after a frame or a tag, bear it out: the file
/// ends there, a tag starts there, or a header of `configuration` does. A
/// header of any configuration bears it out where `configuration` is
/// `None`. `None` until more of the file is read
fn borne_out(after: &[u8], ends: bool, configuration: Option<Configuration>) -> Option<bool> {
    if after.is_empty() && ends {
        return Some(true);
    }

    match tag(after, ends) {
        Some(Some(_)) => return Some(true),
        Some(None) => return None,
        None => {}
    }

    match AdtsHeader::parse(after) {
        Some(next) => Some(configuration.is_none_or(|own| own == next.configuration)),
        None if after.len() < HEADER_BYTES && !ends => None,
        None => Some(false),
    }
}

/// Whether `after`, the bytes of a file after an ID3v2 tag, bear the tag
/// out: a frame of `stream`, another tag or the file's end. A frame of any
/// configuration bears it out ahead of the stream's first frame. They are
/// `AFTER_A_TAG_BYTES` bytes, or fewer where the file ends with them
pub(super) fn tag_borne_out(after: &[u8], stream: Option<Configuration>) -> bool {
    let ends = after.len() < AFTER_A_TAG_BYTES;

    borne_out(after, ends, stream) == Some(true)
}

/// The length of the ID3 tag that `bytes` start with. `Some(None)` where
/// they may start one, and more of the file tells. `None` where they start
/// none. `ends` says that the file ends where `bytes` do
fn tag(bytes: &[u8], ends: bool) -> Option<Option<usize>> {
    if bytes.starts_with(b"ID3") || (bytes.len() < 3 && b"ID3".starts_with(bytes) && !ends) {
        let Some(header) = bytes.first_chunk::<ID3V2_HEADER_BYTES>() else {
            return (!ends).then_some(None);
        };
        // the size is four bytes of seven bits each
        let size = header[6..]
            .iter()
            .fold(0, |size, byte| size << 7 | usize::from(byte & 0x7F));
        let footer = match header[5] & ID3V2_FOOTER_FLAG {
            0 => 0,
            _ => ID3V2_HEADER_BYTES,
        };

        return Some(Some(ID3V2_HEADER_BYTES + size + footer));
    }

    let v1 = bytes.starts_with(b"TAG") || (bytes.len() < 3 && b"TAG".starts_with(bytes));
    match (v1, ends) {
        (true, true) if bytes.len() == ID3V1_BYTES => Some(Some(ID3V1_BYTES)),
        (true, false) if bytes.len() <= ID3V1_BYTES => Some(None),
        _ => None,
    }
}
