use std::io::{self, Seek, SeekFrom, Write};

use muxkit::SourceTrack;

use super::divisor::gcd;
use super::{DecodedFrame, ExtractError};

/// Where the samples start. The headers before them are rewritten at the
/// end, as RIFF or as RF64
const HEADER_BYTES: u64 = 104;

/// The format tags of integer and of float samples
const INTEGER: u16 = 1;
const FLOAT: u16 = 3;

/// ffprobe's name of the codec of PCM of `codec` in a WAV file. A WAV file
/// holds big-endian samples swapped into little-endian ones. Its 8-bit
/// samples are unsigned, and a signed one becomes the unsigned one of the
/// same value
pub(crate) fn codec_in_wav(codec: &str) -> &str {
    match codec {
        "pcm_s8" => "pcm_u8",
        "pcm_s16be" => "pcm_s16le",
        "pcm_s24be" => "pcm_s24le",
        "pcm_s32be" => "pcm_s32le",
        "pcm_f32be" => "pcm_f32le",
        "pcm_f64be" => "pcm_f64le",
        other => other,
    }
}

/// What the `fmt ` chunk holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WavFormat {
    tag: u16,
    channels: u16,
    /// Hz
    rate: u32,
    bytes_per_second: u32,
    /// The bytes of one sample of every channel
    block_align: u16,
    bits: u16,
    /// The samples are stored big-endian, and are swapped
    big_endian: bool,
}

impl WavFormat {
    /// The format of `track`, a PCM track. Fails without a BitDepth, and
    /// for values the `fmt ` chunk cannot hold
    pub(super) fn of(track: &SourceTrack) -> Result<WavFormat, String> {
        let bits = track.bit_depth.ok_or("has no BitDepth, which PCM needs")?;
        let big_endian = track.codec_id == "A_PCM/INT/BIG";
        if big_endian && (bits == 0 || !bits.is_multiple_of(8)) {
            return Err(format!(
                "has big-endian samples of {bits} bits, which remuxkit does not swap"
            ));
        }

        let (channels, rate) = (track.channels, track.sampling_frequency as u64);
        let unfit = || {
            format!(
                "has PCM of {channels} channels, {rate} Hz and {bits} bits, which WAV cannot hold"
            )
        };
        let product = u128::from(channels) * u128::from(rate) * u128::from(bits);
        let block_align = u128::from(bits) * u128::from(channels) / u128::from(gcd(8, bits));

        Ok(WavFormat {
            tag: match track.codec_id.as_str() {
                "A_PCM/FLOAT/IEEE" => FLOAT,
                _ => INTEGER,
            },
            channels: u16::try_from(channels).map_err(|_| unfit())?,
            rate: u32::try_from(rate).map_err(|_| unfit())?,
            bytes_per_second: u32::try_from(product / 8).map_err(|_| unfit())?,
            block_align: u16::try_from(block_align).map_err(|_| unfit())?,
            bits: u16::try_from(bits).map_err(|_| unfit())?,
            big_endian,
        })
    }

