use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use hevc_parser::hevc::{NAL_AUD, NAL_PPS, NAL_SEI_PREFIX, NAL_SPS, NAL_VPS};
use matroska_demuxer::{DemuxError, Frame, MatroskaFile, TrackEntry, TrackType};

use super::convert::{Pass, Summary};
use super::display_order::{Timestamps, is_irap};
use super::obu::SequenceHeader;
use super::writer::{UnitTime, UnitWriter};
use super::{Failure, Nal, NalBuf, Progress, TemporalUnit, TemporalUnitBuf, sps};
use crate::gpu_stream::SpsColour;
use crate::matroska::{codec_id, codec_private, read_track_start};
use crate::spec::VideoCodec;

/// The read buffer under the demuxer. Most blocks fit in it, so the
/// demuxer's seeks past a block and back stay within it
const BUFFER: usize = 1 << 20;

/// How far past a file's first block a read looks for a track's first
/// block, in nanoseconds. A time, not a count of blocks: TrueHD alone has
/// 1,200 a second
const MOST_FIRST_BLOCK_LEAD_NANOS: u64 = 60_000_000_000;

/// A buffered reader for the demuxer, which seeks at every block. It skips
/// each element's data and seeks back to read it. It seeks to the end of
/// the file and back for every frame. `BufReader::seek` empties the buffer
/// every time.
///
/// Here a seek only records where the next read starts. That read moves
/// within the buffer when the target lies in it. The end of the file is
/// where it was when the file was opened
struct Lazy<R> {
    inner: BufReader<R>,
    /// Where the demuxer is
    position: u64,
    /// Where `inner` is
    buffered: u64,
    len: u64,
    /// `position` as of the last read, for the progress
    shared: Arc<AtomicU64>,
    /// The last read that failed
    read_error: Arc<Mutex<Option<io::Error>>>,
}

impl<R: Read + Seek> Lazy<R> {
    fn new(
        inner: R,
        len: u64,
        shared: Arc<AtomicU64>,
        read_error: Arc<Mutex<Option<io::Error>>>,
    ) -> Lazy<R> {
        Lazy {
            inner: BufReader::with_capacity(BUFFER, inner),
            position: 0,
            buffered: 0,
            len,
            shared,
            read_error,
        }
    }

    fn read_at_position(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position != self.buffered {
            // the wrapped difference is the signed distance, back or ahead
            let distance = self.position.wrapping_sub(self.buffered) as i64;
            self.inner.seek_relative(distance)?;
            self.buffered = self.position;
        }
        let n = self.inner.read(buf)?;
        self.position += n as u64;
        self.buffered = self.position;
        self.shared.store(self.position, Relaxed);

        Ok(n)
    }
}

impl<R: Read + Seek> Read for Lazy<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.read_at_position(buf);
        // `read_exact` retries an interrupted read
        if let Err(e) = &read
            && e.kind() != io::ErrorKind::Interrupted
        {
            *self.read_error.lock().unwrap() = Some(io::Error::new(e.kind(), e.to_string()));
        }

        read
    }
}

impl<R: Read + Seek> Seek for Lazy<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
        };
        self.position = target.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative or overflowing position",
            )
        })?;

        Ok(self.position)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position)
    }
}

/// A Matroska file read block by block through `Lazy`
struct LazyDemuxer {
    file: MatroskaFile<Lazy<File>>,
    /// The file again, for its length when the demuxer fails
    handle: File,
    position: Arc<AtomicU64>,
    read_error: Arc<Mutex<Option<io::Error>>>,
    len: u64,
    frame: Frame,
}

impl LazyDemuxer {
    fn open(input: &Path) -> Result<LazyDemuxer, Failure> {
        let file = File::open(input)?;
        let len = file.metadata()?.len();
        let handle = file.try_clone()?;
        let position = Arc::new(AtomicU64::new(0));
        let read_error = Arc::default();
        let reader = Lazy::new(file, len, Arc::clone(&position), Arc::clone(&read_error));
        let file = MatroskaFile::open(reader).map_err(|e| demux(e, &handle, len))?;

        Ok(LazyDemuxer {
            file,
            handle,
            position,
            read_error,
            len,
            frame: Frame::default(),
        })
    }

