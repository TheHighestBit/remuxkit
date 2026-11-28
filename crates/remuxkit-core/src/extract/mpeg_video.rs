use std::io::{self, Write};

use super::DecodedFrame;

/// The start code of a sequence header
const SEQUENCE_HEADER: [u8; 4] = [0, 0, 1, 0xB3];

/// The last byte of an extension's start code. Extensions belong to the
/// sequence header they follow
const EXTENSION: u8 = 0xB5;

/// Writes MPEG-1 and MPEG-2 video. A keyframe that does not start with a
/// sequence header gets the latest one in front
pub(super) struct MpegVideoWriter<W> {
    pub(super) out: W,
    /// The CodecPrivate's, replaced by each keyframe's own and by each
    /// CodecState
    sequence_header: Option<Vec<u8>>,
}

impl<W: Write> MpegVideoWriter<W> {
    pub(super) fn new(out: W, sequence_header: Option<Vec<u8>>) -> MpegVideoWriter<W> {
        MpegVideoWriter {
            out,
            sequence_header,
        }
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        if let Some(state) = frame.codec_state {
            self.sequence_header = Some(state.to_vec());
        }

        if frame.keyframe
            && let Some(stored) = &mut self.sequence_header
        {
            if !frame.data.starts_with(&SEQUENCE_HEADER) {
                self.out.write_all(stored)?;
            } else if let Some(own) = leading_sequence_header(frame.data)
                && own != stored.as_slice()
            {
                *stored = own.to_vec();
            }
        }

        self.out.write_all(frame.data)
    }
}

/// The sequence header `frame` starts with, and its extensions. It runs up
/// to the next start code that is not an extension's. A start code in the
/// frame's last four bytes is not looked for. Without a start code, the
/// header is all of the frame but its last five bytes. `None` for a frame
/// of fewer than 8 bytes
fn leading_sequence_header(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < 8 {
        return None;
    }

    let next_start = (4..frame.len() - 4)
        .find(|&at| frame[at..at + 3] == [0, 0, 1] && frame[at + 3] != EXTENSION);

    Some(&frame[..next_start.unwrap_or(frame.len() - 5)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_runs_to_the_first_start_code_but_an_extension_s() {
        let frame = [
            0, 0, 1, 0xB3, 1, 2, 3, 4, // the header
            0, 0, 1, 0xB5, 5, // an extension
            0, 0, 1, 0xB8, 6, 7, 8, 9, // a group of pictures
        ];
        assert_eq!(leading_sequence_header(&frame), Some(&frame[..13]));
        assert_eq!(leading_sequence_header(&frame[..7]), None);
        assert_eq!(
            leading_sequence_header(&frame[..13]),
            Some(&frame[..8]),
            "no start code but the extension's"
        );
    }
}
