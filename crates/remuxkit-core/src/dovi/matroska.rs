use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use hevc_parser::hevc::{NAL_AUD, NAL_PPS, NAL_SEI_PREFIX, NAL_SPS, NAL_VPS};
use muxkit::ebml::read_uint;
use muxkit::{MatroskaFile, PacketBuf, TrackEntry, codec_id, codec_private, id, read_track_start};

use super::convert::{Pass, Summary};
use super::display_order::{Timestamps, is_irap};
use super::obu::SequenceHeader;
use super::source::{Av1Source, PickedFrame, Source};
use super::writer::{UnitTime, UnitWriter};
use super::{Failure, Nal, NalBuf, Progress, TemporalUnitBuf, sps};
use crate::gpu_stream::SpsColour;
use crate::spec::VideoCodec;

/// How far past a file's first block a read looks for a track's first
/// block, in nanoseconds. A time, not a count of blocks: TrueHD alone has
/// 1,200 a second
const MOST_FIRST_BLOCK_LEAD_NANOS: u64 = 60_000_000_000;

/// The TrackType of a video track (RFC 9559, 5.1.4.1.3)
const VIDEO_TRACK_TYPE: u64 = 1;

/// The reader's buffer. The video track holds most of a film's bytes, so
/// its read passes over little, and asks the disk for a MiB at a time. A
/// film of 69 GB on a SATA disk reads 10 % slower through the reader's own
/// 64 KiB [measured]
const READ_BUFFER: usize = 1 << 20;

/// The blocks of one track of a Matroska file, in file order. The reader
/// passes over the blocks of the other tracks
pub(super) struct MatroskaBlocks {
    file: MatroskaFile<File>,
    /// The track's entry. It fits the frames the reader gives
    entry: TrackEntry,
    /// The nanoseconds one tick of the file lasts
    timestamp_scale: u64,
    /// How far the reader moves every time later
    moved_by: Duration,
    /// A laced block, and how many of its frames are given
    lace: Option<(PacketBuf, usize)>,
}

impl MatroskaBlocks {
    /// The blocks of track `track` of the Matroska file `input`, or of its
    /// first video track of `codec`. Fails unless the track is there and is
    /// of `codec`
    pub(super) fn open(
        input: &Path,
        track: Option<u64>,
        codec: VideoCodec,
    ) -> Result<MatroskaBlocks, Failure> {
        let file = MatroskaFile::open_with_read_buffer(File::open(input)?, READ_BUFFER)?;
        let number = picked_track(file.tracks(), track, codec)?;

        MatroskaBlocks::of_track(file, number)
    }

    /// The blocks of the video track `track` of the Matroska file `input`,
    /// or of its first video track of a codec the pass reads, with their
    /// codec. Fails unless the track is there and is HEVC or AV1
    pub(super) fn open_video(
        input: &Path,
        track: Option<u64>,
    ) -> Result<(MatroskaBlocks, VideoCodec), Failure> {
        let file = MatroskaFile::open_with_read_buffer(File::open(input)?, READ_BUFFER)?;
        let (number, codec) = picked_video_track(file.tracks(), track)?;

        Ok((MatroskaBlocks::of_track(file, number)?, codec))
    }

    /// The blocks of track `number` of `file`, which has given no packet
    fn of_track(mut file: MatroskaFile<File>, number: u64) -> Result<MatroskaBlocks, Failure> {
        file.read_tracks(&[number]);
        // a track whose encodings the reader cannot undo is given as the
        // file stores it. ffmpeg undoes some such encodings itself
        if file.refused_encodings().iter().any(|(of, _)| *of == number) {
            file.keep_encodings(&[number]);
        }
        // the move looks at no cluster, and `stored_ticks` takes it off
        let moved_by = file.move_by_the_most();
        let entry = numbered_entry(file.tracks(), number)?.clone();

        Ok(MatroskaBlocks {
            timestamp_scale: file.info().timestamp_scale,
            file,
            entry,
            moved_by,
            lace: None,
        })
    }

    /// The track's entry. Where the reader undoes the track's encodings,
    /// the entry has no ContentEncodings and its CodecPrivate is decoded
    pub(super) fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    /// The length of the file in bytes
    pub(super) fn len(&self) -> u64 {
        self.file.len()
    }

    /// How many bytes of the file the frames given so far reach
    pub(super) fn bytes_read(&self) -> u64 {
        self.file.position()
    }

    /// The nanoseconds one tick of a block's timestamp lasts
    pub(super) fn timestamp_scale(&self) -> u64 {
        self.timestamp_scale
    }

    /// The next frame of the track. Each frame of a laced block comes on
    /// its own, at the block's time. `None` at the end
    pub(super) fn next(&mut self) -> Result<Option<PickedFrame<'_>>, Failure> {
        let (moved_by, timestamp_scale) = (self.moved_by, self.timestamp_scale);
        let lace_given = (self.lace.as_ref())
            .is_none_or(|(held, given)| *given >= held.as_packet().frames.count());
        if lace_given {
            self.lace = None;
            let Some((_, packet)) = self.file.next_packet()? else {
                return Ok(None);
            };
            if let Some(frame) = packet.frames.only() {
                return Ok(Some(PickedFrame {
                    timestamp: stored_ticks(packet.time, moved_by, timestamp_scale),
                    data: frame,
                    keyframe: packet.keyframe,
                }));
            }

            self.lace = Some((packet.to_buf(), 0));
        }