    /// The entry of track `track`, or of the first video track of `codec`.
    /// Fails unless the track is there and is of `codec`
    fn picked_entry(&self, track: Option<u64>, codec: VideoCodec) -> Result<&TrackEntry, Failure> {
        let entry = match track {
            Some(number) => self.numbered_entry(number)?,
            None => (self.file.tracks().iter())
                .find(|t| is_video_of(t, codec))
                .ok_or_else(|| Failure::Stream(format!("the file has no {codec} video track")))?,
        };
        if !is_video_of(entry, codec) {
            return Err(Failure::Stream(format!(
                "track {} is not {codec}",
                entry.track_number()
            )));
        }

        Ok(entry)
    }

    /// The number and the codec of track `track`, or of the first video
    /// track of a codec the pass reads. Fails unless the track is there and
    /// is HEVC or AV1
    fn picked_video_track(&self, track: Option<u64>) -> Result<(u64, VideoCodec), Failure> {
        let codec_of = |entry: &TrackEntry| {
            (VideoCodec::ALL.into_iter()).find(|&codec| is_video_of(entry, codec))
        };
        let entry = match track {
            Some(number) => self.numbered_entry(number)?,
            None => (self.file.tracks().iter())
                .find(|t| codec_of(t).is_some())
                .ok_or_else(|| {
                    Failure::Stream("the file has no HEVC or AV1 video track".to_owned())
                })?,
        };
        let number = entry.track_number().get();
        let codec = codec_of(entry)
            .ok_or_else(|| Failure::Stream(format!("track {number} is neither HEVC nor AV1")))?;

        Ok((number, codec))
    }

    /// The entry of track `number`. Fails unless the file has it
    fn numbered_entry(&self, number: u64) -> Result<&TrackEntry, Failure> {
        (self.file.tracks().iter())
            .find(|t| t.track_number().get() == number)
            .ok_or_else(|| Failure::Stream(format!("the file has no track {number}")))
    }

    /// The length of the file in bytes
    fn len(&self) -> u64 {
        self.len
    }

    /// How many bytes of the file have been read
    fn bytes_read(&self) -> u64 {
        self.position.load(Relaxed)
    }

    /// The nanoseconds one tick of a block's timestamp lasts
    fn timestamp_scale(&self) -> u64 {
        self.file.info().timestamp_scale().get()
    }

    /// The next frame of track `number`. `None` at the end
    fn next_frame_of(&mut self, number: u64) -> Result<Option<&Frame>, Failure> {
        loop {
            let more = self
                .file
                .next_frame(&mut self.frame)
                .map_err(|e| demux(e, &self.handle, self.len))?;
            if !more {
                // the demuxer ends at a failed read as it does at the end
                return match self.read_error.lock().unwrap().take() {
                    Some(error) => Err(Failure::Io(error)),
                    None => Ok(None),
                };
            }
            if self.frame.track == number {
                return Ok(Some(&self.frame));
            }
        }
    }
}

/// An open Matroska file with its HEVC track picked
pub(crate) struct Source {
    demuxer: LazyDemuxer,
    number: u64,
    record: Record,
}

/// One block of the track: one access unit
pub(crate) struct Block<'a> {
    pub(crate) timestamp: u64,
    pub(crate) nals: Vec<Nal<'a>>,
    /// The block's frame as the file stores it
    pub(crate) frame: crate::matroska::Frame<'a>,
}

impl Source {
    /// `input` with track `track` picked, or its first HEVC video track
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Source, Failure> {
        Source::picked(LazyDemuxer::open(input)?, track)
    }

    /// The file `demuxer` reads, with track `track` picked, or its first
    /// HEVC video track
    fn picked(demuxer: LazyDemuxer, track: Option<u64>) -> Result<Source, Failure> {
        let entry = demuxer.picked_entry(track, VideoCodec::Hevc)?;
        let number = entry.track_number().get();
        let record = Record::parse(entry.codec_private().ok_or_else(no_codec_private)?)?;

        Ok(Source {
            demuxer,
            number,
            record,
        })
    }

    /// The length of the file in bytes
    pub(crate) fn len(&self) -> u64 {
        self.demuxer.len()
    }

