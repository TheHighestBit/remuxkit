use std::io::{self, Read};

use super::Error;
use super::id::{self, Id};

/// An element's ID and size as the file stores them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub id: Id,
    /// `None` when unknown: the element runs until one that cannot be its
    /// child
    pub size: Option<u64>,
    /// How many bytes the size takes. A resized header keeps it where the
    /// size fits, so an element written back unchanged is the same bytes
    pub size_length: u8,
}

impl Header {
    /// Element `id` of `size` bytes, its size in as few bytes as it takes
    pub fn new(id: Id, size: u64) -> Header {
        Header {
            id,
            size: Some(size),
            size_length: vint_length(size),
        }
    }

    /// Element `id` with an eight-byte size, for writing again in place
    /// once the size is known
    pub fn sized_later(id: Id) -> Header {
        Header {
            id,
            size: Some(0),
            size_length: 8,
        }
    }

    /// The header at the start of `bytes`
    pub fn parse(bytes: &[u8]) -> Result<Header, Error> {
        let cut = || Error::Format("an element header is cut short".to_owned());
        let first = *bytes.first().ok_or_else(cut)?;
        let id_length = marker_length(first);
        if id_length > 4 {
            return Err(Error::Format(format!(
                "an element ID starts with {first:#04x}"
            )));
        }

        let id = bytes.get(..id_length).ok_or_else(cut)?;
        let (size, size_length) = match read_vint(&bytes[id_length..]) {
            Some(vint) => vint,
            None if bytes.len() > id_length => {
                let first = bytes[id_length];
                return Err(Error::Format(format!(
                    "an element size starts with {first:#04x}"
                )));
            }
            None => return Err(cut()),
        };

        Ok(Header {
            id: id.iter().fold(0, |id, b| id << 8 | Id::from(*b)),
            size: (size != all_ones(size_length)).then_some(size),
            size_length,
        })
    }

    /// The header `input` reads next. `None` at the end of the input
    pub fn read(input: &mut impl Read) -> Result<Option<Header>, Error> {
        let mut bytes = [0; 12];
        match input.read_exact(&mut bytes[..1]) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            read => read?,
        }

        // the rest of the ID and the size's first byte, then the rest of the size
        let id_length = marker_length(bytes[0]).min(4);
        read_rest(input, &mut bytes[1..=id_length])?;
        let end = id_length + marker_length(bytes[id_length]).min(8);
        read_rest(input, &mut bytes[id_length + 1..end])?;

        Header::parse(&bytes[..end]).map(Some)
    }

    /// The bytes the ID and the size take
    #[expect(
        clippy::len_without_is_empty,
        reason = "a header takes two bytes or more"
    )]
    pub fn len(&self) -> usize {
        id_length(self.id) + usize::from(self.size_length)
    }

    /// This header with `size`, in the size's old length where it fits
    pub fn resized(self, size: u64) -> Header {
        let size_length = if size < all_ones(self.size_length) {
            self.size_length
        } else {
            vint_length(size)
        };

        Header {
            size: Some(size),
            size_length,
            ..self
        }
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.id.to_be_bytes()[4 - id_length(self.id)..]);
        let size = self.size.unwrap_or(all_ones(self.size_length));
        write_vint(out, size, self.size_length);
    }
}

/// One child of a master
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Child<'a> {
    pub header: Header,
    /// Where the child starts in the master's data
    pub at: usize,
    /// The whole element, its header included
    pub bytes: &'a [u8],
    pub data: &'a [u8],
}

/// The children of the master whose data is `data`, in order. A child of
/// unknown size, or one that runs past `data`, fails
pub fn children(data: &[u8]) -> Result<Vec<Child<'_>>, Error> {
    let mut children = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let child = child(data, at)?;
        at += child.bytes.len();
        children.push(child);
    }

    Ok(children)
}

/// The child at `at` in `data`
pub fn child(data: &[u8], at: usize) -> Result<Child<'_>, Error> {
    let header = Header::parse(&data[at..])?;
    let Some(size) = header.size else {
        let id = header.id;
        return Err(Error::Format(format!(
            "element {id:#x} has an unknown size inside a master"
        )));
    };
    let start = at + header.len();
    let end = usize::try_from(size)
        .ok()
        .and_then(|size| start.checked_add(size))
        .filter(|end| *end <= data.len())
        .ok_or_else(|| Error::Format(format!("element {:#x} runs past its parent", header.id)))?;

    Ok(Child {
        header,
        at,
        bytes: &data[at..end],
        data: &data[start..end],
    })
}

