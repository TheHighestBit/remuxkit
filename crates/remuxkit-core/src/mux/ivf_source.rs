use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Duration;

use muxkit::ebml::{write_element, write_uint};
use muxkit::{BlockAdditionMapping, Packet, TrackEntry, id};

use super::MuxError;
use super::listed_times::{ListedTimes, whole_frames_or_apart};
use super::one_track::OneTrackFile;
use super::vpx_frame_headers::{KeyFrameFacts, VpxCodec, vp9_codec_private};
use crate::backends::mkvmerge::nearest_millis;
use crate::dovi::{
    AV1C_MARKER_AND_VERSION, Failure, IvfHeader, IvfReader, OBU_FRAME, OBU_FRAME_HEADER,
    OBU_METADATA, OBU_REDUNDANT_FRAME_HEADER, OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, ObuBuf,
    ParsedObu, SHOW_EXISTING_FRAME, SequenceFacts, TemporalUnit, TemporalUnitBuf,
    av1c_without_dynamic_metadata, header_len, obus, sequence_facts, write_leb128,
};
use crate::probe::Tier;
use crate::watched::{Watch, Watched};

/// The bytes the read of the file buffers. A unit of a UHD keyframe takes
/// a few hundred KiB
const READ_BYTES: usize = 1 << 20;

/// The OBU type of padding (AV1 6.2.2)
const OBU_PADDING: u8 = 15;

/// The `frame_type` of a key frame (AV1 6.8.2)
const KEY_FRAME: u8 = 0;

const NANOS_PER_SECOND: u64 = 1_000_000_000;

const MILLISECOND: u64 = 1_000_000;

/// The TrackType of video (RFC 9559, 5.1.4.1.3)
const VIDEO: u64 = 1;

/// The language of a track whose language is not known, in ISO 639-2 and
/// in BCP 47
const UNDETERMINED: &[u8] = b"und";

/// An IVF file of AV1 that remuxkit's IVF reader reads, with what the plan
/// knows of its track
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IvfFile {
    pub(crate) path: PathBuf,
    /// The track's frame rate, a numerator and a denominator, as the probe
    /// reads it. The track's DefaultDuration is one frame of it. `None` for
    /// frames at no steady frame rate under a header that holds a time base
    pub(crate) frame_rate: Option<(u32, u32)>,
    /// The BlockAdditionMappings of the track's entry: the Dolby Vision
    /// record of the RPUs its frames hold
    pub(crate) mappings: Vec<BlockAdditionMapping>,
    /// The times file of the file's frames. `None` times each frame by its
    /// steps of the header's rate
    pub(crate) times: Option<PathBuf>,
}

/// An IVF file of VP8 or VP9 that remuxkit's IVF reader reads, with what
/// the plan knows of its track
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VpxIvfFile {
    pub(crate) path: PathBuf,
    pub(crate) codec: VpxCodec,
    /// The track's frame rate, a numerator and a denominator, as the probe
    /// reads it. The track's DefaultDuration is one frame of it. `None` for
    /// frames at no steady frame rate
    pub(crate) frame_rate: Option<(u32, u32)>,
}

/// The codec of an IVF file's frames, and what the read keeps of the
/// stream
#[derive(Debug)]
enum FrameCodec {
    /// AV1, with the sequence header in force
    Av1(Option<InForce>),
    Vpx(VpxCodec),
}

/// How the times of an IVF file's frames become nanoseconds, and how long a
/// frame lasts
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameClock {
    header: IvfHeader,
    /// Whether the header names the frame rate the probe read. Its steps
    /// are then the frames' own
    names_the_frame_rate: bool,
    /// The track's DefaultDuration
    frame_nanos: Option<u64>,
}