    /// How many bytes of the file have been read
    pub(crate) fn bytes_read(&self) -> u64 {
        self.demuxer.bytes_read()
    }

    /// The number of the picked track
    pub(crate) fn track_number(&self) -> u64 {
        self.number
    }

    /// The nanoseconds one tick of a block's timestamp lasts
    pub(crate) fn timestamp_scale(&self) -> u64 {
        self.demuxer.timestamp_scale()
    }

    /// The VPS, SPS and PPS of the track's configuration record
    pub(super) fn parameter_sets(&self) -> &[NalBuf] {
        &self.record.parameter_sets
    }

    /// The SEI prefix NALs of the track's configuration record
    pub(super) fn prefix_seis(&self) -> &[NalBuf] {
        &self.record.prefix_seis
    }

    /// The next block of the track. `None` at the end
    pub(crate) fn next(&mut self) -> Result<Option<Block<'_>>, Failure> {
        let length_size = self.record.length_size;
        let frame = self.demuxer.next_frame_of(self.number)?;

        Ok(frame.map(|frame| Block {
            timestamp: frame.timestamp,
            nals: units(&frame.data, length_size),
            frame: &frame.data,
        }))
    }
}

/// An open Matroska file with its AV1 track picked
pub(crate) struct Av1Source {
    demuxer: LazyDemuxer,
    number: u64,
    uid: u64,
    /// The track's CodecPrivate
    av1c: Vec<u8>,
    /// The track's width and height in pixels. `None` when its entry has
    /// no video fields
    picture_size: Option<(u64, u64)>,
}

/// One block of an AV1 track: one temporal unit
pub(crate) struct Av1Block<'a> {
    pub(crate) timestamp: u64,
    pub(crate) unit: TemporalUnit<'a>,
    /// The keyframe flag of a SimpleBlock. A block in a BlockGroup states
    /// none, and is taken as no keyframe
    pub(crate) keyframe: bool,
}

impl Av1Source {
    /// `input` with track `track` picked, or its first AV1 video track.
    /// Fails unless the track is AV1 and has its av1C
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Av1Source, Failure> {
        Av1Source::picked(LazyDemuxer::open(input)?, track)
    }

    /// The file `demuxer` reads, with track `track` picked, or its first
    /// AV1 video track. Fails unless the track is AV1 and has its av1C
    fn picked(demuxer: LazyDemuxer, track: Option<u64>) -> Result<Av1Source, Failure> {
        let entry = demuxer.picked_entry(track, VideoCodec::Av1)?;
        let (number, uid) = (entry.track_number().get(), entry.track_uid().get());
        let av1c = entry.codec_private().ok_or_else(no_codec_private)?.to_vec();
        let picture_size =
            (entry.video()).map(|video| (video.pixel_width().get(), video.pixel_height().get()));

        Ok(Av1Source {
            demuxer,
            number,
            uid,
            av1c,
            picture_size,
        })
    }

    /// The length of the file in bytes
    pub(crate) fn len(&self) -> u64 {
        self.demuxer.len()
    }

    /// How many bytes of the file have been read
    pub(crate) fn bytes_read(&self) -> u64 {
        self.demuxer.bytes_read()
    }

    /// The number of the picked track
    pub(crate) fn track_number(&self) -> u64 {
        self.number
    }

    /// The UID of the picked track
    pub(crate) fn track_uid(&self) -> u64 {
        self.uid
    }

    /// The picked track's av1C
    pub(crate) fn av1c(&self) -> &[u8] {
        &self.av1c
    }

    /// The picked track's width and height in pixels. `None` when its entry
    /// has no video fields
    pub(crate) fn picture_size(&self) -> Option<(u64, u64)> {
        self.picture_size
    }

    /// The nanoseconds one tick of a block's timestamp lasts
    pub(crate) fn timestamp_scale(&self) -> u64 {
        self.demuxer.timestamp_scale()
    }

    /// The next block of the track. `None` at the end
    pub(crate) fn next(&mut self) -> Result<Option<Av1Block<'_>>, Failure> {
        let frame = self.demuxer.next_frame_of(self.number)?;

        Ok(frame.map(|frame| Av1Block {
            timestamp: frame.timestamp,
            unit: &frame.data,
            keyframe: frame.is_keyframe.unwrap_or(false),
        }))
    }
}