/// An unsigned integer element's value. No bytes is 0
pub fn read_uint(data: &[u8]) -> Result<u64, Error> {
    if data.len() > 8 {
        return Err(Error::Format(format!(
            "an unsigned integer of {} bytes",
            data.len()
        )));
    }

    Ok(data.iter().fold(0, |value, b| value << 8 | u64::from(*b)))
}

/// A signed integer element's value. No bytes is 0
pub fn read_int(data: &[u8]) -> Result<i64, Error> {
    if data.len() > 8 {
        let length = data.len();
        return Err(Error::Format(format!("a signed integer of {length} bytes")));
    }

    // the first byte carries the sign into the bytes above it
    let sign = match data.first() {
        Some(first) if first & 0x80 != 0 => -1,
        _ => 0,
    };

    Ok(data
        .iter()
        .fold(sign, |value, b| value << 8 | i64::from(*b)))
}

/// A float element's value. No bytes is 0
pub fn read_float(data: &[u8]) -> Result<f64, Error> {
    match *data {
        [] => Ok(0.0),
        [a, b, c, d] => Ok(f64::from(f32::from_be_bytes([a, b, c, d]))),
        [a, b, c, d, e, f, g, h] => Ok(f64::from_be_bytes([a, b, c, d, e, f, g, h])),
        _ => Err(Error::Format(format!("a float of {} bytes", data.len()))),
    }
}

/// The first child `id` of the master whose data is `data`. The children
/// are walked one at a time, and those after it are not read
pub fn first_child(data: &[u8], id: Id) -> Result<Option<Child<'_>>, Error> {
    let mut at = 0;
    while at < data.len() {
        let found = child(data, at)?;
        if found.header.id == id {
            return Ok(Some(found));
        }
        at += found.bytes.len();
    }

    Ok(None)
}

/// The children of the master whose data is `data`, in order, up to the
/// first that cannot be read
pub fn readable_children(data: &[u8]) -> Vec<Child<'_>> {
    let mut readable = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let Ok(found) = child(data, at) else {
            break;
        };
        at += found.bytes.len();
        readable.push(found);
    }

    readable
}

/// The first child `id` among `children`
pub fn find_child<'a, 'b>(children: &'b [Child<'a>], id: Id) -> Option<&'b Child<'a>> {
    children.iter().find(|child| child.header.id == id)
}

/// The value of the first unsigned integer `id` among `children`
pub fn uint_child(children: &[Child], id: Id) -> Result<Option<u64>, Error> {
    find_child(children, id)
        .map(|c| read_uint(c.data))
        .transpose()
}

/// The value of the first float `id` among `children`
pub fn float_child(children: &[Child], id: Id) -> Result<Option<f64>, Error> {
    find_child(children, id)
        .map(|c| read_float(c.data))
        .transpose()
}

/// The header of the next child of a master, read from `input`. `left` is
/// the bytes the master has left, and loses the child's. A child of unknown
/// size, or one that runs past the master, fails
pub fn read_child_header(input: &mut impl Read, left: &mut u64) -> Result<Header, Error> {
    let header = Header::read(input)?
        .ok_or_else(|| Error::Format("the file ends inside an element".to_owned()))?;
    let size = header
        .size
        .ok_or_else(|| Error::Format(format!("element {:#x} has an unknown size", header.id)))?;
    *left = (size.checked_add(header.len() as u64))
        .and_then(|whole| left.checked_sub(whole))
        .ok_or_else(|| Error::Format(format!("element {:#x} runs past its parent", header.id)))?;

    Ok(header)
}

/// Element `id` holding `data`
pub fn write_element(out: &mut Vec<u8>, id: Id, data: &[u8]) {
    Header::new(id, data.len() as u64).write(out);
    out.extend_from_slice(data);
}

/// Element `id` holding `value` in as few bytes as it takes
pub fn write_uint(out: &mut Vec<u8>, id: Id, value: u64) {
    write_element(out, id, &value.to_be_bytes()[8 - uint_length(value)..]);
}

/// The fewest bytes that hold `value`, one at least
pub(crate) fn uint_length(value: u64) -> usize {
    8 - (value.leading_zeros() / 8).min(7) as usize
}

/// Element `id` holding the signed `value` in as few bytes as it takes
pub fn write_int(out: &mut Vec<u8>, id: Id, value: i64) {
    write_element(out, id, &value.to_be_bytes()[8 - int_length(value)..]);
}