impl FrameClock {
    /// The clock of a file of `header` whose track has `frame_rate`. A
    /// frame lasts one frame of that rate. A track without one has no
    /// DefaultDuration. The probe reads none for frames at no steady frame
    /// rate, and a step of their header's time base is no frame
    fn new(header: IvfHeader, frame_rate: Option<(u32, u32)>) -> FrameClock {
        let (rate, scale) = (u64::from(header.rate), u64::from(header.scale));
        let frame_nanos = (frame_rate.filter(|(num, _)| *num > 0))
            .map(|(num, den)| NANOS_PER_SECOND * u64::from(den) / u64::from(num));
        let names_the_rate =
            |(num, den): (u32, u32)| rate * u64::from(den) == scale * u64::from(num);

        FrameClock {
            header,
            names_the_frame_rate: frame_rate.is_some_and(names_the_rate),
            frame_nanos,
        }
    }

    /// The DefaultDuration of the track
    fn frame_nanos(&self) -> Option<u64> {
        self.frame_nanos
    }

    /// The time of a frame at `steps` of the header's rate, in nanoseconds
    /// from 0. `None` where the time does not fit 64 bits, and where the
    /// header names no rate. Where the header names the track's frame rate,
    /// a step lasts whole nanoseconds, as mkvmerge numbers such a file's
    /// frames in whole nanoseconds of a frame. Under any other header the
    /// steps are counted exactly
    fn nanos(&self, steps: u64) -> Option<u64> {
        self.header.nanos(steps, self.names_the_frame_rate)
    }

    /// How long a frame at `from` nanoseconds lasts, the next frame lying
    /// at `to`: in whole frames where that lies within a millisecond of a
    /// count of them (`whole_frames_or_apart`)
    fn lasts(&self, from: u64, to: u64) -> u64 {
        whole_frames_or_apart(to.saturating_sub(from), self.frame_nanos)
    }
}

/// The sequence header in force: its OBU as the stream holds it, and what
/// it codes
#[derive(Debug, Clone, PartialEq, Eq)]
struct InForce {
    obu: ObuBuf,
    facts: SequenceFacts,
}

/// A unit as a block holds it
#[derive(Debug, Default)]
struct Block {
    /// Its frame's place among the file's frames, from 0
    place: u64,
    /// In nanoseconds
    time: u64,
    bytes: TemporalUnitBuf,
    keyframe: bool,
    /// Whether the frame shows a picture. Every unit of AV1 counts as one
    /// that does
    shown: bool,
}

/// An IVF file of AV1, VP8 or VP9, as a reader of the mux: its one track,
/// which is the stream at index 0. Each frame of the file goes out as a
/// block at the time its frame header states, in the file's order.
///
/// The blocks of AV1 are what mkvmerge's parser makes of the units. A unit
/// loses its temporal delimiter, its padding, its redundant frame headers
/// and the OBUs outside the first operating point. Each OBU's size takes
/// the fewest bytes. A keyframe without a sequence header gets the one in
/// force in front (`src/common/av1.cpp:457-487, 605-616`).
///
/// A block of VP8 or VP9 holds its frame as the file has it.
///
/// The file is read forward, a frame ahead of the block given. A file cut
/// inside a frame ends the track at the frame before, with a warning.
///
/// A file with a times file has its `k`-th frame at the times file's time
/// `k`, and each frame lasts until the next one listed. The file's own
/// times and rate then time nothing
pub(super) struct IvfTrack<'w, 'a> {
    reader: IvfReader<BufReader<Watched<'w, 'a>>>,
    clock: FrameClock,
    /// The times of the frames, where a times file lists them
    times: Option<ListedTimes>,
    entry: TrackEntry,
    codec: FrameCodec,
    /// The block `next_packet` gives next. `None` at the file's end
    next: Option<Block>,
    /// The block given last. The packet borrows its bytes
    given: Block,
    /// The time of the block made last, in nanoseconds, and whether its
    /// frame shows a picture
    latest: Option<(u64, bool)>,
    /// The frames read
    frames: u64,
    file_length: u64,
    warnings: Vec<String>,
}

