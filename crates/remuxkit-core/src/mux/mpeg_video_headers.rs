use memchr::memmem;

use super::piped_entry::FRAME_RATES;

/// The prefix of every start code (ISO/IEC 13818-2, 5.3)
const START_CODE_PREFIX: [u8; 3] = [0, 0, 1];

/// The start code value of a picture (ISO/IEC 13818-2, table 6-1)
const PICTURE_START: u8 = 0x00;

/// The start code value of a sequence header
const SEQUENCE_HEADER: u8 = 0xB3;

/// The start code value of an extension
const EXTENSION_START: u8 = 0xB5;

/// The start code value of a group of pictures
const GROUP_START: u8 = 0xB8;

/// The extension_start_code_identifier of a sequence extension (ISO/IEC
/// 13818-2, table 6-2)
const SEQUENCE_EXTENSION: u8 = 1;

/// The extension_start_code_identifier of a sequence display extension
const SEQUENCE_DISPLAY_EXTENSION: u8 = 2;

/// The extension_start_code_identifier of a picture coding extension
const PICTURE_CODING_EXTENSION: u8 = 8;

/// The bytes after its start code that a sequence header needs to state its
/// frame_rate_code: twelve bits of width, twelve of height and four of the
/// aspect ratio come first (ISO/IEC 13818-2, 6.2.2.1)
const SEQUENCE_HEADER_BYTES: usize = 4;

/// The bytes after its start code that a sequence extension needs to state
/// frame_rate_extension_d, its last field read (ISO/IEC 13818-2, 6.2.2.3)
const SEQUENCE_EXTENSION_BYTES: usize = 6;

/// The bytes after its start code that a picture header needs to state its
/// picture_coding_type (ISO/IEC 13818-2, 6.2.3)
const PICTURE_HEADER_BYTES: usize = 2;

/// The bytes after its start code that a picture coding extension needs to
/// state repeat_first_field (ISO/IEC 13818-2, 6.2.3.1)
const PICTURE_CODING_EXTENSION_BYTES: usize = 4;

/// The pictures of a packet whose headers are kept. A frame is two field
/// pictures at the most
const MOST_PICTURES: usize = 2;

/// Where each start code of `bytes` lies, with the value that names it
fn start_codes(bytes: &[u8]) -> impl Iterator<Item = (usize, u8)> + '_ {
    let found = memmem::find_iter(bytes, &START_CODE_PREFIX);

    found.filter_map(|at| Some((at, *bytes.get(at + START_CODE_PREFIX.len())?)))
}

/// What a sequence header and its extension state of the frames that
/// follow it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Sequence {
    /// The frame rate, as frames over seconds. A sequence extension scales
    /// the rate of frame_rate_code by frame_rate_extension_n + 1 over
    /// frame_rate_extension_d + 1 (ISO/IEC 13818-2, 6.3.3)
    pub(super) frame_rate: (u64, u64),
    /// Whether a sequence extension follows the header. A stream of ISO/IEC
    /// 11172-2 has none
    pub(super) extended: bool,
    /// Whether progressive_sequence is set. A sequence of ISO/IEC 11172-2
    /// holds progressive frames alone
    pub(super) progressive: bool,
}

/// The picture_coding_type of a picture (ISO/IEC 13818-2, table 6-12)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Coding {
    Intra,
    Predictive,
    Bidirectional,
}

/// The picture_structure of a picture (ISO/IEC 13818-2, table 6-14)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Structure {
    TopField,
    BottomField,
    Frame,
}

/// What a picture header and its picture coding extension state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Picture {
    pub(super) temporal_reference: u16,
    pub(super) coding: Coding,
    /// `None` for a picture without a picture coding extension, as each
    /// picture of ISO/IEC 11172-2 is
    pub(super) extension: Option<PictureExtension>,
}

/// The fields of a picture coding extension that time the picture
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PictureExtension {
    pub(super) structure: Structure,
    pub(super) top_field_first: bool,
    pub(super) repeat_first_field: bool,
}

impl Picture {
    /// Whether the picture is one field of a frame
    pub(super) fn is_a_field(&self) -> bool {
        (self.extension).is_some_and(|extension| extension.structure != Structure::Frame)
    }
}

