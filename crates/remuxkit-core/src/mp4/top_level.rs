use std::io::{self, Read, Seek, SeekFrom};

use super::boxes::{BoxHeader, BoxPath, FourCc};
use super::{FileRefusal, Mp4Error};

/// The largest `moov` the reader reads into memory. A 3-hour film with a
/// TrueHD track needs about 60 MB, its tables about 55 MB of that. This
/// leaves room for four such tracks, and bounds what a forged size costs.
/// The parse of a real file holds about twice its `moov` at its peak. The
/// parse of a forged `moov` of the smallest tracks holds about four times
/// its size
pub(super) const MOST_MOVIE_BYTES: u64 = 256 << 20;

/// The most of an `ftyp` read. Brands past it are not looked at
const MOST_FILE_TYPE_BYTES: u64 = 4 << 10;

/// What the walk of a file's top-level boxes found
#[derive(Debug)]
pub(super) struct TopLevel {
    /// The body of the first `moov`
    pub(super) movie: Vec<u8>,
    /// The file has no `ftyp`, or names QuickTime's brand in it
    pub(super) quicktime: bool,
    pub(super) file_length: u64,
}

/// Walks the top-level boxes of `input` with seeks, from its start to its
/// end, and reads the first `moov`. A malformed box ends the walk once the
/// `moov` is read, so the rest of a cut file is left alone
pub(super) fn read_top_level<R: Read + Seek>(input: &mut R) -> Result<TopLevel, Mp4Error> {
    let file_length = input.seek(SeekFrom::End(0))?;
    let mut movie = None;
    let mut quicktime = None;
    let mut at = 0;
    while file_length - at >= 8 {
        let (header, size) = match read_header(input, at, file_length - at) {
            Ok(header) => header,
            Err(Mp4Error::Malformed { .. }) if movie.is_some() => break,
            Err(error) => return Err(error),
        };
        let body_at = at + u64::from(header.length);
        let body_length = size - u64::from(header.length);

        match &header.kind.0 {
            b"moov" if movie.is_none() => {
                if body_length > MOST_MOVIE_BYTES {
                    return Err(Mp4Error::MovieTooLarge(size));
                }

                movie = Some(read_body(input, body_at, body_length)?);
            }
            b"ftyp" if quicktime.is_none() => {
                let length = body_length.min(MOST_FILE_TYPE_BYTES);
                quicktime = Some(names_quicktime(&read_body(input, body_at, length)?));
            }
            b"moof" => return Err(FileRefusal::Fragmented.into()),
            // `mdat`, `free`, `skip`, `wide` and boxes the reader does not know
            _ => {}
        }

        at += size;
    }

    Ok(TopLevel {
        movie: movie.ok_or(Mp4Error::NoMovie)?,
        quicktime: quicktime.unwrap_or(true),
        file_length,
    })
}

/// The header of the box at `at`, and the box's size. `room` bytes are
/// left from `at` to the end of the file
fn read_header<R: Read + Seek>(
    input: &mut R,
    at: u64,
    room: u64,
) -> Result<(BoxHeader, u64), Mp4Error> {
    input.seek(SeekFrom::Start(at))?;
    let mut bytes = [0; 16];
    let length = room.min(16) as usize;
    input.read_exact(&mut bytes[..length])?;
    let path = BoxPath::top(FourCc([bytes[4], bytes[5], bytes[6], bytes[7]]));
    // only a 64-bit size can be cut short, with 8 bytes read
    let Some(header) = BoxHeader::parse(&bytes[..length]) else {
        return Err(path.malformed("its 64-bit size is cut short"));
    };
    let size = header.size_within(room, &path)?;

    Ok((header, size))
}

/// The `length` bytes at `at`, which the file holds
fn read_body<R: Read + Seek>(input: &mut R, at: u64, length: u64) -> io::Result<Vec<u8>> {
    let mut body = vec![0; length as usize];
    input.seek(SeekFrom::Start(at))?;
    input.read_exact(&mut body)?;

    Ok(body)
}

/// The body of an `ftyp` names QuickTime's brand, `qt  `, as its major
/// brand or among its compatible brands. The minor version is not a brand
fn names_quicktime(file_type: &[u8]) -> bool {
    let brands = file_type.as_chunks::<4>().0.iter().enumerate();

    brands
        .filter(|(n, _)| *n != 1)
        .any(|(_, brand)| brand == b"qt  ")
}