impl<'w, 'a> IvfTrack<'w, 'a> {
    /// The reader of `file`, `file_length` bytes long, which `watch` hears,
    /// with what `ivf` knows of its track. It reads the first frame, whose
    /// sequence header and metadata give the entry. The picture is the
    /// header's size, as mkvmerge takes it. A side the header states as 0
    /// is the sequence header's largest frame's.
    ///
    /// Fails for a file that is not IVF or not AV1, for one without a
    /// whole frame, and for one whose first frame holds no sequence header.
    /// Fails for one whose header names no frame rate, where no times file
    /// times its frames. The times file is read whole ahead of the frames
    pub(super) fn open(
        file: File,
        file_length: u64,
        ivf: &IvfFile,
        watch: &'w Watch<'a>,
    ) -> Result<IvfTrack<'w, 'a>, MuxError> {
        let times = ivf.times.as_deref().map(ListedTimes::read).transpose()?;
        let read = BufReader::with_capacity(READ_BYTES, Watched::new(file, watch));
        let reader = IvfReader::new(read).map_err(failed)?;
        if reader.header().rate == 0 && times.is_none() {
            return Err(MuxError::Failed(
                "the IVF file's header names no frame rate".to_owned(),
            ));
        }

        let clock = FrameClock::new(reader.header(), ivf.frame_rate);
        let times = times.map(|times| times.lasting(clock.frame_nanos()));
        let mut track = IvfTrack::new(reader, clock, FrameCodec::Av1(None), file_length)?;
        track.times = times;

        let (steps, unit) = track.read_first_frame()?;
        let (av1c, facts) = av1c_of_first_unit(&unit).map_err(MuxError::Failed)?;
        let header = track.clock.header;
        let (largest_width, largest_height) = facts.max_frame_size;
        let stated = |side: u16, largest: u32| match side {
            0 => largest,
            side => u32::from(side),
        };
        let size = (
            stated(header.width, largest_width),
            stated(header.height, largest_height),
        );
        let data = entry_data(b"V_AV1", Some(&av1c), size, track.clock.frame_nanos());
        let mut entry = TrackEntry::from_source(&data)?;
        for mapping in &ivf.mappings {
            entry.add_mapping(mapping);
        }

        track.entry = entry;
        track.next = Some(track.block_of(steps, &unit, Vec::new())?);

        Ok(track)
    }

    /// The reader of `file`, an IVF file of VP8 or VP9 `file_length` bytes
    /// long, which `watch` hears, with what `vpx` knows of its track.
    ///
    /// The entry is the one mkvmerge writes [measured: mkvmerge v100]. Its
    /// picture is the header's size. A side the header states as 0 is the
    /// first key frame's. A track of VP9 gets the CodecPrivate of its first
    /// key frame, wherever that lies in the file (`first_key_frame`). A
    /// file without a key frame gives no CodecPrivate.
    ///
    /// Fails for a file that is not IVF of the codec, for one without a
    /// whole frame, and for one whose header names no frame rate. Fails
    /// for one whose header states a side of 0 and that holds no key frame
    /// that states the picture's size
    pub(super) fn open_vpx(
        mut file: File,
        file_length: u64,
        vpx: &VpxIvfFile,
        watch: &'w Watch<'a>,
    ) -> Result<IvfTrack<'w, 'a>, MuxError> {
        let first_key = first_key_frame(&file, vpx.codec, watch)?;
        file.seek(SeekFrom::Start(0))?;
        let read = BufReader::with_capacity(READ_BYTES, Watched::new(file, watch));
        let (reader, fourcc) = IvfReader::of_any_codec(read).map_err(failed)?;
        if fourcc != vpx.codec.fourcc() {
            let codec = vpx.codec.name();
            return Err(MuxError::Failed(format!("the file is not {codec} in IVF")));
        }
        if reader.header().rate == 0 {
            return Err(MuxError::Failed(
                "the IVF file's header names no frame rate".to_owned(),
            ));
        }

        let clock = FrameClock::new(reader.header(), vpx.frame_rate);
        let mut track = IvfTrack::new(reader, clock, FrameCodec::Vpx(vpx.codec), file_length)?;
        let (steps, frame) = track.read_first_frame()?;
        let header = track.clock.header;
        let key_size = first_key.map(|facts| facts.size);
        let stated = |side: u16, of_key: Option<u32>| match side {
            0 => of_key,
            side => Some(u32::from(side)),
        };
        let (Some(width), Some(height)) = (
            stated(header.width, key_size.map(|(width, _)| width)),
            stated(header.height, key_size.map(|(_, height)| height)),
        ) else {
            return Err(MuxError::Failed(
                "the IVF file's header states no picture size, and no key frame of the file \
                 states one"
                    .to_owned(),
            ));
        };
        let codec_private = first_key.and_then(|facts| facts.vp9).map(vp9_codec_private);
        let data = entry_data(
            vpx.codec.codec_id(),
            codec_private.as_deref(),
            (width, height),
            track.clock.frame_nanos(),
        );

        track.entry = TrackEntry::from_source(&data)?;
        track.next = Some(track.block_of(steps, &frame, Vec::new())?);

        Ok(track)
    }