    fn write_fmt(&self, out: &mut Vec<u8>) {
        out.extend(b"fmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(self.tag.to_le_bytes());
        out.extend(self.channels.to_le_bytes());
        out.extend(self.rate.to_le_bytes());
        out.extend(self.bytes_per_second.to_le_bytes());
        out.extend(self.block_align.to_le_bytes());
        out.extend(self.bits.to_le_bytes());
    }

    /// The headers of `samples` bytes of samples: RIFF when the file stays
    /// within 4 GiB, RF64 when it does not
    fn headers(&self, samples: u64) -> Vec<u8> {
        let riff_size = samples + HEADER_BYTES - 8;
        let mut out = Vec::with_capacity(HEADER_BYTES as usize);
        match u32::try_from(riff_size + 8) {
            Ok(_) => {
                out.extend(b"RIFF");
                out.extend((riff_size as u32).to_le_bytes());
                out.extend(b"WAVE");
                write_junk(&mut out, 52);
                self.write_fmt(&mut out);
                out.extend(b"data");
                out.extend((samples as u32).to_le_bytes());
            }
            Err(_) => {
                out.extend(b"RF64");
                out.extend(u32::MAX.to_le_bytes());
                out.extend(b"WAVE");
                out.extend(b"ds64");
                out.extend(28u32.to_le_bytes());
                out.extend(riff_size.to_le_bytes());
                out.extend(samples.to_le_bytes());
                let frames = samples.checked_div(self.block_align.into()).unwrap_or(0);
                out.extend(frames.to_le_bytes());
                // no table of other chunks' sizes
                out.extend(0u32.to_le_bytes());
                write_junk(&mut out, 16);
                self.write_fmt(&mut out);
                out.extend(b"data");
                out.extend(u32::MAX.to_le_bytes());
            }
        }

        debug_assert_eq!(out.len() as u64, HEADER_BYTES);
        out
    }
}

fn write_junk(out: &mut Vec<u8>, size: u32) {
    out.extend(b"JUNK");
    out.extend(size.to_le_bytes());
    out.resize(out.len() + size as usize, 0);
}

/// Writes the samples after room for the headers, and the headers once the
/// samples are counted
pub(super) struct WavWriter<W> {
    out: W,
    format: WavFormat,
    /// The track as messages name it
    label: String,
    samples: u64,
}

impl<W: Write + Seek> WavWriter<W> {
    pub(super) fn new(mut out: W, format: WavFormat, label: &str) -> io::Result<WavWriter<W>> {
        out.write_all(&[0; HEADER_BYTES as usize])?;

        Ok(WavWriter {
            out,
            format,
            label: label.to_owned(),
            samples: 0,
        })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> Result<(), ExtractError> {
        if !self.format.big_endian {
            self.out.write_all(frame.data)?;
            self.samples += frame.data.len() as u64;
            return Ok(());
        }

        let width = usize::from(self.format.bits / 8);
        if !frame.data.len().is_multiple_of(width) {
            return Err(ExtractError::Track {
                track: self.label.clone(),
                reason: format!(
                    "has a frame of {} bytes, which is no whole number of samples",
                    frame.data.len()
                ),
            });
        }

        let mut swapped = frame.data.to_vec();
        for sample in swapped.chunks_exact_mut(width) {
            sample.reverse();
        }

        self.out.write_all(&swapped)?;
        self.samples += swapped.len() as u64;

        Ok(())
    }

    /// Writes the headers. Returns the output
    pub(super) fn finish(mut self) -> io::Result<W> {
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&self.format.headers(self.samples))?;

        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(codec_id: &str, channels: u64, rate: f64, bits: u64) -> SourceTrack {
        SourceTrack {
            codec_id: codec_id.to_owned(),
            channels,
            sampling_frequency: rate,
            bit_depth: Some(bits),
            ..SourceTrack::default()
        }
    }

    fn stereo_24_bit() -> WavFormat {
        WavFormat::of(&pcm("A_PCM/INT/LIT", 2, 48000.0, 24)).unwrap()
    }

    #[test]
    fn a_riff_header_keeps_the_samples_at_byte_104() {
        let headers = stereo_24_bit().headers(600);
        assert_eq!(&headers[..12], b"RIFF\xB8\x02\x00\x00WAVE");
        assert_eq!(&headers[12..20], b"JUNK\x34\x00\x00\x00");
        assert_eq!(
            &headers[72..96],
            [
                b'f', b'm', b't', b' ', 16, 0, 0, 0, 1, 0, 2, 0, 0x80, 0xBB, 0, 0, 0, 0x65, 4, 0,
                6, 0, 24, 0
            ]
        );
        assert_eq!(&headers[96..], b"data\x58\x02\x00\x00");
    }

    #[test]
    fn past_4_gib_the_header_is_rf64() {
        let samples = 5 << 30;
        let headers = stereo_24_bit().headers(samples);
        assert_eq!(&headers[..16], b"RF64\xFF\xFF\xFF\xFFWAVEds64");
        let field = |at: usize| u64::from_le_bytes(headers[at..at + 8].try_into().unwrap());
        assert_eq!(field(20), samples + 96);
        assert_eq!(field(28), samples);
        assert_eq!(field(36), samples / 6);
        assert_eq!(&headers[48..56], b"JUNK\x10\x00\x00\x00");
        assert_eq!(&headers[72..76], b"fmt ");
        assert_eq!(&headers[96..], b"data\xFF\xFF\xFF\xFF");
    }

    #[test]
    fn values_the_fmt_chunk_cannot_hold_are_refused() {
        for (channels, rate, bits) in [
            (1 << 33, 48000.0, 1 << 31),
            (2, 1e30, 64),
            (70_000, 8000.0, 8),
        ] {
            let track = pcm("A_PCM/INT/LIT", channels, rate, bits);
            assert!(WavFormat::of(&track).is_err(), "{channels} {rate} {bits}");
        }

        let float = WavFormat::of(&pcm("A_PCM/FLOAT/IEEE", 2, 48000.0, 32)).unwrap();
        assert_eq!(
            (float.tag, float.block_align, float.bytes_per_second),
            (FLOAT, 8, 384_000)
        );
    }

    #[test]
    fn big_endian_samples_are_swapped() {
        let format = WavFormat::of(&pcm("A_PCM/INT/BIG", 2, 48000.0, 24)).unwrap();
        let mut writer = WavWriter::new(io::Cursor::new(Vec::new()), format, "1").unwrap();
        let frame = |data| DecodedFrame {
            data,
            keyframe: true,
            ..DecodedFrame::default()
        };
        writer.frame(frame(&[1, 2, 3, 4, 5, 6])).unwrap();
        assert!(writer.frame(frame(&[1, 2])).is_err(), "not whole samples");
        assert_eq!(&writer.out.get_ref()[104..], [3, 2, 1, 6, 5, 4]);
    }
}