/// The fewest bytes that hold the signed `value`: the bytes that only
/// repeat the sign are left out
pub(crate) fn int_length(value: i64) -> usize {
    let sign_bits = match value < 0 {
        true => value.leading_ones(),
        false => value.leading_zeros(),
    };

    8 - ((sign_bits - 1) / 8) as usize
}

/// `child` with `value`, in as many bytes as its old value took where it
/// fits, so an unchanged value is the same bytes
pub fn write_uint_like(out: &mut Vec<u8>, child: &Child, value: u64) {
    let length = child.data.len();
    if length > 8 || (length < 8 && value >> (8 * length) != 0) {
        return write_uint(out, child.header.id, value);
    }

    child.header.resized(length as u64).write(out);
    out.extend_from_slice(&value.to_be_bytes()[8 - length..]);
}

/// The bytes a CRC-32 element takes
const CRC_LENGTH: usize = 6;

/// The master `header` names, resized to hold `data`. With `crc`, a
/// CRC-32 of `data` comes first, as the master's first child
pub fn write_master(out: &mut Vec<u8>, header: Header, crc: bool, data: &[u8]) {
    let size = data.len() + if crc { CRC_LENGTH } else { 0 };
    header.resized(size as u64).write(out);

    if crc {
        write_crc(out, data);
    }
    out.extend_from_slice(data);
}

/// The master `header` names, rebuilt from its `data` child by child.
/// `write` is given each child but a CRC-32, and the master's data so far.
/// A CRC-32 first child keeps its place, computed anew over the rest. One
/// anywhere else is left out, since it may only come first
pub fn rebuild<'a>(
    out: &mut Vec<u8>,
    header: Header,
    data: &'a [u8],
    mut write: impl FnMut(&mut Vec<u8>, Child<'a>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut body = Vec::new();
    let header = rebuild_to_end(&mut body, header, data, |out, rebuilt| match rebuilt {
        Rebuilt::Child(child) => write(out, child),
        Rebuilt::End => Ok(()),
    })?;
    header.write(out);
    out.extend(body);

    Ok(())
}

/// What `rebuild_to_end` gives its `write`
pub enum Rebuilt<'a> {
    /// A child of the master
    Child(Child<'a>),
    /// The master's end, where `write` adds new children after the last
    /// child
    End,
}

/// The data of `rebuild`'s master, with `write` called once more after
/// the last child. The master then takes the children that `write` adds
/// at its end.
///
/// The data replaces what `body` held. Returns `header` with the data's
/// size
pub fn rebuild_to_end<'a>(
    body: &mut Vec<u8>,
    header: Header,
    data: &'a [u8],
    mut write: impl FnMut(&mut Vec<u8>, Rebuilt<'a>) -> Result<(), Error>,
) -> Result<Header, Error> {
    let elements = children(data)?;
    let crc = elements.first().is_some_and(|c| c.header.id == id::CRC_32);
    body.clear();
    body.reserve(data.len());
    if crc {
        body.resize(CRC_LENGTH, 0);
    }
    for child in elements {
        if child.header.id != id::CRC_32 {
            write(body, Rebuilt::Child(child))?;
        }
    }

    write(body, Rebuilt::End)?;
    if crc {
        let mut element = Vec::with_capacity(CRC_LENGTH);
        write_crc(&mut element, &body[CRC_LENGTH..]);
        body[..CRC_LENGTH].copy_from_slice(&element);
    }

    Ok(header.resized(body.len() as u64))
}

/// Whether `data`, the data of a master, matches the CRC-32 it starts with.
/// A master that starts with none matches
pub(crate) fn crc_32_holds(data: &[u8]) -> Result<bool, Error> {
    if data.is_empty() {
        return Ok(true);
    }

    let first = Header::parse(data)?;
    let value_at = first.len();
    let value = (data.get(value_at..value_at + 4))
        .filter(|_| first.id == id::CRC_32 && first.size == Some(4));

    Ok(value.is_none_or(|value| crc32fast::hash(&data[value_at + 4..]).to_le_bytes() == value))
}

/// A CRC-32 element over `data`
pub(crate) fn write_crc(out: &mut Vec<u8>, data: &[u8]) {
    write_element(out, id::CRC_32, &crc32fast::hash(data).to_le_bytes());
}

