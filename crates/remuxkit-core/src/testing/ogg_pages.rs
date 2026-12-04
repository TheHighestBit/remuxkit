use std::ops::Range;

/// The flag of a page that begins a logical stream (RFC 3533, 6)
pub const BEGINS_A_STREAM: u8 = 0x02;

/// The flag of a page that ends a logical stream
pub const ENDS_A_STREAM: u8 = 0x04;

/// The CRC-32 of an Ogg page, its CRC field 0: the polynomial 0x04C11DB7,
/// from 0, with no reflection and no final XOR (RFC 3533, 6)
fn page_crc(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for byte in page {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            crc = match crc & 0x8000_0000 {
                0 => crc << 1,
                _ => crc << 1 ^ 0x04C1_1DB7,
            };
        }
    }

    crc
}

/// A page of the logical stream `serial` that holds `packets`, each whole,
/// with `flags`, the granule position `granule` and the sequence number
/// `sequence` (RFC 3533, 6). Each packet is laced in segments of 255 bytes
/// and one shorter
pub fn ogg_page(flags: u8, granule: i64, serial: u32, sequence: u32, packets: &[&[u8]]) -> Vec<u8> {
    let mut lacing = Vec::new();
    for packet in packets {
        lacing.extend(std::iter::repeat_n(255, packet.len() / 255));
        lacing.push((packet.len() % 255) as u8);
    }

    ogg_page_laced(flags, granule, serial, sequence, &lacing, &packets.concat())
}

/// A page of the logical stream `serial` whose segment table is `lacing`
/// and whose body is `body`, with `flags`, the granule position `granule`
/// and the sequence number `sequence` (RFC 3533, 6)
pub fn ogg_page_laced(
    flags: u8,
    granule: i64,
    serial: u32,
    sequence: u32,
    lacing: &[u8],
    body: &[u8],
) -> Vec<u8> {
    let mut page = b"OggS".to_vec();
    page.extend([0, flags]);
    page.extend(granule.to_le_bytes());
    page.extend(serial.to_le_bytes());
    page.extend(sequence.to_le_bytes());
    page.extend([0; 4]);
    page.push(lacing.len() as u8);
    page.extend_from_slice(lacing);
    page.extend_from_slice(body);
    let crc = page_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());

    page
}

/// Where each page of the Ogg file `file` lies, by the lengths its headers
/// state
pub fn ogg_pages_of(file: &[u8]) -> Vec<Range<usize>> {
    let mut pages = Vec::new();
    let mut at = 0;
    while let Some(header) = file.get(at..at + 27) {
        let segments = usize::from(header[26]);
        let lacing = &file[at + 27..at + 27 + segments];
        let end = at + 27 + segments + lacing.iter().map(|byte| usize::from(*byte)).sum::<usize>();
        pages.push(at..end);
        at = end;
    }

    pages
}
