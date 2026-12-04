use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use super::ogg_comments::comments_of_header;
use super::{ContainerInfo, OggFacts};

/// The format, as ffprobe names it, of an Ogg file
const OGG_FORMAT: &str = "ogg";

/// How each page of an Ogg file starts (RFC 3533, 6)
const CAPTURE_PATTERN: &[u8] = b"OggS";

/// The bytes of a page's header ahead of its segment table (RFC 3533, 6)
const PAGE_HEADER_BYTES: usize = 27;

/// The flag of a page whose first packet goes on from the page before, in
/// the header_type_flag (RFC 3533, 6)
const CONTINUES_A_PACKET: u8 = 0x01;

/// The flag of a page that begins a logical stream
const BEGINS_A_STREAM: u8 = 0x02;

/// A segment of this many bytes goes on in the next one. A shorter segment
/// ends its packet (RFC 3533, 6)
const WHOLE_SEGMENT: u8 = 255;

/// The bytes of the reader's buffer. A page holds 65,307 bytes at the most
const BUFFERED_BYTES: usize = 1 << 16;

/// The bytes of the buffer that the walk of a file's pages reads through.
/// The pass over a page's body then lies inside the buffer, and the file is
/// read once, in order. A buffer of one page's header makes each pass a
/// seek. Such a walk of 951 MB read from the disk took 2.29 s, against
/// 0.74 s through this buffer [measured]
const WALKED_BYTES: usize = 1 << 20;

/// The most bytes of the first stream's pages that the read of its first
/// packets reads. A comment header may hold a cover picture in base64. A
/// FLAC PICTURE block holds 16 MiB at the most, which base64 writes in
/// 21.3 MiB. A packet that never ends is read no further than this
const MOST_HEADER_PACKET_BYTES: usize = 32 << 20;

/// How an Opus stream's identification header starts, and where it states
/// the input sample rate, 32 bits little-endian (RFC 7845, 5.1)
const OPUS_HEAD: &[u8] = b"OpusHead";
const INPUT_RATE_AT: usize = 12;

/// How the name of a comment starts that mkvmerge reads as a chapter's, in
/// any case (`src/input/r_ogm.cpp`)
const CHAPTER: &str = "CHAPTER";

/// The header of a page of an Ogg file, and its segment table
struct PageHeader {
    flags: u8,
    serial: u32,
    sequence: u32,
    segments: Vec<u8>,
}

impl PageHeader {
    /// The bytes of the page after its header
    fn body_bytes(&self) -> usize {
        self.segments
            .iter()
            .map(|segment| usize::from(*segment))
            .sum()
    }
}

/// The page header that `file` stands at. `None` at the file's end. Fails
/// for bytes that are no page header, and for a file that ends inside one
fn read_page_header(file: &mut impl Read) -> io::Result<Option<PageHeader>> {
    let mut header = [0; PAGE_HEADER_BYTES];
    let mut read = 0;
    while read < header.len() {
        match file.read(&mut header[read..])? {
            0 if read == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            more => read += more,
        }
    }
    // the capture pattern, then a stream_structure_version of 0
    if !header.starts_with(CAPTURE_PATTERN) || header[4] != 0 {
        let reason = "bytes that are no Ogg page lie where a page starts";
        return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
    }

    let mut segments = vec![0; usize::from(header[26])];
    file.read_exact(&mut segments)?;

    Ok(Some(PageHeader {
        flags: header[5],
        serial: u32::from_le_bytes([header[14], header[15], header[16], header[17]]),
        sequence: u32::from_le_bytes([header[18], header[19], header[20], header[21]]),
        segments,
    }))
}

/// Passes over `bytes` bytes of `file`
fn pass_over(file: &mut BufReader<File>, bytes: usize) -> io::Result<()> {
    let bytes = i64::try_from(bytes).map_err(|_| io::ErrorKind::InvalidData)?;

    file.seek_relative(bytes)
}

