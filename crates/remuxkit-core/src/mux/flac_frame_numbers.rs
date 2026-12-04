use std::fmt;

/// The bit of a FLAC frame header's second byte that says the frame states
/// the number of its first sample. A frame without it states its own number
/// (the FLAC format, "Frame header")
const VARIABLE_BLOCKING: u8 = 0x01;

/// What the header of a FLAC frame states of the frame's place in its
/// stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlacFrameNumber {
    /// The frame's number, from 0, in a stream of a fixed block size
    Frame(u64),
    /// The number of the frame's first sample, from 0, in a stream of
    /// variable block sizes
    Sample(u64),
}

impl fmt::Display for FlacFrameNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlacFrameNumber::Frame(number) => write!(f, "frame number {number}"),
            FlacFrameNumber::Sample(number) => write!(f, "first sample {number}"),
        }
    }
}

/// The number that the header of the FLAC frame `frame` states. `None` for
/// a header that does not read.
///
/// The number follows the header's first four bytes. It is coded as UTF-8
/// codes a character. The leading ones of its first byte count its bytes,
/// and each later byte holds 6 bits behind the bits `10`
pub(super) fn flac_frame_number(frame: &[u8]) -> Option<FlacFrameNumber> {
    let header = frame.get(..5)?;
    // the sync code, then a reserved bit
    if header[0] != 0xFF || header[1] & 0xFE != 0xF8 {
        return None;
    }

    let first = header[4];
    let (bytes, mut number) = match first.leading_ones() {
        0 => (1, u64::from(first)),
        ones @ 2..=7 => (ones as usize, u64::from(first & (0x7F >> ones))),
        _ => return None,
    };
    for byte in frame.get(5..4 + bytes)? {
        if byte & 0xC0 != 0x80 {
            return None;
        }

        number = number << 6 | u64::from(byte & 0x3F);
    }

    Some(match header[1] & VARIABLE_BLOCKING {
        0 => FlacFrameNumber::Frame(number),
        _ => FlacFrameNumber::Sample(number),
    })
}

/// The hold of a FLAC stream's frames to the numbers their headers state.
/// The first frame is frame 0, or starts at sample 0. Each later frame is
/// the next frame, or starts where the frame before it ends
#[derive(Debug, Default)]
pub(super) struct FlacFrameNumbers {
    /// What the next frame states, once a frame was held
    next: Option<FlacFrameNumber>,
    /// The frames held so far
    frames: u64,
}

impl FlacFrameNumbers {
    /// Holds `frame`, the stream's next frame, which holds `samples`.
    ///
    /// Fails by name where the frame's header does not read, and where its
    /// number is not the one the frames before it give. A frame is then
    /// missing, or the stream does not start at its start
    pub(super) fn hold(&mut self, frame: &[u8], samples: u64) -> Result<(), String> {
        let nth = self.frames;
        let Some(stated) = flac_frame_number(frame) else {
            return Err(format!("the header of FLAC frame {nth} does not read"));
        };
        let expected = self.next.unwrap_or(match stated {
            FlacFrameNumber::Frame(_) => FlacFrameNumber::Frame(0),
            FlacFrameNumber::Sample(_) => FlacFrameNumber::Sample(0),
        });
        if stated != expected {
            return Err(format!(
                "FLAC frame {nth} states {stated}, where {expected} is next. A frame of the \
                 stream is missing, or the stream does not start at its start"
            ));
        }

        self.next = Some(match stated {
            FlacFrameNumber::Frame(number) => FlacFrameNumber::Frame(number + 1),
            FlacFrameNumber::Sample(number) => FlacFrameNumber::Sample(number + samples),
        });
        self.frames += 1;

        Ok(())
    }
}
