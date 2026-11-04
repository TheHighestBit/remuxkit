use std::fmt;

use super::Mp4Error;

/// A box's type, four bytes that are mostly ASCII letters
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FourCc(pub(crate) [u8; 4]);

impl fmt::Display for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            match byte {
                b' '..=b'~' => write!(f, "{}", char::from(byte))?,
                _ => write!(f, "\\x{byte:02x}")?,
            }
        }

        Ok(())
    }
}

impl fmt::Debug for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl From<&[u8; 4]> for FourCc {
    fn from(kind: &[u8; 4]) -> FourCc {
        FourCc(*kind)
    }
}

/// Where a box sits in the file, for errors: `moov/trak[2]/mdia`
#[derive(Debug, Clone, Copy)]
pub(super) struct BoxPath<'a> {
    parent: Option<&'a BoxPath<'a>>,
    kind: FourCc,
    /// The box's place among its parent's boxes of its kind, from 1. Only
    /// a `trak` is given one
    place: Option<usize>,
}

impl<'a> BoxPath<'a> {
    /// A box at the top level of the file
    pub(super) fn top(kind: impl Into<FourCc>) -> BoxPath<'static> {
        BoxPath {
            parent: None,
            kind: kind.into(),
            place: None,
        }
    }

    pub(super) fn child(&'a self, kind: impl Into<FourCc>) -> BoxPath<'a> {
        BoxPath {
            parent: Some(self),
            kind: kind.into(),
            place: None,
        }
    }

    /// The child of `kind` at `place` among its kind, from 1
    pub(super) fn nth_child(&'a self, kind: impl Into<FourCc>, place: usize) -> BoxPath<'a> {
        BoxPath {
            place: Some(place),
            ..self.child(kind)
        }
    }

    pub(super) fn malformed(&self, reason: impl Into<String>) -> Mp4Error {
        Mp4Error::Malformed {
            path: self.to_string(),
            reason: reason.into(),
        }
    }
}

impl fmt::Display for BoxPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(parent) = self.parent {
            write!(f, "{parent}/")?;
        }

        write!(f, "{}", self.kind)?;
        if let Some(place) = self.place {
            write!(f, "[{place}]")?;
        }

        Ok(())
    }
}

/// A box header: the box's type, and the bytes the header takes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BoxHeader {
    pub(super) kind: FourCc,
    /// 8, or 16 with a 64-bit size
    pub(super) length: u8,
    /// The whole box's bytes, its header included. `None` when the box
    /// runs to the end of its parent or of the file
    pub(super) size: Option<u64>,
}

impl BoxHeader {
    /// The header at the start of `bytes`. `None` when `bytes` ends inside
    /// it
    pub(super) fn parse(bytes: &[u8]) -> Option<BoxHeader> {
        let size = u32::from_be_bytes(*bytes.first_chunk::<4>()?);
        let kind = FourCc(*bytes.get(4..)?.first_chunk::<4>()?);
        let (length, size) = match size {
            0 => (8, None),
            1 => (
                16,
                Some(u64::from_be_bytes(*bytes.get(8..)?.first_chunk()?)),
            ),
            size => (8, Some(u64::from(size))),
        };

        Some(BoxHeader { kind, length, size })
    }

    /// The bytes of the box, its header included, when `room` bytes are
    /// left from its start. Fails when the box is smaller than its header
    /// or runs past `room`
    pub(super) fn size_within(&self, room: u64, path: &BoxPath) -> Result<u64, Mp4Error> {
        let size = self.size.unwrap_or(room);
        if size < u64::from(self.length) {
            return Err(path.malformed(format!(
                "a size of {size} bytes is less than its header's {} bytes",
                self.length
            )));
        }

        if size > room {
            return Err(path.malformed(format!(
                "its {size} bytes run past the {room} bytes left around it"
            )));
        }

        Ok(size)
    }
}

/// A box inside another box's body
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildBox<'a> {
    pub(crate) kind: FourCc,
    /// The box's bytes after its header
    pub(crate) body: &'a [u8],
}

/// The boxes in `body`, in file order. Fewer than 8 bytes at the end are
/// passed over: QuickTime ends some lists of boxes with a 4-byte 0. After
/// an error the walk ends
pub(super) fn children<'a>(
    body: &'a [u8],
    path: &BoxPath,
) -> impl Iterator<Item = Result<ChildBox<'a>, Mp4Error>> {
    let mut rest = body;
    std::iter::from_fn(move || {
        if rest.len() < 8 {
            return None;
        }

        let parsed = BoxHeader::parse(rest)
            .ok_or_else(|| path.malformed("a box's 64-bit size is cut short"))
            .and_then(|header| {
                let child = path.child(header.kind);
                let size = header.size_within(rest.len() as u64, &child)?;
                // the size is at most `rest.len()`, so it fits a usize
                let (whole, after) = rest.split_at(size as usize);
                Ok((header.kind, &whole[usize::from(header.length)..], after))
            });

        Some(match parsed {
            Ok((kind, body, after)) => {
                rest = after;
                Ok(ChildBox { kind, body })
            }
            Err(error) => {
                rest = &[];
                Err(error)
            }
        })
    })
}

/// The boxes in `body`, in file order, once a walk of `children` over
/// `body` has found no error. Such a walk cannot fail
pub(super) fn checked_children(body: &[u8]) -> impl Iterator<Item = ChildBox<'_>> {
    // no error is made, so the path is never shown
    const CHECKED: BoxPath<'static> = BoxPath {
        parent: None,
        kind: FourCc(*b"    "),
        place: None,
    };

    children(body, &CHECKED).map_while(Result::ok)
}