/// The CodecPrivate and the first block of an AV1 track of a Matroska file
pub(crate) struct Av1TrackStart {
    /// The track's av1C, as its CodecPrivate holds it. `None` without a
    /// CodecPrivate
    pub(crate) codec_private: Option<Vec<u8>>,
    /// The temporal unit of the track's first block. `None` when the block
    /// is laced, or is missing. `None` too when it lies more than
    /// `MOST_FIRST_BLOCK_LEAD_NANOS` past the file's first block, or more
    /// than 512 MiB into the clusters
    pub(crate) first_unit: Option<TemporalUnitBuf>,
}

/// The CodecPrivate and the first block of AV1 track `number` of the
/// Matroska file `input`. The file is read at the byte level, as the copy
/// reads it. Fails when the file cannot be read, and when the track's
/// CodecID is not AV1's
pub(crate) fn read_av1_track_start(input: &Path, number: u64) -> Result<Av1TrackStart, Failure> {
    let start = read_track_start(input, number, MOST_FIRST_BLOCK_LEAD_NANOS)?;
    if codec_id(&start.entry)? != Some(VideoCodec::Av1.codec_id().as_bytes()) {
        return Err(Failure::Stream(format!("track {number} is not AV1")));
    }

    Ok(Av1TrackStart {
        codec_private: codec_private(&start.entry)?.map(<[u8]>::to_vec),
        first_unit: start.first_frame,
    })
}

/// The failure of a track entry without its codec's configuration record
fn no_codec_private() -> Failure {
    Failure::Stream("the track has no codec private data".to_owned())
}

fn is_video_of(track: &TrackEntry, codec: VideoCodec) -> bool {
    track.track_type() == TrackType::Video && track.codec_id() == codec.codec_id()
}

/// The failure for a demuxer error. The demuxer checks each element's size
/// against `len`, the length at open. A file longer than that by now is
/// likely still being written
fn demux(error: DemuxError, file: &File, len: u64) -> Failure {
    let grown = file.metadata().is_ok_and(|m| m.len() > len);
    match error {
        DemuxError::IoError(e) => Failure::Io(e),
        other if grown => Failure::Stream(format!(
            "the file grew while it was read and is likely still being written: {other}"
        )),
        other @ DemuxError::ElementSizeExceedsStream { .. } => {
            Failure::Stream(format!("the file is cut short or damaged: {other}"))
        }
        other => Failure::Stream(other.to_string()),
    }
}

/// What the passes and the extraction need from the HEVC decoder
/// configuration record
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Record {
    /// Bytes in front of every NAL unit of a block
    pub(crate) length_size: usize,
    /// The VPS, SPS and PPS of the record's arrays
    pub(crate) parameter_sets: Vec<NalBuf>,
    pub(crate) prefix_seis: Vec<NalBuf>,
}

impl Record {
    pub(crate) fn parse(hvcc: &[u8]) -> Result<Record, Failure> {
        let length_size = usize::from(hvcc.get(21).ok_or_else(truncated)? & 3) + 1;
        let (arrays, _) = hvcc_arrays(hvcc)?;
        let of_kinds = |kinds: &[u8]| -> Vec<NalBuf> {
            (arrays.iter())
                .filter(|array| kinds.contains(&array.kind()))
                .flat_map(|array| array.nals.iter().map(|nal| nal.to_vec()))
                .collect()
        };

        Ok(Record {
            length_size,
            parameter_sets: of_kinds(&[NAL_VPS, NAL_SPS, NAL_PPS]),
            prefix_seis: of_kinds(&[NAL_SEI_PREFIX]),
        })
    }
}

/// One array of an HEVC configuration record
struct HvccArray<'a> {
    /// The array's NAL type byte and its two-byte count
    head: &'a [u8],
    nals: Vec<Nal<'a>>,
}

impl HvccArray<'_> {
    /// The NAL type of the array's units
    fn kind(&self) -> u8 {
        self.head[0] & 0x3F
    }
}

/// The failure of a configuration record that ends inside its arrays
fn truncated() -> Failure {
    Failure::Stream("the codec private data is truncated".to_owned())
}