    /// The reader of the frames of `reader`, which the clock `clock` times
    /// and which are of `codec`, in a file `file_length` bytes long. Its
    /// entry is empty
    fn new(
        reader: IvfReader<BufReader<Watched<'w, 'a>>>,
        clock: FrameClock,
        codec: FrameCodec,
        file_length: u64,
    ) -> Result<IvfTrack<'w, 'a>, MuxError> {
        Ok(IvfTrack {
            reader,
            clock,
            times: None,
            entry: TrackEntry::from_source(&[])?,
            codec,
            next: None,
            given: Block::default(),
            latest: None,
            frames: 0,
            file_length,
            warnings: Vec::new(),
        })
    }

    /// The first frame the file holds whole: its time in the header's steps
    /// and its bytes. Fails where the file holds none
    fn read_first_frame(&mut self) -> Result<(u64, TemporalUnitBuf), MuxError> {
        self.read_frame()?
            .ok_or_else(|| MuxError::Failed("the IVF file holds no whole frame".to_owned()))
    }

    /// The next frame the file holds whole: its time in the header's steps
    /// and its unit. `None` at the file's end, and where the file ends
    /// inside a frame. The track then ends with a warning
    fn read_frame(&mut self) -> Result<Option<(u64, TemporalUnitBuf)>, MuxError> {
        match self.reader.next_frame() {
            Ok(frame) => {
                self.frames += u64::from(frame.is_some());
                Ok(frame.map(|frame| (frame.time, frame.unit)))
            }
            // the read of a frame fails so on a file that ends inside it or
            // inside its header
            Err(Failure::Stream(_)) => {
                self.warnings
                    .push("the source ends inside a frame. Its track ends there".to_owned());
                Ok(None)
            }
            Err(failure) => Err(failed(failure)),
        }
    }

    /// The next block, made in `room`. `None` at the file's end
    fn read_block(&mut self, room: TemporalUnitBuf) -> Result<Option<Block>, MuxError> {
        let Some((steps, unit)) = self.read_frame()? else {
            if let Some(times) = &self.times {
                times.check_the_count(self.frames)?;
            }

            return Ok(None);
        };

        self.block_of(steps, &unit, room).map(Some)
    }

    /// The block of `unit`, the frame read last, at `steps` of the header's
    /// rate or at its time in the times file, made in `room`. Fails on a
    /// frame whose time does not fit 64 bits of nanoseconds, and on one past
    /// the last time listed. Fails on a frame that does not follow the frame
    /// ahead of it (`ivf_frame_follows`)
    fn block_of(
        &mut self,
        steps: u64,
        unit: TemporalUnit,
        mut room: TemporalUnitBuf,
    ) -> Result<Block, MuxError> {
        let frame = self.frames;
        let place = frame.saturating_sub(1);
        let time = match &self.times {
            Some(times) => times.time_of(place)?,
            None => self.clock.nanos(steps).ok_or_else(|| {
                MuxError::Failed(format!(
                    "the time of frame {frame} of the IVF file does not fit 64 bits of \
                     nanoseconds"
                ))
            })?,
        };
        let vpx_header = match self.codec {
            FrameCodec::Av1(_) => None,
            FrameCodec::Vpx(codec) => Some(codec.frame_header(unit)),
        };
        let shown = vpx_header.is_none_or(|header| header.shown);
        if let Some((ahead, ahead_shown)) = self.latest
            && !ivf_frame_follows(time, shown, ahead, ahead_shown)
        {
            return Err(MuxError::Failed(format!(
                "frame {frame} of the IVF file lies at or before the time of the frame ahead \
                 of it, and each frame of a track lies later than the frame ahead of it"
            )));
        }

        self.latest = Some((time, shown));

        room.clear();
        let keyframe = match &mut self.codec {
            FrameCodec::Av1(in_force) => block_of_unit(unit, in_force, &mut room)
                .map_err(|why| MuxError::Failed(format!("frame {frame} of the IVF file {why}")))?,
            FrameCodec::Vpx(_) => {
                room.extend_from_slice(unit);
                vpx_header.is_some_and(|header| header.keyframe)
            }
        };

        Ok(Block {
            place,
            time,
            bytes: room,
            keyframe,
            shown,
        })
    }

