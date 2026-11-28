use std::time::Duration;

use super::Error;
use super::ebml::Child;
use super::id;

/// The CodecID of a FLAC track
const CODEC_ID: &[u8] = b"A_FLAC";

/// A FLAC track's CodecPrivate starts with this marker. One metadata block
/// header and the STREAMINFO follow it
const STREAM_MARKER: &[u8] = b"fLaC";

/// Where the size of the STREAMINFO's shortest frame starts in the
/// CodecPrivate. It takes three bytes
const MIN_FRAME_SIZE_AT: usize = 12;

/// Where the size of the STREAMINFO's longest frame starts in the
/// CodecPrivate. It takes three bytes
const MAX_FRAME_SIZE_AT: usize = 15;

/// Where the STREAMINFO's sample count starts in the CodecPrivate. Its 36
/// bits are the low half of this byte and the four bytes after it
const TOTAL_SAMPLES_AT: usize = 21;

/// The bytes the marker, the block header and the STREAMINFO take
const STREAM_INFO_END: usize = 42;

/// Whether `fields`, the fields of a track entry, are those of a FLAC
/// track
pub(super) fn is_flac(fields: &[Child]) -> bool {
    let codec_id = fields.iter().find(|f| f.header.id == id::CODEC_ID);
    codec_id.is_some_and(|codec_id| codec_id.data == CODEC_ID)
}

/// What the frames of a FLAC track add up to. An encoder that writes to a
/// pipe cannot go back to put these into the STREAMINFO it wrote first
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FlacTotals {
    samples: u64,
    /// The shortest and the longest frame, in bytes
    frame_sizes: Option<(usize, usize)>,
}

impl FlacTotals {
    /// Counts `frame`, one FLAC frame as a block holds it. Returns how
    /// long the frame lasts when its header gives its sample rate
    pub(super) fn add(&mut self, frame: &[u8]) -> Result<Option<Duration>, Error> {
        let samples = block_size(frame)
            .ok_or_else(|| Error::Format("a FLAC frame's header cannot be read".to_owned()))?;
        self.samples += u64::from(samples);
        let length = frame.len();
        let (shortest, longest) = self.frame_sizes.unwrap_or((length, length));
        self.frame_sizes = Some((shortest.min(length), longest.max(length)));

        let rate = sample_rate(frame);
        Ok(rate.map(|rate| Duration::from_secs_f64(f64::from(samples) / f64::from(rate))))
    }

    /// `codec_private` with the totals in its STREAMINFO. The MD5 of the
    /// samples stays zero. A STREAMINFO reads a zero MD5 as unknown
    pub(super) fn finished_codec_private(&self, codec_private: &[u8]) -> Result<Vec<u8>, Error> {
        let is_stream_info = codec_private.starts_with(STREAM_MARKER)
            && codec_private.len() >= STREAM_INFO_END
            && codec_private[STREAM_MARKER.len()] & 0x7F == 0;
        if !is_stream_info {
            return Err(Error::Format(
                "a FLAC track's CodecPrivate does not start with a STREAMINFO".to_owned(),
            ));
        }

        let mut out = codec_private.to_vec();
        if let Some((shortest, longest)) = self.frame_sizes {
            // each is 24 bits wide
            let fields = [(MIN_FRAME_SIZE_AT, shortest), (MAX_FRAME_SIZE_AT, longest)];
            for (at, size) in fields {
                let size = size.min(0x00FF_FFFF) as u32;
                out[at..at + 3].copy_from_slice(&size.to_be_bytes()[1..]);
            }
        }

        // the top 4 of the 36 bits share a byte with the bits per sample
        let samples = self.samples.min((1 << 36) - 1);
        let at = TOTAL_SAMPLES_AT;
        out[at] = out[at] & 0xF0 | (samples >> 32) as u8;
        out[at + 1..at + 5].copy_from_slice(&(samples as u32).to_be_bytes());

        Ok(out)
    }
}

/// The samples of each channel in the FLAC frame `frame`, read from its
/// header. `None` when the header is cut short or is not a FLAC frame
/// header
fn block_size(frame: &[u8]) -> Option<u32> {
    let header = frame.get(..5)?;
    // 14 bits of sync code, a reserved bit, and the blocking strategy
    if header[0] != 0xFF || header[1] & 0xFE != 0xF8 {
        return None;
    }

    // the frame or sample number is coded the way UTF-8 codes a character.
    // The leading ones of its first byte count its bytes
    let number_length = match header[4].leading_ones() as usize {
        0 => 1,
        length @ 2..=7 => length,
        _ => return None,
    };
    let after_number = frame.get(4 + number_length..)?;

    match header[2] >> 4 {
        1 => Some(192),
        code @ 2..=5 => Some(576 << (code - 2)),
        6 => Some(u32::from(*after_number.first()?) + 1),
        7 => {
            let size = after_number.get(..2)?;
            Some(u32::from(u16::from_be_bytes([size[0], size[1]])) + 1)
        }
        code @ 8..=15 => Some(256 << (code - 8)),
        _ => None,
    }
}

