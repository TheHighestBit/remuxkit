use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use muxkit::SourceTrack;

use super::DecodedFrame;
use super::divisor::gcd;
use crate::dovi::{IvfRate, TEMPORAL_DELIMITER, ivf_file_header, starts_with_temporal_delimiter};

/// The duration in nanoseconds of a frame at 25 fps, taken without a
/// DefaultDuration
const UNKNOWN_FRAME_NANOS: u64 = 40_000_000;

/// How far a DefaultDuration may lie from a common rate's and take it, in
/// nanoseconds
const MOST_RATE_SNAP_NANOS: u64 = 20_000;

/// How far a frame's time may lie from the step it is numbered at, in
/// nanoseconds. Matroska stores times rounded to the millisecond
const STEP_SLACK_NANOS: i128 = 1_000_000;

/// The bytes of an IVF file header
const FILE_HEADER_BYTES: u64 = 32;

/// The bytes of a frame's header: its size in 4, then its time in 8
const FRAME_HEADER_BYTES: u64 = 12;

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
    /// Whether `rate` is the one the track's DefaultDuration gives. The
    /// writer then checks at its end that it holds each frame
    /// (`IvfWriter::finish`)
    of_the_track: bool,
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
            of_the_track: true,
        }
    }

    /// The header at `rate` frames a second, a numerator and a denominator,
    /// whose steps the frames' times lie on
    pub(super) fn at_rate(self, rate: (u32, u32)) -> IvfHeader {
        IvfHeader {
            rate,
            of_the_track: false,
            ..self
        }
    }

    /// The header of a file whose frames the caller retimes once it is
    /// written
    pub(super) fn retimed_by_the_caller(self) -> IvfHeader {
        IvfHeader {
            of_the_track: false,
            ..self
        }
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
    /// The file, which its warning names
    path: PathBuf,
    frames: u32,
    /// The bytes written
    written: u64,
    /// Where each frame's header lies in the file, and the frame's time in
    /// nanoseconds. Kept where the rate is the track's own
    frame_times: Vec<(u64, i64)>,
}