        let Some((held, given)) = &mut self.lace else {
            return Ok(None);
        };
        let packet = held.as_packet();
        let frame = packet.frames.iter().nth(*given);
        *given += 1;

        Ok(frame.map(|frame| PickedFrame {
            timestamp: stored_ticks(packet.time, moved_by, timestamp_scale),
            data: frame,
            keyframe: packet.keyframe,
        }))
    }

    /// What the read met and went on from
    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        let met = self.file.take_warnings();

        met.iter().map(ToString::to_string).collect()
    }
}

/// The ticks of the block the reader gives at `time`, as the file stores
/// them. The reader moved every time later by `moved_by`. A tick lasts
/// `timestamp_scale` nanoseconds. A block that lies before 0 is at 0
fn stored_ticks(time: Duration, moved_by: Duration, timestamp_scale: u64) -> u64 {
    let ticks = time.saturating_sub(moved_by).as_nanos() / u128::from(timestamp_scale);

    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// The number of track `track` among `entries`, or of the first video track
/// of `codec`. Fails unless the track is there and is of `codec`
fn picked_track(
    entries: &[TrackEntry],
    track: Option<u64>,
    codec: VideoCodec,
) -> Result<u64, Failure> {
    let (number, entry) = match track {
        Some(number) => (number, numbered_entry(entries, number)?),
        None => (entries.iter())
            .filter(|entry| is_video_of(entry, codec))
            .find_map(|entry| Some((entry.number()?, entry)))
            .ok_or_else(|| Failure::Stream(format!("the file has no {codec} video track")))?,
    };
    if !is_video_of(entry, codec) {
        return Err(Failure::Stream(format!("track {number} is not {codec}")));
    }

    Ok(number)
}

/// The number and the codec of track `track` among `entries`, or of the
/// first video track of a codec the pass reads. Fails unless the track is
/// there and is HEVC or AV1
fn picked_video_track(
    entries: &[TrackEntry],
    track: Option<u64>,
) -> Result<(u64, VideoCodec), Failure> {
    let codec_of =
        |entry: &TrackEntry| (VideoCodec::ALL.into_iter()).find(|&codec| is_video_of(entry, codec));
    let (number, entry) = match track {
        Some(number) => (number, numbered_entry(entries, number)?),
        None => (entries.iter())
            .filter(|entry| codec_of(entry).is_some())
            .find_map(|entry| Some((entry.number()?, entry)))
            .ok_or_else(|| Failure::Stream("the file has no HEVC or AV1 video track".to_owned()))?,
    };
    let codec = codec_of(entry)
        .ok_or_else(|| Failure::Stream(format!("track {number} is neither HEVC nor AV1")))?;

    Ok((number, codec))
}

/// The entry of track `number` among `entries`. Fails unless it is there
fn numbered_entry(entries: &[TrackEntry], number: u64) -> Result<&TrackEntry, Failure> {
    (entries.iter())
        .find(|entry| entry.number() == Some(number))
        .ok_or_else(|| Failure::Stream(format!("the file has no track {number}")))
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
/// Matroska file `input`. The file is read at the byte level. Fails when
/// the file cannot be read, and when the track's CodecID is not AV1's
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
pub(super) fn no_codec_private() -> Failure {
    Failure::Stream("the track has no codec private data".to_owned())
}

fn is_video_of(entry: &TrackEntry, codec: VideoCodec) -> bool {
    let track_type = entry.child(id::TRACK_TYPE).map(read_uint);
    let codec_id = codec_id(entry.data());

    matches!(track_type, Some(Ok(VIDEO_TRACK_TYPE)))
        && matches!(codec_id, Ok(Some(id)) if id == codec.codec_id().as_bytes())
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
    let (blocks, codec) = MatroskaBlocks::open_video(input, track)?;
    match codec {
        VideoCodec::Hevc => {
            let source = Source::of_matroska(blocks)?;
            pass_over_hevc_track(source, pass, progress, cancel)
        }
        VideoCodec::Av1 => {
            let source = Av1Source::of_matroska(blocks)?;
            pass_over_av1_track(source, pass, progress, cancel)
        }
    }
}

/// One pass over the HEVC track of `source`. The record's parameter sets go
/// out in front of the first block and of each IRAP that carries none. Each
/// block is one access unit
pub(super) fn pass_over_hevc_track<W: UnitWriter>(
    mut source: Source<'_>,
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
    let (mut summary, out) = pass.finish()?;
    summary.read_warnings = source.take_warnings();

    Ok((summary, out))
}

/// One pass over the AV1 track of `source`. Each block is one temporal
/// unit, and is its own display frame. The sequence header in force starts
/// as the one among the track's config OBUs. The writer is told each
/// block's time
pub(super) fn pass_over_av1_track<W: UnitWriter>(
    mut source: Av1Source<'_>,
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
    let (mut summary, out) = pass.finish()?;
    summary.read_warnings = source.take_warnings();

    Ok((summary, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dovi::sps::tests::{AMF_SPS, vui_colour};
    use crate::gpu_stream::tests::TOPLEFT;

    const VPS: Nal = &[0x40, 0x01, 0x0C];
    const PPS: Nal = &[0x44, 0x01, 0xC0];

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
}