/// What the headers of one packet of a stream of ISO/IEC 13818-2 or 11172-2
/// state, in the packet's order
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PacketHeaders {
    /// The sequence that a sequence header of the packet starts
    pub(super) sequence: Option<Sequence>,
    /// The packet's first pictures
    pub(super) pictures: [Option<Picture>; MOST_PICTURES],
    /// The count of the packet's pictures, those past the first two too
    pub(super) picture_count: usize,
}

/// Why the headers of a packet do not read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnreadHeader {
    /// A sequence header cut short, or one whose frame_rate_code is
    /// forbidden or reserved
    Sequence,
    /// A sequence extension cut short
    SequenceExtension,
    /// A picture header cut short
    Picture,
    /// A picture whose picture_coding_type is not I, P or B. A D picture of
    /// ISO/IEC 11172-2 is among them
    PictureCoding(u8),
    /// A picture coding extension cut short
    PictureCodingExtension,
}

impl std::fmt::Display for UnreadHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnreadHeader::Sequence => f.write_str("a sequence header that cannot be read"),
            UnreadHeader::SequenceExtension => {
                f.write_str("a sequence extension that cannot be read")
            }
            UnreadHeader::Picture => f.write_str("a picture header that cannot be read"),
            UnreadHeader::PictureCoding(coding) => {
                write!(
                    f,
                    "a picture of picture_coding_type {coding}, which is not I, P or B"
                )
            }
            UnreadHeader::PictureCodingExtension => {
                f.write_str("a picture coding extension that cannot be read")
            }
        }
    }
}

/// The sequence that `header`, the bytes after a sequence header's start
/// code, starts
fn sequence_of(header: &[u8]) -> Result<Sequence, UnreadHeader> {
    let header = header.get(..SEQUENCE_HEADER_BYTES);
    let code = header.map_or(0, |header| usize::from(header[3] & 0x0F));
    let rate = code.checked_sub(1).and_then(|code| FRAME_RATES.get(code));
    let Some(frame_rate) = rate.copied() else {
        return Err(UnreadHeader::Sequence);
    };

    Ok(Sequence {
        frame_rate,
        extended: false,
        progressive: true,
    })
}

/// `sequence` with what `extension`, the bytes after a sequence
/// extension's start code, states
fn extended_by(sequence: Sequence, extension: &[u8]) -> Result<Sequence, UnreadHeader> {
    let Some(extension) = extension.get(..SEQUENCE_EXTENSION_BYTES) else {
        return Err(UnreadHeader::SequenceExtension);
    };

    // progressive_sequence follows the identifier and eight bits of
    // profile_and_level_indication
    let progressive = extension[1] & 0x08 != 0;
    // low_delay, then two bits of frame_rate_extension_n and five of
    // frame_rate_extension_d
    let n = u64::from((extension[5] >> 5) & 0x03);
    let d = u64::from(extension[5] & 0x1F);
    let (frames, seconds) = sequence.frame_rate;

    Ok(Sequence {
        frame_rate: (frames * (n + 1), seconds * (d + 1)),
        extended: true,
        progressive,
    })
}

/// The picture that `header`, the bytes after a picture's start code,
/// states. The header starts with ten bits of temporal_reference, then
/// three of picture_coding_type
fn picture_of(header: &[u8]) -> Result<Picture, UnreadHeader> {
    let Some(header) = header.get(..PICTURE_HEADER_BYTES) else {
        return Err(UnreadHeader::Picture);
    };

    let temporal_reference = u16::from(header[0]) << 2 | u16::from(header[1] >> 6);
    let coding = match (header[1] >> 3) & 0x07 {
        1 => Coding::Intra,
        2 => Coding::Predictive,
        3 => Coding::Bidirectional,
        other => return Err(UnreadHeader::PictureCoding(other)),
    };

    Ok(Picture {
        temporal_reference,
        coding,
        extension: None,
    })
}

/// What `extension`, the bytes after a picture coding extension's start
/// code, states. Four bits of identifier and sixteen of f_codes come first,
/// then intra_dc_precision and picture_structure
fn picture_extension_of(extension: &[u8]) -> Result<PictureExtension, UnreadHeader> {
    let Some(extension) = extension.get(..PICTURE_CODING_EXTENSION_BYTES) else {
        return Err(UnreadHeader::PictureCodingExtension);
    };

    let structure = match extension[2] & 0x03 {
        1 => Structure::TopField,
        2 => Structure::BottomField,
        3 => Structure::Frame,
        _ => return Err(UnreadHeader::PictureCodingExtension),
    };

    Ok(PictureExtension {
        structure,
        top_field_first: extension[3] & 0x80 != 0,
        repeat_first_field: extension[3] & 0x02 != 0,
    })
}