/// The arrays of the configuration record `hvcc`, and the bytes after them
fn hvcc_arrays(hvcc: &[u8]) -> Result<(Vec<HvccArray<'_>>, &[u8]), Failure> {
    let count = *hvcc.get(22).ok_or_else(truncated)?;
    let mut arrays = Vec::with_capacity(count.into());
    let mut at = 23;
    for _ in 0..count {
        let head = hvcc.get(at..at + 3).ok_or_else(truncated)?;
        let nal_count = u16::from_be_bytes([head[1], head[2]]);
        at += 3;
        let mut nals = Vec::with_capacity(nal_count.into());
        for _ in 0..nal_count {
            let size = hvcc.get(at..at + 2).ok_or_else(truncated)?;
            let size = usize::from(u16::from_be_bytes([size[0], size[1]]));
            at += 2;
            nals.push(hvcc.get(at..at + size).ok_or_else(truncated)?);
            at += size;
        }

        arrays.push(HvccArray { head, nals });
    }

    Ok((arrays, &hvcc[at..]))
}

/// `hvcc` with `colour` written into each SPS of its arrays
pub(super) fn hvcc_with_sps_colour(hvcc: &[u8], colour: SpsColour) -> Result<Vec<u8>, Failure> {
    let (arrays, rest) = hvcc_arrays(hvcc)?;
    let mut written = hvcc[..23].to_vec();
    for array in arrays {
        written.extend_from_slice(array.head);
        for &nal in &array.nals {
            let nal = match array.kind() {
                NAL_SPS => sps::with_colour(nal, colour)?,
                _ => nal.to_vec(),
            };
            let size = u16::try_from(nal.len()).map_err(|_| {
                Failure::Stream("a patched SPS is too long for the codec private data".to_owned())
            })?;
            written.extend(size.to_be_bytes());
            written.extend(nal);
        }
    }

    written.extend_from_slice(rest);

    Ok(written)
}

/// The length-prefixed NAL units of a block. An empty unit is skipped,
/// a unit past the end of the block is left out
pub(super) fn units(data: &[u8], length_size: usize) -> Vec<Nal<'_>> {
    let (units, _) = length_prefixed_units(data, length_size);

    units.into_iter().filter(|nal| !nal.is_empty()).collect()
}

/// The length-prefixed NAL units of a block, empty ones included, and
/// whether the block ends inside a unit or its length. The units from
/// there on are left out
pub(crate) fn length_prefixed_units(data: &[u8], length_size: usize) -> (Vec<Nal<'_>>, bool) {
    let mut units = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let Some(prefix) = data.get(at..at + length_size) else {
            return (units, true);
        };
        let size = prefix.iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
        at += length_size;
        let Some(nal) = data.get(at..at.saturating_add(size)) else {
            return (units, true);
        };
        units.push(nal);
        at += size;
    }

    (units, false)
}

fn is_parameter_set(nal: Nal) -> bool {
    nal.first()
        .is_some_and(|b| matches!(b >> 1, NAL_VPS | NAL_SPS | NAL_PPS))
}

fn is_aud(nal: Nal) -> bool {
    nal.first().is_some_and(|b| b >> 1 == NAL_AUD)
}

/// The NAL units of an access unit, with the parameter sets a decoder
/// needs before it. `first` says whether the unit opens the stream. The
/// first unit needs them. A decoder that starts at an IRAP needs them
/// there too. A unit that carries its own comes back as it is. So does a
/// unit that needs none. Otherwise `parameter_sets`, the configuration
/// record's, go in front of it, behind its access unit delimiter if it
/// opens with one
pub(super) fn with_parameter_sets<'a>(
    nals: Vec<Nal<'a>>,
    first: bool,
    parameter_sets: &'a [NalBuf],
) -> Vec<Nal<'a>> {
    let needs_them = first || is_irap(&nals);
    if !needs_them || nals.iter().any(|nal| is_parameter_set(nal)) {
        return nals;
    }

    let (delimiter, rest) = match nals.as_slice() {
        [aud, rest @ ..] if is_aud(aud) => (Some(*aud), rest),
        rest => (None, rest),
    };
    let sets = parameter_sets.iter().map(Vec::as_slice);

    (delimiter.into_iter())
        .chain(sets)
        .chain(rest.iter().copied())
        .collect()
}

