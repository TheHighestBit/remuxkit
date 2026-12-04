/// How the comment header of a Vorbis stream starts: its packet type and
/// `vorbis` (the Vorbis I specification, 5.2.1)
const VORBIS_COMMENT_HEADER: &[u8] = b"\x03vorbis";

/// How the comment header of an Opus stream starts (RFC 7845, 5.2)
const OPUS_TAGS: &[u8] = b"OpusTags";

/// A comment of a comment header: its name and its value, as the header
/// holds them
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Comment {
    pub(crate) name: Vec<u8>,
    pub(crate) value: Vec<u8>,
}

impl Comment {
    /// The field the comment's name names, as mkvmerge reads it: the part
    /// ahead of a `-`, in capitals, without its spaces
    /// (`src/common/tags/vorbis.cpp`)
    pub(crate) fn field(&self) -> String {
        let field = self
            .name
            .split(|byte| *byte == b'-')
            .next()
            .unwrap_or_default();
        let field = String::from_utf8_lossy(field).to_uppercase();

        field.replace(' ', "")
    }
}

/// The little-endian 32 bits at `at` of `bytes`, as an index
fn length_at(bytes: &[u8], at: usize) -> Option<usize> {
    let field = bytes.get(at..at.checked_add(4)?)?;

    usize::try_from(u32::from_le_bytes(*field.first_chunk()?)).ok()
}

/// The comments of the comment header `packet` of a Vorbis or an Opus
/// stream, in their order. A vendor string and a count of comments follow
/// the header's start, each behind its length (the Vorbis I specification,
/// 5.2.1, RFC 7845, 5.2). A comment without `=` names no field, and is left
/// out, as mkvmerge leaves it out. `None` for a header that does not read
pub(crate) fn comments_of_header(packet: &[u8]) -> Option<Vec<Comment>> {
    let mut at = match packet {
        _ if packet.starts_with(OPUS_TAGS) => OPUS_TAGS.len(),
        _ if packet.starts_with(VORBIS_COMMENT_HEADER) => VORBIS_COMMENT_HEADER.len(),
        _ => return None,
    };
    let vendor = length_at(packet, at)?;
    at = at.checked_add(4 + vendor)?;
    let count = length_at(packet, at)?;
    at += 4;

    let mut comments = Vec::new();
    for _ in 0..count {
        let length = length_at(packet, at)?;
        let comment = packet.get(at + 4..(at + 4).checked_add(length)?)?;
        at += 4 + length;
        if let Some(split) = comment.iter().position(|byte| *byte == b'=') {
            comments.push(Comment {
                name: comment[..split].to_vec(),
                value: comment[split + 1..].to_vec(),
            });
        }
    }

    Some(comments)
}
