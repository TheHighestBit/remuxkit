use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::piped_sound::{FLAC_MARKER, flac_stream_info};

/// The types of FLAC metadata block that mkvmerge leaves out of a FLAC
/// track's CodecPrivate: PADDING and PICTURE (`src/input/r_flac.cpp`)
const FLAC_BLOCKS_LEFT_OUT: [u8; 2] = [1, 6];

/// The flag of the last metadata block, in a FLAC block header's first byte
const FLAC_LAST_BLOCK: u8 = 0x80;

/// A TTA file's header starts with this ID
const TTA_ID: &[u8] = b"TTA1";

/// The bytes of a TTA file's header up to its data length, and where that
/// length lies in it
const TTA_HEADER_BYTES: usize = 18;
const TTA_SAMPLES_AT: usize = 14;

/// A FLAC or a TTA file may start with an ID3v2 tag. The tag's header
/// starts with this
const ID3V2_ID: &[u8] = b"ID3";

/// The bytes of an ID3v2 tag's header, and of its footer where its flags
/// say it has one (ID3v2.4, 3.1 and 3.4)
const ID3V2_HEADER_BYTES: u64 = 10;

/// The flag of an ID3v2 tag's footer
const ID3V2_FOOTER: u8 = 0x10;

/// The CodecPrivate mkvmerge writes of the FLAC file at `path`: the marker,
/// and each of the file's metadata blocks but its PADDING and PICTURE, the
/// last of them marked last (`src/input/r_flac.cpp`). An ID3v2 tag ahead
/// of the marker is passed over. `None` for a file whose header does not
/// read
pub(super) fn flac_codec_private_of_file(path: &Path) -> Option<Vec<u8>> {
    let mut file = opened_after_id3v2(path)?;
    let mut marker = [0; 4];
    file.read_exact(&mut marker).ok()?;
    if marker != FLAC_MARKER {
        return None;
    }

    let mut private = FLAC_MARKER.to_vec();
    let mut last_kept = None;
    loop {
        let mut header = [0; 4];
        file.read_exact(&mut header).ok()?;
        let length = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        if FLAC_BLOCKS_LEFT_OUT.contains(&(header[0] & !FLAC_LAST_BLOCK)) {
            file.seek_relative(length.into()).ok()?;
        } else {
            last_kept = Some(private.len());
            private.push(header[0] & !FLAC_LAST_BLOCK);
            private.extend_from_slice(&header[1..]);
            let mut block = vec![0; length as usize];
            file.read_exact(&mut block).ok()?;
            private.extend(block);
        }
        if header[0] & FLAC_LAST_BLOCK != 0 {
            break;
        }
    }
    private[last_kept?] |= FLAC_LAST_BLOCK;

    // the first block is the STREAMINFO
    (private.get(FLAC_MARKER.len()) == Some(&0)).then_some(private)
}

/// The sample rate that the STREAMINFO of the FLAC file at `path` states,
/// read as the mux reads the file's header (`flac_codec_private_of_file`).
/// `None` for a file whose header does not read
pub(crate) fn flac_stated_rate_of_file(path: &Path) -> Option<u64> {
    let private = flac_codec_private_of_file(path)?;

    flac_stream_info(&private).map(|(_, _, rate)| rate)
}

/// The file at `path`, opened, and read up to the end of the ID3v2 tag it
/// starts with. A file without one is read from its start. mkvmerge passes
/// over such a tag ahead of FLAC and TTA (`src/input/r_flac.cpp`,
/// `src/input/r_tta.cpp`)
fn opened_after_id3v2(path: &Path) -> Option<BufReader<File>> {
    let mut file = BufReader::new(File::open(path).ok()?);
    let mut start = [0; ID3V2_HEADER_BYTES as usize];
    file.read_exact(&mut start).ok()?;
    let tag_end = match start.starts_with(ID3V2_ID) {
        true => {
            // four bytes of seven bits each (ID3v2.4, 6.2)
            let size = start[6..]
                .iter()
                .fold(0, |size, byte| size << 7 | u64::from(*byte & 0x7F));
            let footer = (start[5] & ID3V2_FOOTER != 0) as u64 * ID3V2_HEADER_BYTES;
            ID3V2_HEADER_BYTES + size + footer
        }
        false => 0,
    };
    file.seek(SeekFrom::Start(tag_end)).ok()?;

    Some(file)
}

/// The samples of each channel that the header of the TTA file at `path`
/// states: its data length, 32 bits little-endian after the ID, the
/// format, the channels, the bits a sample and the rate (TTA's format)
pub(super) fn tta_samples_of_file(path: &Path) -> Option<u64> {
    let mut file = opened_after_id3v2(path)?;
    let mut header = [0; TTA_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    let samples = u32::from_le_bytes(*header[TTA_SAMPLES_AT..].first_chunk()?);

    header.starts_with(TTA_ID).then_some(samples.into())
}