/// A container whose boxes fit in it, to look them up by type. Each lookup
/// walks the boxes again, so nothing is kept per box
pub(super) struct Container<'a, 'p> {
    body: &'a [u8],
    pub(super) path: &'p BoxPath<'p>,
}

impl<'a, 'p> Container<'a, 'p> {
    /// Fails when a box in `body` does not fit in it
    pub(super) fn read(
        body: &'a [u8],
        path: &'p BoxPath<'p>,
    ) -> Result<Container<'a, 'p>, Mp4Error> {
        children(body, path).try_for_each(|child| child.map(drop))?;

        Ok(Container { body, path })
    }

    /// The container's boxes, in file order
    fn boxes(&self) -> impl Iterator<Item = ChildBox<'a>> {
        checked_children(self.body)
    }

    /// The body of the first child of `kind`
    pub(super) fn first(&self, kind: &[u8; 4]) -> Option<&'a [u8]> {
        (self.boxes())
            .find(|child| child.kind.0 == *kind)
            .map(|child| child.body)
    }

    /// The body of the first child of `kind`. Fails when there is none
    pub(super) fn required(&self, kind: &[u8; 4]) -> Result<&'a [u8], Mp4Error> {
        let missing = || (self.path).malformed(format!("it has no {} box", FourCc(*kind)));

        self.first(kind).ok_or_else(missing)
    }

    /// The bodies of the children of `kind`, in file order
    pub(super) fn all(&self, kind: &[u8; 4]) -> impl Iterator<Item = &'a [u8]> {
        let kind = *kind;
        (self.boxes())
            .filter(move |child| child.kind.0 == kind)
            .map(|child| child.body)
    }
}

/// Reads a box's fields in order. Every number is big-endian
pub(super) struct Fields<'a, 'p> {
    bytes: &'a [u8],
    path: &'p BoxPath<'p>,
}

impl<'a, 'p> Fields<'a, 'p> {
    pub(super) fn new(bytes: &'a [u8], path: &'p BoxPath<'p>) -> Fields<'a, 'p> {
        Fields { bytes, path }
    }

    /// The next `length` bytes
    pub(super) fn take(&mut self, length: usize) -> Result<&'a [u8], Mp4Error> {
        let Some((taken, rest)) = self.bytes.split_at_checked(length) else {
            return Err(self.path.malformed(format!(
                "it ends {} bytes into a field of {length} bytes",
                self.bytes.len()
            )));
        };
        self.bytes = rest;

        Ok(taken)
    }

    pub(super) fn skip(&mut self, length: usize) -> Result<(), Mp4Error> {
        self.take(length).map(drop)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Mp4Error> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);

        Ok(array)
    }

    pub(super) fn u8(&mut self) -> Result<u8, Mp4Error> {
        Ok(self.array::<1>()?[0])
    }

    pub(super) fn u16(&mut self) -> Result<u16, Mp4Error> {
        self.array().map(u16::from_be_bytes)
    }

    pub(super) fn i16(&mut self) -> Result<i16, Mp4Error> {
        self.array().map(i16::from_be_bytes)
    }

    pub(super) fn u32(&mut self) -> Result<u32, Mp4Error> {
        self.array().map(u32::from_be_bytes)
    }

    pub(super) fn i32(&mut self) -> Result<i32, Mp4Error> {
        self.array().map(i32::from_be_bytes)
    }

    pub(super) fn u64(&mut self) -> Result<u64, Mp4Error> {
        self.array().map(u64::from_be_bytes)
    }

    pub(super) fn fourcc(&mut self) -> Result<FourCc, Mp4Error> {
        self.array().map(FourCc)
    }

    /// The nine numbers of an `mvhd` or `tkhd` matrix
    pub(super) fn matrix(&mut self) -> Result<[i32; 9], Mp4Error> {
        let mut matrix = [0; 9];
        for value in &mut matrix {
            *value = self.i32()?;
        }

        Ok(matrix)
    }

    /// A full box's version and its 24 bits of flags
    pub(super) fn version_and_flags(&mut self) -> Result<(u8, u32), Mp4Error> {
        let word = self.u32()?;

        Ok(((word >> 24) as u8, word & 0xFF_FFFF))
    }

    /// A 32-bit field, or a 64-bit one in version 1 of a full box
    pub(super) fn u32_or_u64(&mut self, version: u8) -> Result<u64, Mp4Error> {
        match version {
            1 => self.u64(),
            _ => self.u32().map(u64::from),
        }
    }

    /// Passes over the creation and modification times of `mvhd`, `tkhd`
    /// or `mdhd`. They take 64 bits each in version 1, and 32 bits else
    pub(super) fn skip_creation_and_modification_times(
        &mut self,
        version: u8,
    ) -> Result<(), Mp4Error> {
        self.skip(if version == 1 { 16 } else { 8 })
    }

    /// The bytes of `count` table entries of `width` bytes each. Fails
    /// when the box holds fewer
    pub(super) fn entries(&mut self, count: u32, width: usize) -> Result<&'a [u8], Mp4Error> {
        let room = self.bytes.len() / width;
        if count as usize > room {
            return Err(self.path.malformed(format!(
                "{count} entries of {width} bytes do not fit in its last {} bytes",
                self.bytes.len()
            )));
        }

        self.take(count as usize * width)
    }

    /// The bytes not read yet
    pub(super) fn rest(self) -> &'a [u8] {
        self.bytes
    }
}

/// The big-endian `u32` at `at` in `bytes`. Each caller passes a whole
/// table entry, which holds it
pub(super) fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);

    u32::from_be_bytes(word)
}
