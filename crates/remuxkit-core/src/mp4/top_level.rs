use std::io::{self, Read, Seek, SeekFrom};

use flate2::read::ZlibDecoder;

use super::boxes::{BoxHeader, BoxPath, Container, FourCc};
use super::{FileRefusal, Mp4Error};

/// The largest `moov` the reader reads into memory, with the `moof` boxes
/// of a fragmented file. A 3-hour film with a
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
    /// Each `moof` in the order of the file: where it starts, and its body
    pub(super) fragments: Vec<(u64, Vec<u8>)>,
    /// A `moof` that does not fit in the file ended the walk
    pub(super) ends_inside_a_moof: bool,
    /// The file ends with fewer bytes than a box's header takes, after
    /// its last whole box
    pub(super) ends_inside_a_header: bool,
}

/// Walks the top-level boxes of `input` with seeks, from its start to its
/// end, and reads the first `moov` and every `moof`. `sidx` and `mfra` are
/// not read, as mkvmerge reads neither. A malformed box ends the walk once
/// the `moov` is read, so the rest of a cut file is left alone
pub(super) fn read_top_level<R: Read + Seek>(input: &mut R) -> Result<TopLevel, Mp4Error> {
    let file_length = input.seek(SeekFrom::End(0))?;
    let mut movie = None;
    let mut quicktime = None;
    let mut fragments = Vec::new();
    let mut read_bytes = 0u64;
    let mut ends_inside_a_moof = false;
    let mut ended_early = false;
    let mut at = 0;
    while file_length - at >= 8 {
        let (header, size) = match read_header(input, at, file_length - at) {
            Ok(header) => header,
            // the path of a top-level box is its type
            Err(Mp4Error::Malformed { path, .. }) if movie.is_some() => {
                ends_inside_a_moof = path == "moof";
                ended_early = true;
                break;
            }
            Err(error) => return Err(error),
        };
        let body_at = at + u64::from(header.length);
        let body_length = size - u64::from(header.length);

        match &header.kind.0 {
            b"moov" if movie.is_none() => {
                read_bytes = read_bytes.saturating_add(body_length);
                if read_bytes > MOST_MOVIE_BYTES {
                    return Err(Mp4Error::MovieTooLarge(size));
                }

                movie = Some(plain_movie(read_body(input, body_at, body_length)?)?);
            }
            b"moof" => {
                read_bytes = read_bytes.saturating_add(body_length);
                if read_bytes > MOST_MOVIE_BYTES {
                    return Err(Mp4Error::MovieTooLarge(read_bytes));
                }

                fragments.push((at, read_body(input, body_at, body_length)?));
            }
            b"ftyp" if quicktime.is_none() => {
                let length = body_length.min(MOST_FILE_TYPE_BYTES);
                quicktime = Some(names_quicktime(&read_body(input, body_at, length)?));
            }
            // `mdat`, `free`, `skip`, `wide` and boxes the reader does not know
            _ => {}
        }

        at += size;
    }

    Ok(TopLevel {
        movie: movie.ok_or(Mp4Error::NoMovie)?,
        quicktime: quicktime.unwrap_or(true),
        file_length,
        fragments,
        ends_inside_a_moof,
        ends_inside_a_header: at < file_length && !ended_early,
    })
}

/// `body`, the body of a `moov`, as its boxes. QuickTime may hold them
/// compressed: a `cmov` of a `dcom`, which names the compressor, and a
/// `cmvd`, the size of the whole `moov` and then its compressed bytes.
/// mkvmerge and ffmpeg inflate one that zlib made
/// (`r_qtmp4.cpp:437-507, 616-621`; `libavformat/mov.c`, `mov_read_cmov`).
/// mkvmerge goes on where the data inflates to another size than the one
/// stated, and reads tracks that lie beside the `cmov`. Here the first is
/// refused, and the `cmov` alone is read
fn plain_movie(body: Vec<u8>) -> Result<Vec<u8>, Mp4Error> {
    let path = BoxPath::top(b"moov");
    let Some(compressed) = Container::read(&body, &path)?.first(b"cmov") else {
        return Ok(body);
    };

    let path = path.child(b"cmov");
    let compressed = Container::read(compressed, &path)?;
    if compressed.required(b"dcom")?.get(..4) != Some(b"zlib") {
        return Err(FileRefusal::CompressedMovie.into());
    }

    let data_path = path.child(b"cmvd");
    let cut_short = || data_path.malformed("it is cut short");
    let (size, data) =
        (compressed.required(b"cmvd")?.split_first_chunk::<4>()).ok_or_else(cut_short)?;
    let size = u64::from(u32::from_be_bytes(*size));
    if size > MOST_MOVIE_BYTES {
        return Err(Mp4Error::MovieTooLarge(size));
    }

    // a byte past the size it states shows data that inflates to more.
    // The bytes are taken as they inflate: a few kilobytes can state any
    // size
    let mut plain = Vec::new();
    let inflated = ZlibDecoder::new(data)
        .take(size + 1)
        .read_to_end(&mut plain);
    if inflated.is_err() || plain.len() as u64 != size {
        return Err(data_path.malformed("its data does not decompress to its stated size"));
    }

    // what it holds is a whole `moov` box
    let not_a_movie = || data_path.malformed("its data is not a moov box");
    let header = BoxHeader::parse(&plain).ok_or_else(not_a_movie)?;
    let whole = header.size_within(size, &data_path)?;
    if &header.kind.0 != b"moov" {
        return Err(not_a_movie());
    }

    plain.truncate(whole as usize);
    plain.drain(..usize::from(header.length));

    Ok(plain)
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
