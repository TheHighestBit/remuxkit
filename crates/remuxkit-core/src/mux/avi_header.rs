use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// The most bytes of an AVI file's header list that are read. A header of
/// a few streams holds a few KiB. An OpenDML index of each stream stands
/// in it too, and holds 16 bytes for each of its index chunks
const MOST_HEADER_BYTES: u32 = 16 << 20;

/// The bytes of a chunk's code and size
pub(super) const CHUNK_HEAD_BYTES: usize = 8;

/// The most chunks ahead of an AVI file's header list that the read passes
/// over. A file holds a `JUNK` chunk or a few lists there, or none. The read
/// of the frames' list for their first pictures stops at as many
const MOST_CHUNKS_AHEAD: u32 = 256;

/// The most bytes of chunks ahead of an AVI file's header list that the
/// read passes over. The read of the frames' list for their first pictures
/// stops at as many
const MOST_BYTES_AHEAD: u64 = 16 << 20;

/// Where a stream header's dwScale lies, ahead of dwRate. fccType,
/// fccHandler, dwFlags, wPriority, wLanguage and dwInitialFrames come
/// first (the AVI RIFF file reference, `AVISTREAMHEADER`)
const SCALE_AT: usize = 20;

/// The rate of a stream timed by the main header's frame period, which
/// counts microseconds
const MICROSECONDS_A_SECOND: u32 = 1_000_000;

/// What the header of an AVI file states of one of its streams
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AviStream {
    /// The stream's fccType: `vids` for a picture, `auds` for sound
    pub(super) kind: [u8; 4],
    /// dwRate ÷ dwScale is the stream's rate: its frames a second for a
    /// picture. Both are 0 where neither the stream nor the main header
    /// states a rate
    pub(super) scale: u32,
    pub(super) rate: u32,
    /// The stream format chunk's data (`strf`). A picture's is a
    /// BITMAPINFOHEADER, and the codec's own header may follow it
    pub(super) format: Vec<u8>,
}

/// A chunk of a RIFF file: its four-character code and its data
struct Chunk<'d> {
    code: [u8; 4],
    data: &'d [u8],
}

/// The chunks of `data`, a list's body. A chunk is its code, its size in 32
/// bits little-endian and its data, padded to an even size. A chunk that
/// runs past the list's end ends the list
fn chunks_of(data: &[u8]) -> Vec<Chunk<'_>> {
    let mut chunks = Vec::new();
    let mut rest = data;
    while let Some((head, after)) = rest.split_first_chunk::<CHUNK_HEAD_BYTES>() {
        let code = [head[0], head[1], head[2], head[3]];
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        let Some(body) = after.get(..size) else {
            break;
        };
        chunks.push(Chunk { code, data: body });
        rest = after.get(size.next_multiple_of(2)..).unwrap_or_default();
    }

    chunks
}