/// One pass over the video track `track` of the Matroska file `input`, or
/// over its first HEVC or AV1 video track. The track's codec picks how its
/// blocks reach the pass
pub(crate) fn matroska<W: UnitWriter>(
    input: &Path,
    track: Option<u64>,
    pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Summary, W), Failure> {
    let demuxer = LazyDemuxer::open(input)?;
    let (number, codec) = demuxer.picked_video_track(track)?;
    match codec {
        VideoCodec::Hevc => {
            let source = Source::picked(demuxer, Some(number))?;
            pass_over_hevc_track(source, pass, progress, cancel)
        }
        VideoCodec::Av1 => {
            let source = Av1Source::picked(demuxer, Some(number))?;
            pass_over_av1_track(source, pass, progress, cancel)
        }
    }
}

/// One pass over the HEVC track of `source`. The record's parameter sets go
/// out in front of the first block and of each IRAP that carries none. Each
/// block is one access unit
fn pass_over_hevc_track<W: UnitWriter>(
    mut source: Source,
    mut pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Summary, W), Failure> {
    let mut progress = Progress::new(source.len(), progress);
    let parameter_sets = source.parameter_sets().to_vec();
    let mut timestamps = Timestamps::default();
    let mut decoded = 0;

    while let Some(block) = source.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        pass.placed(timestamps.push(block.timestamp, is_irap(&block.nals)))?;
        pass.begin_unit(decoded)?;

        let nals = with_parameter_sets(block.nals, decoded == 0, &parameter_sets);
        for nal in nals {
            pass.nal(nal)?;
        }

        pass.end_unit()?;

        decoded += 1;
        progress.at(source.bytes_read());
    }

    pass.placed(timestamps.finish())?;
    progress.at(source.len());

    pass.finish()
}