impl<W: Write + Seek> IvfWriter<W> {
    /// The writer of the IVF file `path` under `header`, into `out`
    pub(super) fn new(mut out: W, header: IvfHeader, path: &Path) -> io::Result<IvfWriter<W>> {
        out.write_all(&header.bytes(0))?;

        Ok(IvfWriter {
            out,
            header,
            path: path.to_owned(),
            frames: 0,
            written: FILE_HEADER_BYTES,
            frame_times: Vec::new(),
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
        if self.header.of_the_track {
            self.frame_times.push((self.written, frame.timestamp));
        }

        self.written += FRAME_HEADER_BYTES + u64::from(size);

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

    /// Whether the header's rate holds each frame as it is numbered: on a
    /// step of its own, within `STEP_SLACK_NANOS` of the frame's time
    fn rate_holds_each_frame(&self) -> bool {
        let (num, den) = (
            i128::from(self.header.rate.0),
            i128::from(self.header.rate.1.max(1)),
        );
        let mut numbered: Vec<(i64, i64)> = (self.frame_times.iter())
            .map(|&(_, time)| (time, self.frame_number(time)))
            .collect();
        numbered.sort_unstable();
        // a step lasts den / num seconds
        let on_its_step = |&(time, number): &(i64, i64)| {
            let off = i128::from(number) * den * 1_000_000_000 - i128::from(time) * num;
            off.abs() <= STEP_SLACK_NANOS * num
        };

        numbered.iter().all(on_its_step) && numbered.windows(2).all(|pair| pair[1].1 > pair[0].1)
    }

    /// Gives each frame its own time, where the header's rate is the
    /// track's and does not hold each frame (`rate_holds_each_frame`). The
    /// header then takes the rate of the frames' times (`IvfRate`), with
    /// the track's rate tried first: a frame rate that fits, or a time
    /// base. Returns the warning of the file. A file with a frame before 0
    /// keeps its numbers
    fn retime_frames_off_the_tracks_rate(&mut self) -> io::Result<Option<String>> {
        if !self.header.of_the_track || self.rate_holds_each_frame() {
            return Ok(None);
        }

        let times: Option<Vec<u64>> = (self.frame_times.iter())
            .map(|&(_, time)| u64::try_from(time).ok())
            .collect();
        let Some(times) = times else {
            return Ok(None);
        };

        let ivf_rate = IvfRate::of(Some(self.header.rate), &times);
        let earliest = times.iter().copied().min().unwrap_or_default();
        let mut steps = Vec::with_capacity(times.len());
        for (&(at, _), &time) in self.frame_times.iter().zip(&times) {
            let step = ivf_rate.steps(earliest, time);
            // a frame's header is its size, then its time
            self.out.seek(SeekFrom::Start(at + 4))?;
            self.out.write_all(&step.to_le_bytes())?;
            steps.push(step);
        }
        self.header.rate = ivf_rate.rate_and_scale();
        let timing = ivf_rate.timing(&steps);

        Ok(match self.header.is_av1() {
            true => timing.warning(&self.path),
            false => timing.warning_of_vp8_or_vp9(&self.path),
        })
    }

    /// Writes the frame count, and each frame's own time where the track's
    /// rate does not hold them. Returns the output, and the file's warning
    pub(super) fn finish(mut self) -> io::Result<(W, Option<String>)> {
        let warning = self.retime_frames_off_the_tracks_rate()?;
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&self.header.bytes(self.frames))?;

        Ok((self.out, warning))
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
        let header = IvfHeader::of(&track);
        let writer =
            IvfWriter::new(io::Cursor::new(Vec::new()), header, Path::new("out.ivf")).unwrap();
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

    /// The file a writer of `codec_id` at 25 fps writes of frames at
    /// `millis`, each of one byte. `header` makes the writer's header of the
    /// track's. Returns the file's rate, each frame's time in its steps, and
    /// the warning
    fn written(
        codec_id: &str,
        millis: &[i64],
        header: impl Fn(IvfHeader) -> IvfHeader,
    ) -> ((u32, u32), Vec<i64>, Option<String>) {
        let track = SourceTrack {
            codec_id: codec_id.to_owned(),
            default_duration: Some(40_000_000),
            ..SourceTrack::default()
        };
        let header = header(IvfHeader::of(&track));
        let path = Path::new("dir/out.ivf");
        let mut writer = IvfWriter::new(io::Cursor::new(Vec::new()), header, path).unwrap();
        for &time in millis {
            let frame = DecodedFrame {
                data: &[0xAA],
                timestamp: time * 1_000_000,
                ..DecodedFrame::default()
            };
            writer.frame(frame).unwrap();
        }
        let (out, warning) = writer.finish().unwrap();
        let file = out.into_inner();

        let u32_at = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
        let mut at = 32;
        let mut steps = Vec::new();
        while at < file.len() {
            let size = u32_at(at) as usize;
            steps.push(i64::from_le_bytes(
                file[at + 4..at + 12].try_into().unwrap(),
            ));
            at += 12 + size;
        }

        ((u32_at(16), u32_at(20)), steps, warning)
    }

    /// Each frame of an extraction holds the time of its frame in the
    /// source. A track whose frames lie on the steps of its own rate, each
    /// on a step of its own, is written as the extraction numbers them, and
    /// steps left empty stay so. Frames that the steps do not hold so get
    /// the rate of their times: a frame rate that fits, else a time base,
    /// with a warning
    #[test]
    fn an_extraction_whose_frames_lie_off_the_tracks_rate_holds_each_frames_own_time() {
        let as_they_come = |header: IvfHeader| header;
        let pal = [0, 40, 80, 160, 200, 320];
        assert_eq!(
            written("V_AV1", &pal, as_they_come),
            ((25, 1), vec![0, 1, 2, 4, 5, 8], None)
        );

        // 40 ms apart, then 33 and 34, which the extraction numbers 10, 11,
        // 12, 13 and 13 from 400 ms on
        let variable = [
            0, 40, 80, 120, 160, 200, 240, 280, 320, 360, 400, 433, 467, 500, 534,
        ];
        let (rate, steps, warning) = written("V_AV1", &variable, as_they_come);
        assert_eq!((rate, steps), ((1000, 1), variable.to_vec()));
        assert_eq!(
            warning.unwrap(),
            "the frames of out.ivf lie at no steady frame rate from 0:00:00.433 on: the file \
             holds each frame's own time, which a mkvmerge mux of it does not read"
        );
        // mkvmerge reads the time of each frame of VP9
        let (rate, _, warning) = written("V_VP9", &variable, as_they_come);
        assert_eq!(rate, (1000, 1));
        assert!(
            warning
                .unwrap()
                .ends_with("the file holds each frame's own time"),
            "VP9"
        );

        // 23.976 fps under a DefaultDuration of 25 fps
        let film = [
            0, 42, 83, 125, 167, 209, 250, 292, 334, 375, 417, 459, 500, 542,
        ];
        let (rate, steps, warning) = written("V_AV1", &film, as_they_come);
        let one_each: Vec<i64> = (0..14).collect();
        assert_eq!((rate, steps, warning), ((24000, 1001), one_each, None));

        // a rate the caller gives
        let given = |header: IvfHeader| header.at_rate((25, 1));
        let (rate, steps, warning) = written("V_AV1", &variable, given);
        assert_eq!((rate, warning), ((25, 1), None));
        assert_eq!(steps[10..], [10, 11, 12, 13, 13]);
        let retimed_later = |header: IvfHeader| header.retimed_by_the_caller();
        let (rate, _, warning) = written("V_AV1", &variable, retimed_later);
        assert_eq!((rate, warning), ((25, 1), None));
    }
}