/// What the Ogg file at `path` holds of logical streams and chapters. A page
/// that begins a stream counts one. A stream's page whose sequence number is
/// not one more than the stream's page before is a page after a missing
/// one. A segment shorter than 255 bytes ends a packet of the first stream.
/// The first stream's first packet is its identification header, and
/// its second packet its comment header, where the stream is of Opus or
/// Vorbis. Fails for a file whose pages do not read
/// from its start to its end
pub(crate) fn ogg_facts_of_file(path: &Path) -> io::Result<OggFacts> {
    let mut file = BufReader::with_capacity(WALKED_BYTES, File::open(path)?);
    let mut facts = OggFacts {
        streams: 0,
        missing_page: false,
        chapter_comments: false,
        opus_rate_unspecified: false,
        packets: 0,
    };
    let mut sequences: HashMap<u32, u32> = HashMap::new();
    let mut first_serial = None;
    while let Some(page) = read_page_header(&mut file)? {
        if page.flags & BEGINS_A_STREAM != 0 {
            facts.streams = facts.streams.saturating_add(1);
        }
        let before = sequences.insert(page.serial, page.sequence);
        facts.missing_page |= before.is_some_and(|before| before.wrapping_add(1) != page.sequence);
        if *first_serial.get_or_insert(page.serial) == page.serial {
            let ends = page
                .segments
                .iter()
                .filter(|segment| **segment < WHOLE_SEGMENT);
            facts.packets = facts.packets.saturating_add(ends.count() as u64);
        }
        pass_over(&mut file, page.body_bytes())?;
    }

    let headers = first_packets_of_file(path, |packets| packets.len() < 2)?;
    let comments = headers.get(1).and_then(|header| comments_of_header(header));
    let names_a_chapter = |name: &[u8]| {
        let start = name.get(..CHAPTER.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(CHAPTER.as_bytes()))
    };
    facts.chapter_comments =
        (comments.iter().flatten()).any(|comment| names_a_chapter(&comment.name));

    let head = headers.first().filter(|head| head.starts_with(OPUS_HEAD));
    let rate = head.and_then(|head| head.get(INPUT_RATE_AT..INPUT_RATE_AT + 4));
    facts.opus_rate_unspecified = rate == Some(&[0; 4]);

    Ok(facts)
}

/// The first packets of the first logical stream of the Ogg file at `path`,
/// in their order. The read goes on while `read_on` says so of the packets
/// read, and stops at the file's end. Fails for a file whose pages do not
/// read up to there, and where the stream's pages read hold more than
/// `MOST_HEADER_PACKET_BYTES`
pub(crate) fn first_packets_of_file(
    path: &Path,
    read_on: impl Fn(&[Vec<u8>]) -> bool,
) -> io::Result<Vec<Vec<u8>>> {
    let mut file = BufReader::with_capacity(BUFFERED_BYTES, File::open(path)?);
    let mut packets = Vec::new();
    let mut first_serial = None;
    // the bytes of a packet that goes on in a later page
    let mut open: Option<Vec<u8>> = None;
    let mut bodies_read = 0;
    while read_on(&packets) {
        let Some(page) = read_page_header(&mut file)? else {
            break;
        };
        if *first_serial.get_or_insert(page.serial) != page.serial {
            pass_over(&mut file, page.body_bytes())?;
            continue;
        }

        bodies_read += page.body_bytes();
        if bodies_read > MOST_HEADER_PACKET_BYTES {
            let reason = format!(
                "the first packets of the file's stream do not end in the first \
                 {MOST_HEADER_PACKET_BYTES} bytes of its pages"
            );
            return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
        }

        let mut body = vec![0; page.body_bytes()];
        file.read_exact(&mut body)?;
        // a packet that the page before left open goes on here alone
        if page.flags & CONTINUES_A_PACKET == 0 {
            open = None;
        }
        let mut at = 0;
        for segment in page.segments {
            let bytes = &body[at..at + usize::from(segment)];
            at += usize::from(segment);
            open.get_or_insert_with(Vec::new).extend_from_slice(bytes);
            if segment < WHOLE_SEGMENT {
                packets.extend(open.take());
            }
        }
    }

    Ok(packets)
}

/// What the file `input` holds of logical streams and chapters
/// (`ogg_facts_of_file`), where `container` says it is an Ogg file. `None`
/// for a file of another kind, and for one whose pages do not read.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_ogg_facts(input: &Path, container: &ContainerInfo) -> Option<OggFacts> {
    if container.format.as_deref() != Some(OGG_FORMAT) {
        return None;
    }

    let input = input.to_owned();
    let facts = tokio::task::spawn_blocking(move || ogg_facts_of_file(&input)).await;

    facts.ok()?.ok()
}