/// A Void of exactly `length` bytes, its header included. No element takes
/// one byte, so `length` is 2 at least
pub fn write_void(out: &mut Vec<u8>, length: usize) {
    debug_assert!(length >= 2, "a Void of {length} bytes");
    let header = void_header(length as u64);
    header.write(out);
    out.resize(out.len() + length - header.len(), 0);
}

/// The header of a Void of exactly `length` bytes, its header included
pub fn void_header(length: u64) -> Header {
    // a one-byte size holds up to 126, so longer Voids take eight
    let size_length = if length <= 128 { 1 } else { 8 };

    Header {
        id: id::VOID,
        size: Some(length - 1 - size_length),
        size_length: size_length as u8,
    }
}

/// The vint at the start of `bytes`: its value without the marker bit, and
/// its length. `None` when `bytes` ends first or has no marker in its first
/// byte
pub fn read_vint(bytes: &[u8]) -> Option<(u64, u8)> {
    let first = *bytes.first()?;
    let length = marker_length(first);
    if length > 8 {
        return None;
    }
    let rest = bytes.get(1..length)?;
    let value = rest
        .iter()
        .fold(u64::from(first) & 0xFF >> length, |value, b| {
            value << 8 | u64::from(*b)
        });

    Some((value, length as u8))
}

/// `value` as a vint in `length` bytes
pub fn write_vint(out: &mut Vec<u8>, value: u64, length: u8) {
    debug_assert!(value <= all_ones(length), "{value} in {length} bytes");
    let marked = value | 1 << (7 * length);
    out.extend_from_slice(&marked.to_be_bytes()[8 - usize::from(length)..]);
}

/// The fewest bytes `value` takes as a size. All ones is an unknown size,
/// so 127 takes two
pub fn vint_length(value: u64) -> u8 {
    (1..8).find(|&length| value < all_ones(length)).unwrap_or(8)
}

/// The largest value of a vint of `length` bytes. As a size it stands for
/// an unknown size
pub fn all_ones(length: u8) -> u64 {
    (1 << (7 * length)) - 1
}

/// The length a vint or ID starting with `first` gives itself. 9 for 0
fn marker_length(first: u8) -> usize {
    first.leading_zeros() as usize + 1
}

fn id_length(id: Id) -> usize {
    4 - (id.leading_zeros() / 8) as usize
}