/// The sample rate the header of the FLAC frame `frame` gives, in Hz.
/// `None` when the header leaves it to the STREAMINFO or codes it in the
/// bytes after the block size
fn sample_rate(frame: &[u8]) -> Option<u32> {
    let rates = [
        0, 88_200, 176_400, 192_000, 8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000,
    ];
    let code = usize::from(*frame.get(2)? & 0x0F);

    rates.get(code).copied().filter(|rate| *rate != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame of `length` bytes whose header codes its block size as
    /// `code`, with `size` after its one-byte frame number
    fn frame(code: u8, size: &[u8], length: usize) -> Vec<u8> {
        let mut frame = vec![0xFF, 0xF8, code << 4 | 0x09, 0x18, 0x00];
        frame.extend_from_slice(size);
        frame.resize(length, 0);
        frame
    }

    /// The CodecPrivate ffmpeg writes to a pipe for 24-bit stereo at
    /// 44.1 kHz: blocks of 4608 samples, and no totals
    fn piped_codec_private() -> Vec<u8> {
        let mut private = b"fLaC".to_vec();
        private.extend([0x80, 0x00, 0x00, 0x22]);
        private.extend([0x12, 0x00, 0x12, 0x00]);
        private.extend([0x00, 0x00, 0x00, 0x00, 0x6E, 0x5A]);
        private.extend([0x0A, 0xC4, 0x43, 0x70, 0x00, 0x00, 0x00, 0x00]);
        private.extend([0; 16]);
        private
    }

    #[test]
    fn a_frame_header_gives_its_block_size() {
        assert_eq!(block_size(&frame(1, &[], 16)), Some(192));
        assert_eq!(block_size(&frame(5, &[], 16)), Some(4608));
        assert_eq!(block_size(&frame(6, &[0xFF], 16)), Some(256));
        assert_eq!(block_size(&frame(7, &[0x04, 0xFF], 16)), Some(1280));
        assert_eq!(block_size(&frame(8, &[], 16)), Some(256));
        assert_eq!(block_size(&frame(12, &[], 16)), Some(4096));

        // a frame number of three bytes puts the size two bytes later
        let mut late = vec![0xFF, 0xF8, 0x79, 0x18, 0xE0, 0x80, 0x80, 0x04, 0xFF];
        assert_eq!(block_size(&late), Some(1280));
        late.truncate(8);
        assert_eq!(block_size(&late), None, "cut short");

        assert_eq!(block_size(&frame(0, &[], 16)), None, "a reserved size");
        assert_eq!(block_size(&[0xFF, 0xE0, 0x59, 0x18, 0x00]), None);
        assert_eq!(block_size(b"fLaC"), None);
    }

    #[test]
    fn the_totals_go_into_the_stream_info() {
        let mut totals = FlacTotals::default();
        for _ in 0..38 {
            totals.add(&frame(5, &[], 11_000)).unwrap();
        }
        totals.add(&frame(5, &[], 11_182)).unwrap();
        totals.add(&frame(7, &[0x04, 0xFF], 3356)).unwrap();

        // 39 blocks of 4608 samples and one of 1280
        let piped = piped_codec_private();
        let finished = totals.finished_codec_private(&piped).unwrap();
        assert_eq!(finished[..12], piped[..12], "the block sizes stay");
        assert_eq!(finished[12..18], [0x00, 0x0D, 0x1C, 0x00, 0x2B, 0xAE]);
        assert_eq!(
            finished[18..26],
            [0x0A, 0xC4, 0x43, 0x70, 0x00, 0x02, 0xC3, 0x00]
        );
        assert_eq!(finished[26..], [0; 16], "the MD5 stays unknown");

        // without a frame, the sizes ffmpeg wrote stay
        let empty = FlacTotals::default().finished_codec_private(&piped);
        assert_eq!(empty.unwrap(), piped);

        assert!(totals.add(b"not a frame").is_err());
        assert!(totals.finished_codec_private(b"fLaC").is_err());
        assert!(totals.finished_codec_private(&[0; 42]).is_err());
    }
}
