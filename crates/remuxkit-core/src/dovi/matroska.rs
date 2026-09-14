use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use hevc_parser::hevc::{NAL_AUD, NAL_PPS, NAL_SPS, NAL_VPS};
use matroska_demuxer::{DemuxError, Frame, MatroskaFile, TrackEntry, TrackType};

use super::convert::{Pass, Summary};
use super::display_order::{Timestamps, is_irap};
use super::{Failure, Nal, Progress};

const HEVC: &str = "V_MPEGH/ISO/HEVC";

/// The read buffer under the demuxer. The demuxer seeks at every block,
/// and every seek empties the buffer, so a small buffer is the fastest.
const BUFFER: usize = 16 << 10;

/// A reader that knows where it is, for the progress
struct Positioned<R> {
    inner: R,
    position: Arc<AtomicU64>,
}

impl<R: Read> Read for Positioned<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.position.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
}

impl<R: Seek> Seek for Positioned<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let at = self.inner.seek(pos)?;
        self.position.store(at, Relaxed);
        Ok(at)
    }
}

/// An open Matroska file with its HEVC track picked
pub(crate) struct Source {
    file: MatroskaFile<Positioned<BufReader<File>>>,
    position: Arc<AtomicU64>,
    len: u64,
    number: u64,
    record: Record,
    frame: Frame,
}

/// One block of the track: one access unit
pub(crate) struct Block<'a> {
    pub(crate) timestamp: u64,
    pub(crate) nals: Vec<Nal<'a>>,
}

impl Source {
    /// `input` with track `track` picked, or its first HEVC video track
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Source, Failure> {
        let file = File::open(input)?;
        let len = file.metadata()?.len();
        let position = Arc::new(AtomicU64::new(0));
        let reader = Positioned {
            inner: BufReader::with_capacity(BUFFER, file),
            position: Arc::clone(&position),
        };
        let file = MatroskaFile::open(reader).map_err(demux)?;

        let entry =
            match track {
                Some(number) => file
                    .tracks()
                    .iter()
                    .find(|t| t.track_number().get() == number)
                    .ok_or_else(|| Failure::Stream(format!("the file has no track {number}")))?,
                None => file.tracks().iter().find(|t| is_hevc(t)).ok_or_else(|| {
                    Failure::Stream("the file has no HEVC video track".to_owned())
                })?,
            };
        if !is_hevc(entry) {
            return Err(Failure::Stream(format!(
                "track {} is not HEVC",
                entry.track_number()
            )));
        }
        let number = entry.track_number().get();
        let record =
            Record::parse(entry.codec_private().ok_or_else(|| {
                Failure::Stream("the track has no codec private data".to_owned())
            })?)?;

        Ok(Source {
            file,
            position,
            len,
            number,
            record,
            frame: Frame::default(),
        })
    }

    /// The next block of the track. `None` at the end
    pub(crate) fn next(&mut self) -> Result<Option<Block<'_>>, Failure> {
        loop {
            if !self.file.next_frame(&mut self.frame).map_err(demux)? {
                return Ok(None);
            }
            if self.frame.track == self.number {
                return Ok(Some(Block {
                    timestamp: self.frame.timestamp,
                    nals: units(&self.frame.data, self.record.length_size),
                }));
            }
        }
    }
}

fn is_hevc(track: &TrackEntry) -> bool {
    track.track_type() == TrackType::Video && track.codec_id() == HEVC
}

fn demux(error: DemuxError) -> Failure {
    match error {
        DemuxError::IoError(e) => Failure::Io(e),
        other => Failure::Stream(other.to_string()),
    }
}

/// What the pass needs from the HEVC decoder configuration record
#[derive(Debug, PartialEq, Eq)]
struct Record {
    /// Bytes in front of every NAL unit of a block
    length_size: usize,
    /// The VPS, SPS and PPS of the record's arrays
    parameter_sets: Vec<Vec<u8>>,
}

impl Record {
    fn parse(hvcc: &[u8]) -> Result<Record, Failure> {
        let truncated = || Failure::Stream("the codec private data is truncated".to_owned());
        let length_size = usize::from(hvcc.get(21).ok_or_else(truncated)? & 3) + 1;
        let arrays = *hvcc.get(22).ok_or_else(truncated)?;
        let mut parameter_sets = Vec::new();
        let mut at = 23;
        for _ in 0..arrays {
            let head = hvcc.get(at..at + 3).ok_or_else(truncated)?;
            let kind = head[0] & 0x3F;
            let count = u16::from_be_bytes([head[1], head[2]]);
            at += 3;
            for _ in 0..count {
                let size = hvcc.get(at..at + 2).ok_or_else(truncated)?;
                let size = usize::from(u16::from_be_bytes([size[0], size[1]]));
                at += 2;
                let nal = hvcc.get(at..at + size).ok_or_else(truncated)?;
                at += size;
                if matches!(kind, NAL_VPS | NAL_SPS | NAL_PPS) {
                    parameter_sets.push(nal.to_vec());
                }
            }
        }

        Ok(Record {
            length_size,
            parameter_sets,
        })
    }
}