/// What the headers of `packet` state. A sequence extension is read where
/// a sequence header of the packet lies ahead of it, and a picture coding
/// extension where a picture of the packet lies ahead of it
pub(super) fn headers_of(packet: &[u8]) -> Result<PacketHeaders, UnreadHeader> {
    let mut headers = PacketHeaders {
        sequence: None,
        pictures: [None; MOST_PICTURES],
        picture_count: 0,
    };
    for (at, value) in start_codes(packet) {
        let body = &packet[at + START_CODE_PREFIX.len() + 1..];
        match value {
            SEQUENCE_HEADER => headers.sequence = Some(sequence_of(body)?),
            EXTENSION_START => {
                let identifier = body.first().map(|byte| byte >> 4);
                let last = headers.picture_count.checked_sub(1);
                let last = last
                    .and_then(|last| headers.pictures.get_mut(last))
                    .and_then(Option::as_mut);
                match (identifier, headers.sequence, last) {
                    (Some(SEQUENCE_EXTENSION), Some(sequence), _) => {
                        headers.sequence = Some(extended_by(sequence, body)?);
                    }
                    (Some(PICTURE_CODING_EXTENSION), _, Some(picture)) => {
                        picture.extension = Some(picture_extension_of(body)?);
                    }
                    _ => {}
                }
            }
            PICTURE_START => {
                let picture = picture_of(body)?;
                if let Some(free) = headers.pictures.get_mut(headers.picture_count) {
                    *free = Some(picture);
                }
                headers.picture_count += 1;
            }
            _ => {}
        }
    }

    Ok(headers)
}

/// Whether `head`, the first bytes of a stream, holds a sequence header
/// ahead of the stream's first picture, and that picture is an I picture.
/// `false` for a head that ends ahead of its first picture
pub(crate) fn starts_at_an_i_picture(head: &[u8]) -> bool {
    let mut sequence_header = false;
    for (at, value) in start_codes(head) {
        match value {
            SEQUENCE_HEADER => sequence_header = true,
            PICTURE_START => {
                let picture = picture_of(&head[at + START_CODE_PREFIX.len() + 1..]);
                return sequence_header
                    && picture.is_ok_and(|picture| picture.coding == Coding::Intra);
            }
            _ => {}
        }
    }

    false
}

/// Where the first start code of `bytes` lies
pub(super) fn first_start_code(bytes: &[u8]) -> Option<usize> {
    memmem::find(bytes, &START_CODE_PREFIX)
}

/// The first sequence header of `bytes`, as mkvmerge writes it as a
/// track's CodecPrivate and CodecState. That is the header, then each
/// sequence extension and sequence display extension that follows it. Each
/// runs up to the next start code. User data and other extensions between
/// them are left out (`src/output/p_mpeg1_2.cpp`).
///
/// `None` where `bytes` hold no sequence header. `None` too where they end
/// before the group of pictures or the picture that follows it
pub(super) fn sequence_header_as_mkvmerge_writes_it(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut codes = start_codes(bytes).skip_while(|(_, value)| *value != SEQUENCE_HEADER);
    let (mut at, mut value) = codes.next()?;
    let mut header = Vec::new();
    for (next, next_value) in codes {
        let identifier = bytes
            .get(at + START_CODE_PREFIX.len() + 1)
            .map(|byte| byte >> 4);
        let kept = match value {
            SEQUENCE_HEADER => true,
            EXTENSION_START => matches!(
                identifier,
                Some(SEQUENCE_EXTENSION | SEQUENCE_DISPLAY_EXTENSION)
            ),
            _ => false,
        };
        if kept {
            header.extend_from_slice(&bytes[at..next]);
        }
        if matches!(next_value, GROUP_START | PICTURE_START | SEQUENCE_HEADER) {
            return Some(header);
        }

        (at, value) = (next, next_value);
    }

    None
}