    /// The time the output gives `block`: its time in the times file, or
    /// its time at its nearest millisecond (`at_its_millisecond`)
    fn time_of(&self, block: &Block) -> Duration {
        match self.times {
            Some(_) => Duration::from_nanos(block.time),
            None => at_its_millisecond(block.time),
        }
    }
}

impl OneTrackFile for IvfTrack<'_, '_> {
    fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    fn file_length(&self) -> u64 {
        self.file_length
    }

    fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn ivf_rate(&self) -> Option<(u32, u32)> {
        let header = self.clock.header;

        Some((header.rate, header.scale))
    }

    fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        Ok(self.next.as_ref().map(|block| self.time_of(block)))
    }

    /// The next block. It lasts until the block after it, which is read
    /// first. The last lasts the track's DefaultDuration. With a times file
    /// it lasts until the next frame listed.
    ///
    /// A block of a frame that shows no picture states no duration, and
    /// nor does the block ahead of it. Each lasts the DefaultDuration, as
    /// every block of mkvmerge's file of VP8 does [measured: mkvmerge v100].
    /// libvpx times a VP8 frame that shows none one tick after the frame
    /// ahead of it. By the time to the next block, that frame ahead would
    /// last one tick
    fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError> {
        let Some(next) = self.next.take() else {
            return Ok(None);
        };
        let room = std::mem::replace(&mut self.given, next).bytes;
        self.next = self.read_block(room)?;

        let given = &self.given;
        let lasts = match &self.times {
            Some(times) => times.lasts(given.place),
            None => (self.next.as_ref())
                .filter(|after| given.shown && after.shown)
                .map(|after| self.clock.lasts(given.time, after.time)),
        };
        let mut packet = Packet::new(self.time_of(given), &given.bytes);
        packet.keyframe = given.keyframe;
        packet.duration = lasts.map(Duration::from_nanos);

        Ok(Some(packet))
    }
}

/// The time remuxkit's IVF reader gives a frame at `steps` of the rate of
/// `header`, in nanoseconds, where the probe reads the track's frame rate
/// as `frame_rate` (`FrameClock::nanos`). `None` where the time does not
/// fit 64 bits, and where the header names no rate
pub(crate) fn ivf_frame_nanos(
    header: IvfHeader,
    frame_rate: Option<(u32, u32)>,
    steps: u64,
) -> Option<u64> {
    FrameClock::new(header, frame_rate).nanos(steps)
}

/// Whether remuxkit's IVF reader takes a frame at `time` nanoseconds after
/// the frame ahead of it, at `ahead`. Each frame lies later than the frame
/// ahead of it. Two frames may lie at one time where one of them shows no
/// picture. `shown` and `ahead_shown` say whether each shows one.
///
/// libvpx times a VP8 frame that shows none one tick after the frame ahead
/// of it. Under a header of one tick a frame, that is the time of the frame
/// after it. mkvmerge writes both blocks at that time, and the file decodes
/// whole [measured: mkvmerge v100]
pub(crate) fn ivf_frame_follows(time: u64, shown: bool, ahead: u64, ahead_shown: bool) -> bool {
    time > ahead || (time == ahead && !(shown && ahead_shown))
}