/// Fills `bytes` from `input`. Running out is a file that ends inside a
/// header
fn read_rest(input: &mut impl Read, bytes: &mut [u8]) -> Result<(), Error> {
    input.read_exact(bytes).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => {
            Error::Format("the file ends inside an element header".to_owned())
        }
        _ => Error::Io(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SeekHead ffmpeg wrote first in a FEL clip's segment, a CRC-32
    /// its first child
    const SEEK_HEAD: [u8; 86] = [
        0x11, 0x4D, 0x9B, 0x74, 0xD1, 0xBF, 0x84, 0x0C, 0xF3, 0xB2, 0xC9, 0x4D, 0xBB, 0x8B, 0x53,
        0xAB, 0x84, 0x15, 0x49, 0xA9, 0x66, 0x53, 0xAC, 0x81, 0xA1, 0x4D, 0xBB, 0x8B, 0x53, 0xAB,
        0x84, 0x16, 0x54, 0xAE, 0x6B, 0x53, 0xAC, 0x81, 0xF1, 0x4D, 0xBB, 0x8C, 0x53, 0xAB, 0x84,
        0x10, 0x43, 0xA7, 0x70, 0x53, 0xAC, 0x82, 0x04, 0xC3, 0x4D, 0xBB, 0x8C, 0x53, 0xAB, 0x84,
        0x12, 0x54, 0xC3, 0x67, 0x53, 0xAC, 0x82, 0x05, 0x03, 0x4D, 0xBB, 0x8E, 0x53, 0xAB, 0x84,
        0x1C, 0x53, 0xBB, 0x6B, 0x53, 0xAC, 0x84, 0x1F, 0xAD, 0xE6, 0x10,
    ];

    /// The header of the element `bytes` holds, and its children
    fn parts(bytes: &[u8]) -> (Header, Vec<Child<'_>>) {
        let header = Header::parse(bytes).unwrap();
        let data = &bytes[header.len()..];
        (header, children(data).unwrap())
    }

    #[test]
    fn a_vint_of_every_length_reads_back() {
        for length in 1..=8 {
            // the smallest value that needs the length, and the largest it holds
            let smallest = if length == 1 { 0 } else { all_ones(length - 1) };
            for value in [smallest, all_ones(length) - 1] {
                assert_eq!(vint_length(value), length, "{value}");
                let mut out = Vec::new();
                write_vint(&mut out, value, length);
                assert_eq!(out.len(), usize::from(length));
                assert_eq!(read_vint(&out), Some((value, length)));
            }
        }

        // a value written longer than it needs is the same value
        assert_eq!(read_vint(&[0x01, 0, 0, 0, 0, 0, 0, 0x42]), Some((66, 8)));
        assert_eq!(read_vint(&[0x40]), None, "cut short");
        assert_eq!(read_vint(&[0x00, 0x81]), None, "no marker");
    }

    #[test]
    fn an_unknown_size_is_all_ones_at_any_length() {
        for length in 1..=8 {
            let mut bytes = vec![0x1F, 0x43, 0xB6, 0x75];
            write_vint(&mut bytes, all_ones(length), length);
            let header = Header::parse(&bytes).unwrap();
            assert_eq!(header.id, id::CLUSTER);
            assert_eq!((header.size, header.size_length), (None, length));

            let mut out = Vec::new();
            header.write(&mut out);
            assert_eq!(out, bytes);
        }
    }

    #[test]
    fn a_header_is_read_from_the_input_until_it_ends() {
        let mut input: &[u8] = &[0xEC, 0x82, 0xA3, 0x40];
        assert_eq!(
            Header::read(&mut input).unwrap(),
            Some(Header::new(id::VOID, 2))
        );
        assert_eq!(input, [0xA3, 0x40], "the data is left to read");

        assert!(
            matches!(Header::read(&mut input), Err(Error::Format(_))),
            "cut short"
        );
        assert_eq!(Header::read(&mut &[][..]).unwrap(), None);
        let five_byte_id: &[u8] = &[0x08, 1, 2, 3, 4, 0x81];
        assert!(matches!(Header::parse(five_byte_id), Err(Error::Format(_))));
    }

    #[test]
    fn a_master_is_written_back_byte_for_byte() {
        // sizes of eight, one and two bytes, as ffmpeg and mkvmerge mix them
        let mut data = Vec::new();
        let void = Header {
            id: id::VOID,
            size: Some(3),
            size_length: 8,
        };
        void.write(&mut data);
        data.extend([0; 3]);
        write_uint(&mut data, id::TRACK_NUMBER, 1);
        let private = Header {
            id: id::CODEC_PRIVATE,
            size: Some(2),
            size_length: 2,
        };
        private.write(&mut data);
        data.extend([1, 2]);
        let mut entry = Vec::new();
        write_master(
            &mut entry,
            Header::sized_later(id::TRACK_ENTRY),
            false,
            &data,
        );

        let (header, children) = parts(&entry);
        let mut rebuilt = Vec::new();
        for child in &children {
            child
                .header
                .resized(child.data.len() as u64)
                .write(&mut rebuilt);
            rebuilt.extend_from_slice(child.data);
        }
        let mut out = Vec::new();
        write_master(&mut out, header, false, &rebuilt);
        assert_eq!(out, entry);
    }

    /// `element` with every Block's data replaced by `block`, rebuilt from
    /// the Blocks up
    fn replace_blocks(element: &[u8], block: &[u8]) -> Vec<u8> {
        let header = Header::parse(element).unwrap();
        let mut out = Vec::new();
        if header.id == id::BLOCK {
            header.resized(block.len() as u64).write(&mut out);
            out.extend_from_slice(block);
            return out;
        }

        let (_, children) = parts(element);
        let rebuilt: Vec<u8> = children
            .into_iter()
            .flat_map(|child| replace_blocks(child.bytes, block))
            .collect();
        write_master(&mut out, header, false, &rebuilt);
        out
    }

    #[test]
    fn a_grown_child_resizes_its_parents() {
        let mut group = Vec::new();
        write_element(&mut group, id::BLOCK, &[0; 100]);
        let mut cluster = Vec::new();
        write_master(&mut cluster, Header::new(id::BLOCK_GROUP, 0), false, &group);
        let mut small = Vec::new();
        write_master(&mut small, Header::new(id::CLUSTER, 0), false, &cluster);
        assert_eq!(small.len(), 4 + 1 + 1 + 1 + 1 + 1 + 100);

        // 200 bytes take a two-byte size, and so do the masters around them
        let grown = replace_blocks(&small, &[0; 200]);
        let sizes = |bytes: &[u8]| {
            let (cluster, groups) = parts(bytes);
            let (group, blocks) = parts(groups[0].bytes);
            [cluster, group, blocks[0].header].map(|h| (h.size.unwrap(), h.size_length))
        };
        assert_eq!(sizes(&grown), [(206, 2), (203, 2), (200, 2)]);
        assert_eq!(grown.len(), 4 + 2 + 206);

        // shrunk again, the sizes keep their length
        let shrunk = replace_blocks(&grown, &[0; 100]);
        assert_eq!(sizes(&shrunk), [(106, 2), (103, 2), (100, 2)]);
    }

    #[test]
    fn a_crc_32_is_the_one_ffmpeg_wrote() {
        let (header, children) = parts(&SEEK_HEAD);
        let (crc, seeks) = children.split_first().unwrap();
        assert_eq!(crc.header.id, id::CRC_32);
        let after = &SEEK_HEAD[header.len() + crc.bytes.len()..];
        assert_eq!(crc.data, crc32fast::hash(after).to_le_bytes());

        let mut out = Vec::new();
        write_master(&mut out, header, true, after);
        assert_eq!(out, SEEK_HEAD);

        let positions: Vec<u64> = seeks
            .iter()
            .map(|seek| {
                let (_, fields) = parts(seek.bytes);
                assert_eq!(fields[1].header.id, id::SEEK_POSITION);
                read_uint(fields[1].data).unwrap()
            })
            .collect();
        assert_eq!(positions, [161, 241, 1219, 1283, 531_490_320]);
    }

    #[test]
    fn a_segment_size_is_written_again_in_its_eight_bytes() {
        let mut placeholder = Vec::new();
        Header::sized_later(id::SEGMENT).write(&mut placeholder);
        let mut known = Vec::new();
        let size = 531_495_452;
        Header::sized_later(id::SEGMENT)
            .resized(size)
            .write(&mut known);

        assert_eq!(placeholder.len(), known.len());
        assert_eq!(
            known,
            [
                0x18, 0x53, 0x80, 0x67, 0x01, 0, 0, 0, 0x1F, 0xAD, 0xFA, 0x1C
            ]
        );
    }

    #[test]
    fn a_child_must_end_inside_its_parent() {
        let past = children(&[0xEC, 0x80, 0xEC, 0x85, 0, 0]);
        assert!(matches!(past, Err(Error::Format(_))), "after one that fits");

        let unknown = children(&[0x1F, 0x43, 0xB6, 0x75, 0xFF]);
        assert!(matches!(unknown, Err(Error::Format(_))));
    }

    #[test]
    fn an_unsigned_integer_takes_up_to_eight_bytes() {
        assert_eq!(read_uint(&[]).unwrap(), 0);
        assert_eq!(read_uint(&[1, 0]).unwrap(), 256);
        assert_eq!(read_uint(&[0xFF; 8]).unwrap(), u64::MAX);
        assert!(matches!(read_uint(&[0; 9]), Err(Error::Format(_))));

        let mut out = Vec::new();
        write_uint(&mut out, id::TRACK_NUMBER, 0);
        write_uint(&mut out, id::TRACK_NUMBER, 256);
        assert_eq!(out, [0xD7, 0x81, 0, 0xD7, 0x82, 1, 0]);
    }

    #[test]
    fn a_signed_integer_is_written_in_as_few_bytes_as_it_takes() {
        let written = |value: i64| {
            let mut out = Vec::new();
            write_int(&mut out, id::REFERENCE_BLOCK, value);
            out
        };
        assert_eq!(written(-42), [0xFB, 0x81, 0xD6]);
        assert_eq!(written(127), [0xFB, 0x81, 0x7F]);
        assert_eq!(written(128), [0xFB, 0x82, 0x00, 0x80]);
        assert_eq!(written(-129), [0xFB, 0x82, 0xFF, 0x7F]);
        for value in [0, -1, 1, -128, 300, -2016, i64::MIN, i64::MAX] {
            let element = written(value);
            assert_eq!(read_int(&element[2..]).unwrap(), value);
        }
        assert_eq!(read_int(&[]).unwrap(), 0);
    }

    #[test]
    fn a_void_takes_exactly_its_length() {
        for length in [2, 128, 129, 136, 5000] {
            let mut out = Vec::new();
            write_void(&mut out, length);
            assert_eq!(out.len(), length);

            let header = Header::parse(&out).unwrap();
            assert_eq!(header.id, id::VOID);
            assert_eq!(header.len() + header.size.unwrap() as usize, length);
        }
    }
}