/// The stream of a stream list's body, `strl`: its header `strh` and its
/// format `strf`. `None` for a list of padding, whose header is of type
/// `pads`: ffmpeg numbers no stream for it (`libavformat/avidec.c`).
///
/// A stream that states a scale or a rate of 0 is timed by the main
/// header's frame period of `frame_period` microseconds, as ffmpeg times it
fn stream_of(list: &[u8], frame_period: u32) -> Result<Option<AviStream>, String> {
    let chunks = chunks_of(list);
    let find = |code: &[u8; 4]| {
        chunks
            .iter()
            .find(|chunk| chunk.code == *code)
            .map(|chunk| chunk.data)
    };
    let header = find(b"strh").ok_or("a stream list holds no stream header")?;
    let word = |at: usize| {
        let bytes = header
            .get(at..at + 4)
            .ok_or("a stream header is cut short")?;
        Ok::<u32, &str>(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let kind = word(0)?.to_le_bytes();
    if &kind == b"pads" {
        return Ok(None);
    }

    let format = find(b"strf").ok_or("a stream list holds no stream format")?;
    let (mut scale, mut rate) = (word(SCALE_AT)?, word(SCALE_AT + 4)?);
    if (scale == 0 || rate == 0) && frame_period > 0 {
        (scale, rate) = (frame_period, MICROSECONDS_A_SECOND);
    }

    Ok(Some(AviStream {
        kind,
        scale,
        rate,
        format: format.to_vec(),
    }))
}

/// The body of the header list, `hdrl`, of the AVI file read from `file`,
/// whose form's head was read. It is the first list of its type among the
/// form's chunks. Chunks ahead of it, as `JUNK`, are passed over, as
/// ffmpeg reads them. Fails at the list of the frames, `movi`, and at the
/// file's end. Fails too past `MOST_CHUNKS_AHEAD` chunks ahead of it, and
/// past `MOST_BYTES_AHEAD` bytes of them
fn header_list(file: &mut (impl Read + Seek)) -> Result<Vec<u8>, String> {
    let mut bytes_ahead = 0u64;
    for _ in 0..=MOST_CHUNKS_AHEAD {
        let mut head = [0; CHUNK_HEAD_BYTES];
        file.read_exact(&mut head)
            .map_err(|_| "it holds no header list")?;
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        let mut skipped = u64::from(size) + u64::from(size % 2);
        if &head[..4] == b"LIST" {
            let mut kind = [0; 4];
            file.read_exact(&mut kind)
                .map_err(|_| "it holds no header list")?;
            match &kind {
                b"hdrl" if size > MOST_HEADER_BYTES => {
                    return Err(format!("its header list states {size} bytes"));
                }
                b"hdrl" => {
                    let mut list = vec![0; (size as usize).saturating_sub(4)];
                    file.read_exact(&mut list)
                        .map_err(|_| "its header list is cut short")?;

                    return Ok(list);
                }
                b"movi" => return Err("it holds no header list ahead of its frames".to_owned()),
                _ => skipped = skipped.saturating_sub(4),
            }
        }

        bytes_ahead += CHUNK_HEAD_BYTES as u64 + u64::from(size) + u64::from(size % 2);
        if bytes_ahead > MOST_BYTES_AHEAD {
            return Err(format!(
                "it holds more than {} MiB of chunks ahead of its header list",
                MOST_BYTES_AHEAD >> 20
            ));
        }

        let skipped = i64::try_from(skipped).unwrap_or(i64::MAX);
        file.seek(SeekFrom::Current(skipped))
            .map_err(|error| error.to_string())?;
    }

    Err(format!(
        "it holds more than {MOST_CHUNKS_AHEAD} chunks ahead of its header list"
    ))
}

/// The streams of the AVI file at `path`, in the order of its header list
/// `hdrl`, which is the order ffmpeg numbers them in. Fails where the
/// file's head does not read so
pub(super) fn avi_streams(path: &Path) -> Result<Vec<AviStream>, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;

    avi_streams_of(&mut BufReader::new(file))
}

/// The streams of the AVI file read from `file` from its start, as
/// `avi_streams` gives them. The read stops at the header list's end
pub(super) fn avi_streams_of(file: &mut (impl Read + Seek)) -> Result<Vec<AviStream>, String> {
    let mut form = [0; 12];
    file.read_exact(&mut form)
        .map_err(|_| "it is cut short ahead of its header list")?;
    if &form[..4] != b"RIFF" || &form[8..] != b"AVI " {
        return Err("it is no RIFF form of AVI".to_owned());
    }

    let list = header_list(file)?;
    let chunks = chunks_of(&list);
    // the main header's first field is dwMicroSecPerFrame
    let main = chunks.iter().find(|chunk| &chunk.code == b"avih");
    let period = main.and_then(|main| main.data.first_chunk::<4>());
    let frame_period = period.map_or(0, |period| u32::from_le_bytes(*period));
    let lists = chunks.iter().filter(|chunk| &chunk.code == b"LIST");
    let lists = lists.filter_map(|list| list.data.strip_prefix(b"strl"));

    lists
        .filter_map(|list| stream_of(list, frame_period).transpose())
        .collect()
}