/// The time `nanos` at its nearest millisecond, where today's route writes
/// a frame of an IVF file. mkvmerge writes a track of pictures in
/// milliseconds, and counts the Segment's Duration from those times. The
/// muxer counts the Duration from the times it is given
fn at_its_millisecond(nanos: u64) -> Duration {
    Duration::from_nanos(nearest_millis(nanos) * MILLISECOND)
}

/// `failure` of the read of an IVF file
fn failed(failure: Failure) -> MuxError {
    match failure {
        Failure::Cancelled => MuxError::Cancelled,
        Failure::Io(error) => error.into(),
        Failure::Stream(reason) => MuxError::Failed(reason),
    }
}

/// What the first key frame of `file`, an IVF file of `codec`, states of
/// its stream. The file is read from its start through a handle of its
/// own, up to that frame, and `watch` hears the read. mkvmerge makes a VP9
/// track's CodecPrivate of the first key frame, where frames that are
/// none come first [measured: mkvmerge v100]. `None` where no frame the
/// file holds whole is a key frame whose header reads
fn first_key_frame(
    file: &File,
    codec: VpxCodec,
    watch: &Watch,
) -> Result<Option<KeyFrameFacts>, MuxError> {
    let read = Watched::new(file.try_clone()?, watch);
    // the mux's own read of the frames tells how far it has come
    read.tell_nothing();
    let (mut reader, _) = IvfReader::of_any_codec(BufReader::new(read)).map_err(failed)?;
    loop {
        match reader.next_frame() {
            Ok(Some(frame)) => {
                if let Some(facts) = codec.frame_header(&frame.unit).stream {
                    return Ok(Some(facts));
                }
            }
            // the frames the file holds whole are read
            Ok(None) | Err(Failure::Stream(_)) => return Ok(None),
            Err(failure) => return Err(failed(failure)),
        }
    }
}

/// Whether `obu` lies outside the first operating point of a stream whose
/// first operating point is `operating_point_idc`, and a decoder drops it
/// (AV1 7.5). A sequence header and a temporal delimiter never do, and
/// neither does an OBU without an extension
fn outside_operating_point(obu: &ParsedObu, operating_point_idc: u16) -> bool {
    let kind = obu.obu_type();
    if matches!(kind, OBU_SEQUENCE_HEADER | OBU_TEMPORAL_DELIMITER)
        || operating_point_idc == 0
        || !obu.has_extension()
    {
        return false;
    }

    let extension = obu.bytes[1];
    let (temporal_id, spatial_id) = (extension >> 5, (extension >> 3) & 0b11);
    let in_temporal_layer = (operating_point_idc >> temporal_id) & 1 == 1;
    let in_spatial_layer = (operating_point_idc >> (spatial_id + 8)) & 1 == 1;

    !in_temporal_layer || !in_spatial_layer
}

