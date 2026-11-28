use std::io::{self, Write};

use super::DecodedFrame;

/// The marker each segment of a SUP file starts with
const MARKER: [u8; 2] = *b"PG";

/// The bytes in front of each segment: the marker, then a 4-byte
/// presentation time and a 4-byte decoding time
const HEAD_BYTES: usize = 10;

/// The bytes a segment's type and its size take
const SEGMENT_HEAD_BYTES: usize = 3;

/// Writes PGS segments into a SUP file. Each segment's presentation time
/// is its frame's time at 90 kHz, cut to 32 bits. Its decoding time is 0
pub(super) struct PgsWriter<W> {
    pub(super) out: W,
}

impl<W: Write> PgsWriter<W> {
    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        let presentation = (i128::from(frame.timestamp) * 9 / 100_000) as u32;
        let mut head = [0; HEAD_BYTES];
        head[..2].copy_from_slice(&MARKER);
        head[2..6].copy_from_slice(&presentation.to_be_bytes());

        // A segment that runs past the frame ends with it. Fewer bytes than
        // a segment's head are no segment
        let data = frame.data;
        let mut at = 0;
        while at + SEGMENT_HEAD_BYTES <= data.len() {
            let size = u16::from_be_bytes([data[at + 1], data[at + 2]]);
            let size = (usize::from(size) + SEGMENT_HEAD_BYTES).min(data.len() - at);
            self.out.write_all(&head)?;
            self.out.write_all(&data[at..at + size])?;
            at += size;
        }

        Ok(())
    }
}