/// The length-prefixed NAL units of a block. An empty unit is skipped,
/// a unit past the end of the block is left out
fn units(data: &[u8], length_size: usize) -> Vec<Nal<'_>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(prefix) = data.get(at..at + length_size) {
        let size = prefix
            .iter()
            .fold(0usize, |n, b| (n << 8) | usize::from(*b));
        at += length_size;
        if size == 0 {
            continue;
        }
        match data.get(at..at + size) {
            Some(nal) => out.push(nal),
            None => break,
        }
        at += size;
    }
    out
}

fn is_parameter_set(nal: &[u8]) -> bool {
    nal.first()
        .is_some_and(|b| matches!(b >> 1, NAL_VPS | NAL_SPS | NAL_PPS))
}

fn is_aud(nal: &[u8]) -> bool {
    nal.first().is_some_and(|b| b >> 1 == NAL_AUD)
}

/// One pass over the HEVC track `track` of the Matroska file `input`.
/// When the first block carries no parameter sets, the record's go out
/// in front of it, behind its access unit delimiter if it opens with one
pub(crate) fn matroska<W: Write>(
    input: &Path,
    track: Option<u64>,
    mut pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Summary, Failure> {
    let mut source = Source::open(input, track)?;
    let mut progress = Progress::new(source.len, progress);
    let parameter_sets = source.record.parameter_sets.clone();
    let mut timestamps = Timestamps::default();
    let mut decoded = 0;

    while let Some(Block { timestamp, nals }) = source.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }
        pass.placed(timestamps.push(timestamp, is_irap(&nals)));
        pass.unit(decoded);

        let mut nals = nals.as_slice();
        if decoded == 0 && !nals.iter().any(|n| is_parameter_set(n)) {
            if let [aud, rest @ ..] = nals
                && is_aud(aud)
            {
                pass.nal(aud)?;
                nals = rest;
            }
            for set in &parameter_sets {
                pass.nal(set)?;
            }
        }
        for nal in nals {
            pass.nal(nal)?;
        }

        decoded += 1;
        progress.at(source.position.load(Relaxed));
    }
    pass.placed(timestamps.finish());
    progress.at(source.len);

    pass.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::matroska_hevc;

    #[test]
    fn the_track_is_the_one_named_and_must_be_hevc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska_hevc(&[], &[&[&[0x26, 0x01]]])).unwrap();
        assert_eq!(Source::open(&path, Some(1)).unwrap().number, 1);
        assert_eq!(Source::open(&path, None).unwrap().number, 1);
        let missing = Source::open(&path, Some(2)).map(|s| s.number);
        assert!(
            matches!(missing, Err(Failure::Stream(ref m)) if m.contains("no track 2")),
            "got: {missing:?}"
        );
    }

    #[test]
    fn the_units_of_a_block_follow_their_lengths() {
        let block = [
            0, 0, 0, 3, 0x40, 0x01, 0x0C, // a VPS
            0, 0, 0, 0, // an empty unit, skipped
            0, 0, 0, 2, 0x26, 0x01, // a slice
            0, 0, 0, 9, 0x7C, 0x01, // cut off by the block's end
        ];
        assert_eq!(units(&block, 4), [&[0x40, 0x01, 0x0C][..], &[0x26, 0x01]]);
        assert_eq!(
            units(&[0, 2, 0x26, 0x01, 0, 1, 0x7C], 2),
            [&[0x26, 0x01][..], &[0x7C]]
        );
        assert!(units(&[0, 0, 0], 4).is_empty(), "a short prefix is the end");
    }

    #[test]
    fn the_record_names_the_length_size_and_the_parameter_sets() {
        let mut hvcc = vec![1u8; 21];
        hvcc.push(0xFF); // length size 4
        hvcc.push(3); // arrays
        hvcc.extend([0xA0, 0, 1, 0, 3, 0x40, 0x01, 0x0C]); // VPS
        hvcc.extend([0xA1, 0, 2, 0, 2, 0x42, 0x01, 0, 2, 0x42, 0x02]); // two SPS
        hvcc.extend([0xA7, 0, 1, 0, 2, 0x4E, 0x01]); // a prefix SEI array, left out

        let record = Record::parse(&hvcc).unwrap();
        assert_eq!(record.length_size, 4);
        assert_eq!(
            record.parameter_sets,
            [vec![0x40, 0x01, 0x0C], vec![0x42, 0x01], vec![0x42, 0x02]]
        );

        hvcc[21] = 0xFC;
        assert_eq!(Record::parse(&hvcc).unwrap().length_size, 1);
        assert!(matches!(
            Record::parse(&hvcc[..30]),
            Err(Failure::Stream(_))
        ));
        assert!(matches!(Record::parse(&[]), Err(Failure::Stream(_))));
    }

    #[test]
    fn a_file_that_is_not_matroska_is_a_stream_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, b"not matroska at all").unwrap();
        assert!(matches!(Source::open(&path, None), Err(Failure::Stream(_))));
        assert!(matches!(
            Source::open(&dir.path().join("none.mkv"), None),
            Err(Failure::Io(_))
        ));
    }
}