/// Writes `unit` into `out` as a block holds it, and says whether it is a
/// keyframe. `in_force` is the sequence header in force ahead of the unit,
/// and becomes the one in force after it.
///
/// The unit loses its temporal delimiter, its padding, its redundant frame
/// headers and the OBUs outside the first operating point. Each OBU with a
/// size field gets it in the fewest bytes. The unit is a keyframe where its
/// last frame header is that of a key frame, and none where it shows an
/// existing frame. A keyframe without a sequence header of its own gets the
/// one in force in front. Fails on a unit whose OBUs or sequence header
/// cannot be read, on one with a temporal delimiter past its start, and on
/// one that leaves nothing
fn block_of_unit(
    unit: TemporalUnit,
    in_force: &mut Option<InForce>,
    out: &mut TemporalUnitBuf,
) -> Result<bool, String> {
    let obus = obus(unit).map_err(|reason| format!("does not split into OBUs: {reason}"))?;
    let mut keyframe = false;
    let mut own_sequence_header = false;
    for (index, obu) in obus.iter().enumerate() {
        let idc = in_force
            .as_ref()
            .map_or(0, |sequence| sequence.facts.operating_point_idc);
        if outside_operating_point(obu, idc) {
            continue;
        }

        match obu.obu_type() {
            OBU_TEMPORAL_DELIMITER if index == 0 => continue,
            OBU_TEMPORAL_DELIMITER => {
                return Err(
                    "holds a temporal delimiter past its start, and a block holds one \
                            temporal unit"
                        .to_owned(),
                );
            }
            OBU_PADDING | OBU_REDUNDANT_FRAME_HEADER => continue,
            OBU_SEQUENCE_HEADER => {
                let facts = sequence_facts(std::slice::from_ref(obu))
                    .ok_or("holds a sequence header that cannot be read")?;
                *in_force = Some(InForce {
                    obu: obu.bytes.to_vec(),
                    facts,
                });
                own_sequence_header = true;
            }
            OBU_FRAME_HEADER | OBU_FRAME => {
                let facts = in_force.as_ref().map(|sequence| sequence.facts);
                keyframe = is_key_frame_header(obu, facts)?;
            }
            _ => {}
        }

        write_with_fewest_size_bytes(obu, out);
    }

    if keyframe
        && !own_sequence_header
        && let Some(sequence) = in_force
    {
        let mut ahead = TemporalUnitBuf::with_capacity(sequence.obu.len() + out.len());
        for obu in obus_of(&sequence.obu)? {
            write_with_fewest_size_bytes(&obu, &mut ahead);
        }
        ahead.append(out);
        *out = ahead;
    }
    if out.is_empty() {
        return Err("holds no OBU that a block keeps".to_owned());
    }

    Ok(keyframe)
}

/// The OBUs of `bytes`, which a unit held whole
fn obus_of(bytes: &[u8]) -> Result<Vec<ParsedObu<'_>>, String> {
    obus(bytes).map_err(|reason| format!("does not split into OBUs: {reason}"))
}

/// Whether the frame header or frame `obu` is that of a key frame, with
/// `facts` of the sequence header in force. Every frame of a reduced still
/// picture header is one. A frame header that shows an existing frame is
/// none, as mkvmerge counts it (`src/common/av1.cpp:345-363`). Without a
/// sequence header in force, mkvmerge reads no frame header, and counts
/// none (AV1 5.9.2)
fn is_key_frame_header(obu: &ParsedObu, facts: Option<SequenceFacts>) -> Result<bool, String> {
    let Some(facts) = facts else {
        return Ok(false);
    };
    if facts.reduced_still_picture_header {
        return Ok(true);
    }

    let first = *obu.payload().first().ok_or("holds an empty frame header")?;
    let frame_type = (first >> 5) & 0b11;

    Ok(first & SHOW_EXISTING_FRAME == 0 && frame_type == KEY_FRAME)
}