/// One pass over the AV1 track of `source`. Each block is one temporal
/// unit, and is its own display frame. The sequence header in force starts
/// as the one among the track's config OBUs. The writer is told each
/// block's time
fn pass_over_av1_track<W: UnitWriter>(
    mut source: Av1Source,
    mut pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Summary, W), Failure> {
    let mut progress = Progress::new(source.len(), progress);
    let mut sequence = SequenceHeader::in_source_av1c(source.av1c()).map_err(Failure::Stream)?;
    let tick = source.timestamp_scale();
    let mut decoded = 0;

    while let Some(block) = source.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let time = UnitTime::MatroskaNanos(block.timestamp * tick);
        pass.writer().time_next_unit(time);
        pass.temporal_unit(decoded, block.unit, &mut sequence)?;

        decoded += 1;
        progress.at(source.bytes_read());
    }

    progress.at(source.len());

    pass.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dovi::Unit;
    use crate::dovi::sps::tests::{AMF_SPS, vui_colour};
    use crate::gpu_stream::tests::TOPLEFT;
    use crate::testing::matroska_hevc;

    const VPS: Nal = &[0x40, 0x01, 0x0C];
    const PPS: Nal = &[0x44, 0x01, 0xC0];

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
    fn each_sps_of_a_record_takes_the_colour() {
        let hvcc = crate::testing::hvcc(&[VPS, AMF_SPS, PPS]);
        let written = hvcc_with_sps_colour(&hvcc, TOPLEFT).unwrap();

        let record = Record::parse(&written).unwrap();
        let expected = sps::with_colour(AMF_SPS, TOPLEFT).unwrap();
        assert_eq!(
            record.parameter_sets,
            [VPS.to_vec(), expected, PPS.to_vec()]
        );
        assert_eq!(vui_colour(&record.parameter_sets[1]).1, Some(2));
        assert!(hvcc_with_sps_colour(&hvcc[..30], TOPLEFT).is_err());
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

    /// A reader that counts the reads that reach it
    struct Counting {
        inner: io::Cursor<Vec<u8>>,
        reads: usize,
    }

    impl Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.inner.read(buf)
        }
    }

    impl Seek for Counting {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    fn take(lazy: &mut Lazy<Counting>, count: usize) -> Vec<u8> {
        let mut bytes = vec![0; count];
        lazy.read_exact(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_seek_only_moves_where_the_next_read_starts() {
        let bytes: Vec<u8> = (0..3 * BUFFER).map(|n| (n % 251) as u8).collect();
        let len = bytes.len() as u64;
        let counting = Counting {
            inner: io::Cursor::new(bytes.clone()),
            reads: 0,
        };
        let mut lazy = Lazy::new(counting, len, Arc::default(), Arc::default());
        assert_eq!(take(&mut lazy, 10), bytes[..10]);
        assert_eq!(lazy.inner.get_ref().reads, 1);

        // past a block and back, to the end and back: all within the buffer
        lazy.seek(SeekFrom::Start(5000)).unwrap();
        lazy.seek(SeekFrom::Start(10)).unwrap();
        assert_eq!(lazy.seek(SeekFrom::End(0)).unwrap(), len);
        lazy.seek(SeekFrom::Start(4)).unwrap();
        assert_eq!(lazy.stream_position().unwrap(), 4);
        assert_eq!(take(&mut lazy, 6), bytes[4..10]);
        assert_eq!(lazy.seek(SeekFrom::Current(-2)).unwrap(), 8);
        assert_eq!(take(&mut lazy, 2), bytes[8..10]);
        assert_eq!(lazy.inner.get_ref().reads, 1, "the buffer survived");
        assert_eq!(lazy.shared.load(Relaxed), 10);

        // a target outside the buffer is one real move
        lazy.seek(SeekFrom::Start(2 * BUFFER as u64 + 7)).unwrap();
        assert_eq!(take(&mut lazy, 3), bytes[2 * BUFFER + 7..2 * BUFFER + 10]);
        assert_eq!(lazy.inner.get_ref().reads, 2);
        lazy.seek(SeekFrom::End(-1)).unwrap();
        assert_eq!(take(&mut lazy, 1), bytes[bytes.len() - 1..]);
        assert_eq!(lazy.read(&mut [0; 4]).unwrap(), 0, "the end");

        let before_start = lazy.seek(SeekFrom::Current(-(len as i64) - 1));
        assert_eq!(
            before_start.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let before_start = lazy.seek(SeekFrom::End(-(len as i64) - 1));
        assert_eq!(
            before_start.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            lazy.stream_position().unwrap(),
            len,
            "a failed seek stays put"
        );
    }

    /// A reader whose one read from `at` fails. A read across `at` stops
    /// there
    struct FailingOnce {
        inner: io::Cursor<Vec<u8>>,
        at: u64,
        failed: bool,
    }

    impl Read for FailingOnce {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let from = self.inner.position();
            if self.failed || from > self.at {
                return self.inner.read(buf);
            }
            if from == self.at {
                self.failed = true;
                return Err(io::Error::other("the drive did not answer"));
            }
            let before = buf.len().min((self.at - from) as usize);
            self.inner.read(&mut buf[..before])
        }
    }

    impl Seek for FailingOnce {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn the_demuxer_ends_at_a_failed_read_which_the_reader_keeps() {
        let block: Unit = &[&[0x26, 0x01]];
        let two = matroska_hevc(&[], &[block, block]);
        // the cluster ends the file, so a file of one block ends where the
        // second block starts
        let second = matroska_hevc(&[], &[block]).len() as u64;
        let demux = |at| {
            let reader = FailingOnce {
                inner: io::Cursor::new(two.clone()),
                at,
                failed: false,
            };
            let read_error = Arc::default();
            let len = two.len() as u64;
            let lazy = Lazy::new(reader, len, Arc::default(), Arc::clone(&read_error));
            let mut file = MatroskaFile::open(lazy).unwrap();
            let mut frame = Frame::default();
            let mut blocks = 0;
            while file.next_frame(&mut frame).unwrap() {
                blocks += 1;
            }
            let read_error = read_error.lock().unwrap().take();
            (blocks, read_error)
        };

        let (blocks, read_error) = demux(second);
        assert_eq!(blocks, 1, "the failed read ended the demuxer");
        assert_eq!(
            read_error.map(|e| e.to_string()).as_deref(),
            Some("the drive did not answer")
        );

        let (blocks, read_error) = demux(u64::MAX);
        assert_eq!(blocks, 2);
        assert!(read_error.is_none(), "the end is not a failed read");
    }
}
