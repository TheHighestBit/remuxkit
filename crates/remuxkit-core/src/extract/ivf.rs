use std::io::{self, Seek, SeekFrom, Write};

use muxkit::SourceTrack;

use super::DecodedFrame;
use super::divisor::gcd;
use crate::dovi::{TEMPORAL_DELIMITER, ivf_file_header, starts_with_temporal_delimiter};

/// The duration in nanoseconds of a frame at 25 fps, taken without a
/// DefaultDuration
const UNKNOWN_FRAME_NANOS: u64 = 40_000_000;

/// How far a DefaultDuration may lie from a common rate's and take it, in
/// nanoseconds
const MOST_RATE_SNAP_NANOS: u64 = 20_000;

/// The frame rates a DefaultDuration snaps to, as numerator and
/// denominator. Each frame's duration is taken in whole nanoseconds
const COMMON_RATES: [(u32, u32); 13] = [
    (120, 1),
    (100, 1),
    (50, 1),
    (48, 1),
    (24, 1),
    (25, 1),
    (60, 1),
    (30, 1),
    (48_000, 1001),
    (24_000, 1001),
    (50_000, 1001),
    (60_000, 1001),
    (30_000, 1001),
];

/// What an IVF file header holds but the frame count
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IvfHeader {
    fourcc: [u8; 4],
    width: u16,
    height: u16,
    /// Frames a second, as numerator and denominator
    rate: (u32, u32),
}

impl IvfHeader {
    /// The header of `track`, a VP8, VP9 or AV1 track
    pub(super) fn of(track: &SourceTrack) -> IvfHeader {
        let fourcc = match track.codec_id.as_str() {
            "V_AV1" => *b"AV01",
            "V_VP8" => *b"VP80",
            _ => *b"VP90",
        };
        let duration = track.default_duration.filter(|&nanos| nanos > 0);

        IvfHeader {
            fourcc,
            width: track.pixel_width as u16,
            height: track.pixel_height as u16,
            rate: frame_rate(duration.unwrap_or(UNKNOWN_FRAME_NANOS)),
        }
    }

    /// The header at `rate` frames a second, a numerator and a denominator
    pub(super) fn at_rate(self, rate: (u32, u32)) -> IvfHeader {
        IvfHeader { rate, ..self }
    }

    fn is_av1(&self) -> bool {
        &self.fourcc == b"AV01"
    }

    fn bytes(&self, frames: u32) -> [u8; 32] {
        ivf_file_header(&self.fourcc, (self.width, self.height), self.rate, frames)
    }
}

/// The rate of frames of `duration` nanoseconds. It is the common rate
/// whose frames last nearest to it, within `MOST_RATE_SNAP_NANOS`. Else it
/// is the exact rate in lowest terms
fn frame_rate(duration: u64) -> (u32, u32) {
    let common = COMMON_RATES
        .iter()
        .map(|&(num, den)| {
            let nanos = 1_000_000_000 * u64::from(den) / u64::from(num);
            (nanos.abs_diff(duration), (num, den))
        })
        .filter(|(off, _)| *off < MOST_RATE_SNAP_NANOS)
        .min_by_key(|(off, _)| *off);
    if let Some((_, rate)) = common {
        return rate;
    }

    let divisor = gcd(1_000_000_000, duration);
    let (num, den) = (1_000_000_000 / divisor, duration / divisor);
    match u32::try_from(den) {
        Ok(den) => (num as u32, den),
        // a frame of more than 4 s: the rate scaled into 32 bits
        Err(_) => ((num * u64::from(u32::MAX) / den) as u32, u32::MAX),
    }
}

pub(super) struct IvfWriter<W> {
    out: W,
    header: IvfHeader,
    frames: u32,
}

impl<W: Write + Seek> IvfWriter<W> {
    pub(super) fn new(mut out: W, header: IvfHeader) -> io::Result<IvfWriter<W>> {
        out.write_all(&header.bytes(0))?;

        Ok(IvfWriter {
            out,
            header,
            frames: 0,
        })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        let delimited = self.header.is_av1()
            && !frame.data.is_empty()
            && !starts_with_temporal_delimiter(frame.data);
        let delimiter = if delimited {
            &TEMPORAL_DELIMITER[..]
        } else {
            &[]
        };
        let size = (delimiter.len() + frame.data.len()) as u32;

        self.out.write_all(&size.to_le_bytes())?;
        self.out
            .write_all(&self.frame_number(frame.timestamp).to_le_bytes())?;
        self.out.write_all(delimiter)?;
        self.out.write_all(frame.data)?;
        self.frames += 1;

        Ok(())
    }

    /// The number of the frame at `timestamp` nanoseconds at the header's
    /// rate, rounded to the nearest
    fn frame_number(&self, timestamp: i64) -> i64 {
        let (num, den) = (
            i128::from(self.header.rate.0),
            i128::from(self.header.rate.1.max(1)),
        );
        let second = den * 1_000_000_000;
        let number = (i128::from(timestamp) * num + second / 2).div_euclid(second);

        number as i64
    }

    /// Writes the frame count. Returns the output
    pub(super) fn finish(mut self) -> io::Result<W> {
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&self.header.bytes(self.frames))?;

        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_duration_near_a_common_rate_takes_it() {
        assert_eq!(frame_rate(41_708_333), (24_000, 1001));
        assert_eq!(frame_rate(41_708_000), (24_000, 1001));
        assert_eq!(frame_rate(40_000_000), (25, 1));
        assert_eq!(frame_rate(33_366_667), (30_000, 1001));
        // 15 fps is no common rate
        assert_eq!(frame_rate(66_666_667), (1_000_000_000, 66_666_667));
        assert_eq!(frame_rate(80_000_000), (25, 2));
    }

    #[test]
    fn the_header_names_the_codec_the_size_and_the_rate() {
        let track = SourceTrack {
            codec_id: "V_VP9".to_owned(),
            pixel_width: 640,
            pixel_height: 360,
            ..SourceTrack::default()
        };
        let header = IvfHeader::of(&track);
        assert_eq!(
            header.bytes(3),
            [
                b'D', b'K', b'I', b'F', 0, 0, 32, 0, b'V', b'P', b'9', b'0', 0x80, 2, 0x68, 1, 25,
                0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn a_frame_number_rounds_to_the_nearest_on_both_sides_of_0() {
        // 25 fps, without a DefaultDuration
        let track = SourceTrack {
            codec_id: "V_VP9".to_owned(),
            ..SourceTrack::default()
        };
        let writer = IvfWriter::new(io::Cursor::new(Vec::new()), IvfHeader::of(&track)).unwrap();
        let times = [
            -80_000_000,
            -40_000_000,
            -19_000_000,
            0,
            39_000_000,
            40_000_000,
        ];
        let numbers = times.map(|time| writer.frame_number(time));
        assert_eq!(numbers, [-2, -1, 0, 0, 1, 1]);
    }
}
