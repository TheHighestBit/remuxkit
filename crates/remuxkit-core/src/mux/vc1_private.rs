use muxkit::{TrackEntry, id};

/// The CodecID of a picture whose CodecPrivate is a BITMAPINFOHEADER
const VFW_CODEC_ID: &[u8] = b"V_MS/VFW/FOURCC";

/// The bytes of a BITMAPINFOHEADER, and where its biCompression lies
const BITMAPINFOHEADER_BYTES: usize = 40;
const COMPRESSION_AT: usize = 16;

/// The FourCC of VC-1 of the Advanced profile
const WVC1: &[u8; 4] = b"WVC1";

/// The start code of a unit of VC-1, ahead of its type, and the types of a
/// sequence header and of an entry point (SMPTE 421M, annex E)
const START_CODE: [u8; 3] = [0, 0, 1];
const SEQUENCE_HEADER: u8 = 0x0F;
const ENTRY_POINT: u8 = 0x0E;

/// The units of `bytes`, each from its start code up to the next start
/// code. A unit's last byte holds the 1 of its flushing bits (SMPTE 421M,
/// annex E). The zero bytes after it are no part of it. A transport stream
/// may put one ahead of a start code
fn units(bytes: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = (bytes.windows(3).enumerate())
        .filter(|(_, code)| *code == START_CODE)
        .map(|(at, _)| at)
        .collect();
    let ends = starts.iter().skip(1).copied().chain([bytes.len()]);
    let unit = |(start, end): (&usize, usize)| {
        let unit = &bytes[*start..end];
        let last = unit.iter().rposition(|byte| *byte != 0);

        &unit[..last.map_or(0, |last| last + 1)]
    };

    starts.iter().zip(ends).map(unit).collect()
}

/// The largest coded width and height that `header`, a sequence header of
/// the Advanced profile from its start code, states. Each is 12 bits of
/// half the size, less 1, after 16 bits of profile, level and fields of
/// post-processing (SMPTE 421M, 6.1). An emulation prevention byte, a 3
/// after two zero bytes, is passed over
fn coded_size(header: &[u8]) -> Option<(u32, u32)> {
    let mut unescaped = Vec::with_capacity(5);
    let mut zeros = 0;
    for byte in header.get(4..)?.iter().copied() {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        unescaped.push(byte);
        if unescaped.len() == 5 {
            break;
        }
    }
    let five: [u8; 5] = unescaped.try_into().ok()?;
    let bits = five
        .iter()
        .fold(0, |bits, byte| bits << 8 | u64::from(*byte));
    let half = |shift: u32| ((bits >> shift) & 0xFFF) as u32 + 1;

    Some((half(12) * 2, half(0) * 2))
}

/// `entry` with the CodecPrivate mkvmerge writes for VC-1 of the Advanced
/// profile, where ffmpeg's holds a sequence header and an entry point.
///
/// mkvmerge's is a BITMAPINFOHEADER of the largest coded size, followed by
/// a byte of 0, the sequence header, and the first entry point after it
/// (`src/output/p_vc1.cpp`). Its biSize counts the whole CodecPrivate. Its
/// planes are 1 and its bits a pixel 24. Its image size is the size's
/// pixels times 3, and each of its resolutions is 1 pixel a metre.
///
/// ffmpeg's BITMAPINFOHEADER counts itself alone and states no resolution.
/// ffmpeg follows it with every sequence header and entry point its read
/// found ahead of the first frame, and no byte of 0 [measured]
pub(super) fn restate_the_vc1_codec_private(entry: &mut TrackEntry) {
    let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
    let end = codec_id.iter().rposition(|byte| *byte != 0);
    if codec_id[..end.map_or(0, |end| end + 1)] != *VFW_CODEC_ID {
        return;
    }

    let Some(private) = entry.codec_private() else {
        return;
    };
    let compression = private.get(COMPRESSION_AT..COMPRESSION_AT + 4);
    let Some(headers) = private.get(BITMAPINFOHEADER_BYTES..) else {
        return;
    };
    if compression != Some(WVC1) {
        return;
    }

    let units = units(headers);
    let of_type = |unit: &[u8], kind: u8| unit.get(3) == Some(&kind);
    let Some(at) = (units.iter()).position(|unit| of_type(unit, SEQUENCE_HEADER)) else {
        return;
    };
    let sequence_header = units[at];
    let entry_point = units[at..].iter().find(|unit| of_type(unit, ENTRY_POINT));
    let Some(entry_point) = entry_point else {
        return;
    };
    let Some((width, height)) = coded_size(sequence_header) else {
        return;
    };

    let size = BITMAPINFOHEADER_BYTES + 1 + sequence_header.len() + entry_point.len();
    let mut restated = Vec::with_capacity(size);
    // biSize, biWidth, biHeight, biPlanes, biBitCount, biCompression,
    // biSizeImage, biXPelsPerMeter, biYPelsPerMeter, biClrUsed and
    // biClrImportant, little-endian
    restated.extend((size as u32).to_le_bytes());
    restated.extend(width.to_le_bytes());
    restated.extend(height.to_le_bytes());
    restated.extend(1u16.to_le_bytes());
    restated.extend(24u16.to_le_bytes());
    restated.extend(WVC1);
    restated.extend((width * height * 3).to_le_bytes());
    restated.extend(1u32.to_le_bytes());
    restated.extend(1u32.to_le_bytes());
    restated.extend([0; 8]);
    restated.push(0);
    restated.extend_from_slice(sequence_header);
    restated.extend_from_slice(entry_point);

    entry.set_child(id::CODEC_PRIVATE, Some(&restated));
}