/// Writes `obu` into `out`, with its size in the fewest bytes where it has
/// a size field. Only a unit's last OBU may lack one
fn write_with_fewest_size_bytes(obu: &ParsedObu, out: &mut Vec<u8>) {
    if !obu.has_size_field() {
        out.extend_from_slice(obu.bytes);
        return;
    }

    let payload = obu.payload();
    out.extend_from_slice(&obu.bytes[..header_len(obu.bytes[0])]);
    write_leb128(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

/// The av1C of a stream whose first unit is `unit`, without its RPU and its
/// HDR10+, and what the unit's last sequence header codes. mkvmerge makes
/// the av1C of that sequence header and of the metadata OBUs ahead of the
/// stream's first frame header, each as the stream holds it
/// (`src/common/av1.cpp:506-513, 553-597`). A pass takes the RPU and the
/// HDR10+ out (`av1c_without_dynamic_metadata`). Fails on a unit without a
/// sequence header that can be read
fn av1c_of_first_unit(unit: TemporalUnit) -> Result<(Vec<u8>, SequenceFacts), String> {
    let obus = obus(unit).map_err(|reason| format!("the IVF file's first frame {reason}"))?;
    let mut in_force: Option<(ObuBuf, SequenceFacts)> = None;
    let mut metadata = Vec::new();
    let mut frame_found = false;
    for obu in &obus {
        let idc = in_force
            .as_ref()
            .map_or(0, |(_, facts)| facts.operating_point_idc);
        if outside_operating_point(obu, idc) {
            continue;
        }

        match obu.obu_type() {
            OBU_SEQUENCE_HEADER => {
                let facts = sequence_facts(std::slice::from_ref(obu)).ok_or(
                    "the IVF file's first frame holds a sequence header that cannot be read",
                )?;
                in_force = Some((obu.bytes.to_vec(), facts));
            }
            OBU_FRAME_HEADER | OBU_FRAME => frame_found = true,
            OBU_METADATA if !frame_found => metadata.extend_from_slice(obu.bytes),
            _ => {}
        }
    }
    let Some((sequence_header, facts)) = in_force else {
        return Err("the IVF file's first frame holds no sequence header".to_owned());
    };

    let av1c = [&av1c_fields(&facts)[..], &sequence_header, &metadata].concat();
    let av1c = av1c_without_dynamic_metadata(&av1c)
        .map_err(|reason| format!("the IVF file's first frame {reason}"))?;

    Ok((av1c, facts))
}

/// The four bytes of an av1C ahead of its config OBUs, of a stream whose
/// sequence header codes `facts`: the marker and the version, then
/// `seq_profile`, `seq_level_idx_0`, `seq_tier_0`, `high_bitdepth`,
/// `twelve_bit`, `monochrome`, `chroma_subsampling_x`,
/// `chroma_subsampling_y` and `chroma_sample_position`. No initial
/// presentation delay is stated (AV1-ISOBMFF 2.3.3)
fn av1c_fields(facts: &SequenceFacts) -> [u8; 4] {
    let bit = |set: bool, at: u8| u8::from(set) << at;
    let tier = facts.level.tier == Tier::High;
    let (subsampling_x, subsampling_y) = facts.subsampling;
    let flags = bit(tier, 7)
        | bit(facts.high_bitdepth, 6)
        | bit(facts.twelve_bit, 5)
        | bit(facts.mono_chrome, 4)
        | bit(subsampling_x, 3)
        | bit(subsampling_y, 2)
        | facts.sample_position.unwrap_or(0) & 0b11;

    [
        AV1C_MARKER_AND_VERSION,
        facts.seq_profile << 5 | facts.level.code & 0b1_1111,
        flags,
        0,
    ]
}

/// The data of the TrackEntry of the track of an IVF file, as today's route
/// writes it: the number 1, the type, the language, `codec_id`,
/// `codec_private`, the DefaultDuration `frame_nanos`, and the Video master
/// of a picture of `size`. The plan gives the track its UID.
///
/// The display size is the picture's size. mkvmerge sets it so before its
/// AV1 packetizer reads the sequence header
/// (`src/merge/generic_packetizer.cpp:1138-1160`). The packetizer keeps a
/// display size already set (`src/output/p_av1.cpp:56-59`)
fn entry_data(
    codec_id: &[u8],
    codec_private: Option<&[u8]>,
    (width, height): (u32, u32),
    frame_nanos: Option<u64>,
) -> Vec<u8> {
    let mut video = Vec::new();
    write_uint(&mut video, id::PIXEL_WIDTH, width.into());
    write_uint(&mut video, id::PIXEL_HEIGHT, height.into());
    write_uint(&mut video, id::DISPLAY_WIDTH, width.into());
    write_uint(&mut video, id::DISPLAY_HEIGHT, height.into());

    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, VIDEO);
    write_element(&mut data, id::LANGUAGE, UNDETERMINED);
    write_element(&mut data, id::CODEC_ID, codec_id);
    if let Some(codec_private) = codec_private {
        write_element(&mut data, id::CODEC_PRIVATE, codec_private);
    }
    if let Some(frame_nanos) = frame_nanos {
        write_uint(&mut data, id::DEFAULT_DURATION, frame_nanos);
    }
    write_element(&mut data, id::LANGUAGE_BCP47, UNDETERMINED);
    write_element(&mut data, id::VIDEO, &video);

    data
}
