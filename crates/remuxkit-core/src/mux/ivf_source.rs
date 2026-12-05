use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::time::Duration;

use muxkit::ebml::{write_element, write_uint};
use muxkit::{BlockAdditionMapping, Packet, TrackEntry, id};

use super::MuxError;
use super::listed_times::{ListedTimes, whole_frames_or_apart};
use super::one_track::OneTrackFile;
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

/// The shortest step of an IVF header that mkvmerge takes for a frame's
/// DefaultDuration (`src/input/r_ivf.cpp:81-83`)
const SHORTEST_HEADER_STEP: u64 = 1_000_000;

/// How many of a file's first frames show how many steps of the header lie
/// between two frames
const FRAMES_THAT_SHOW_THE_STEP: usize = 16;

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
    /// reads it. The track's DefaultDuration is one frame of it
    pub(crate) frame_rate: Option<(u32, u32)>,
    /// The BlockAdditionMappings of the track's entry: the Dolby Vision
    /// record of the RPUs its frames hold
    pub(crate) mappings: Vec<BlockAdditionMapping>,
    /// The times file of the file's frames. `None` times each frame by its
    /// steps of the header's rate
    pub(crate) times: Option<PathBuf>,
}

/// How the times of an IVF file's frames become nanoseconds, and how long a
/// frame lasts
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameClock {
    header: IvfHeader,
    /// Whether a step of the header lasts whole nanoseconds. Today's route
    /// counts the steps so where the frames fill them, as mkvmerge numbers
    /// such a file's frames in whole nanoseconds of a frame. Here the
    /// header's naming the track's frame rate says so, ahead of the frames
    whole_steps: bool,
    /// Whether the header names the frame rate the probe read. The frames
    /// then lie a step apart
    names_the_frame_rate: bool,
    /// The track's DefaultDuration
    frame_nanos: Option<u64>,
}

impl FrameClock {
    /// The clock of a file of `header` whose track has `frame_rate`. A
    /// frame lasts one frame of that rate. Without one, a frame lasts a
    /// step of the header, where the step lasts a millisecond or more
    fn new(header: IvfHeader, frame_rate: Option<(u32, u32)>) -> FrameClock {
        let (rate, scale) = (u64::from(header.rate), u64::from(header.scale));
        let header_step = (rate > 0).then(|| NANOS_PER_SECOND * scale / rate);
        let frame_nanos = match frame_rate {
            Some((num, den)) if num > 0 => Some(NANOS_PER_SECOND * u64::from(den) / u64::from(num)),
            Some(_) => None,
            None => header_step.filter(|step| *step >= SHORTEST_HEADER_STEP),
        };
        let names_the_rate =
            |(num, den): (u32, u32)| rate * u64::from(den) == scale * u64::from(num);
        let names_the_frame_rate = frame_rate.is_some_and(names_the_rate);

        FrameClock {
            header,
            whole_steps: frame_rate.is_none() || names_the_frame_rate,
            names_the_frame_rate,
            frame_nanos,
        }
    }

    /// The DefaultDuration of the track
    fn frame_nanos(&self) -> Option<u64> {
        self.frame_nanos
    }

    /// The time of a frame at `steps` of the header's rate, in nanoseconds
    /// from 0. `None` where the time does not fit 64 bits, and where the
    /// header names no rate
    fn nanos(&self, steps: u64) -> Option<u64> {
        self.header.nanos(steps, self.whole_steps)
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
}

/// An IVF file of AV1, as a reader of the mux: its one track, which is the
/// stream at index 0. Each frame of the file goes out as a block at the
/// time its frame header states, in the file's order.
///
/// The blocks are what mkvmerge's parser makes of the units. A unit loses
/// its temporal delimiter, its padding, its redundant frame headers and
/// the OBUs outside the first operating point. Each OBU's size takes the
/// fewest bytes. A keyframe without a sequence header gets the one in
/// force in front (`src/common/av1.cpp:457-487, 605-616`).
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
    in_force: Option<InForce>,
    /// The block `next_packet` gives next. `None` at the file's end
    next: Option<Block>,
    /// The block given last. The packet borrows its bytes
    given: Block,
    /// The time of the block made last, in nanoseconds
    latest: Option<u64>,
    /// The steps of the first frames, where the header names the track's
    /// frame rate. `None` once `FRAMES_THAT_SHOW_THE_STEP` frames are read,
    /// and where the header names another rate
    first_steps: Option<Vec<u64>>,
    /// The frames read
    frames: u64,
    file_length: u64,
    warnings: Vec<String>,
}

impl<'w, 'a> IvfTrack<'w, 'a> {
    /// The reader of `file`, `file_length` bytes long, which `watch` hears,
    /// with what `ivf` knows of its track. It reads the first frame, whose
    /// sequence header and metadata give the entry.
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
        let first_steps = (clock.names_the_frame_rate && times.is_none()).then(Vec::new);
        let times = times.map(|times| times.lasting(clock.frame_nanos()));
        let mut track = IvfTrack {
            reader,
            clock,
            times,
            entry: TrackEntry::from_source(&[])?,
            in_force: None,
            next: None,
            given: Block::default(),
            latest: None,
            first_steps,
            frames: 0,
            file_length,
            warnings: Vec::new(),
        };

        let Some((steps, unit)) = track.read_frame()? else {
            return Err(MuxError::Failed(
                "the IVF file holds no whole frame".to_owned(),
            ));
        };
        let (av1c, facts) = av1c_of_first_unit(&unit).map_err(MuxError::Failed)?;
        let data = entry_data(track.clock.header, &facts, &av1c, track.clock.frame_nanos());
        let mut entry = TrackEntry::from_source(&data)?;
        for mapping in &ivf.mappings {
            entry.add_mapping(mapping);
        }

        track.entry = entry;
        track.next = Some(track.block_of(steps, &unit, Vec::new())?);

        Ok(track)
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
            // a file of fewer frames than `FRAMES_THAT_SHOW_THE_STEP`
            self.refuse_a_multiple_of_the_frames_rate()?;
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
    /// the last time listed. Fails on a frame at or before the time of the
    /// frame ahead of it. Fails as `refuse_a_multiple_of_the_frames_rate`
    /// does once the first frames are read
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
        if self.latest.is_some_and(|ahead| time <= ahead) {
            return Err(MuxError::Failed(format!(
                "frame {frame} of the IVF file lies at or before the time of the frame ahead \
                 of it, and each frame of a track lies later than the frame ahead of it"
            )));
        }

        self.latest = Some(time);
        if let Some(first_steps) = &mut self.first_steps {
            first_steps.push(steps);
            if first_steps.len() == FRAMES_THAT_SHOW_THE_STEP {
                self.refuse_a_multiple_of_the_frames_rate()?;
            }
        }

        room.clear();
        let keyframe = block_of_unit(unit, &mut self.in_force, &mut room)
            .map_err(|why| MuxError::Failed(format!("frame {frame} of the IVF file {why}")))?;

        Ok(Block {
            place,
            time,
            bytes: room,
            keyframe,
        })
    }

    /// Fails where the first frames lie the same count of steps apart, 2 or
    /// more, under a header that names the track's frame rate. Such a
    /// header names a multiple of the frames' rate. The probe reads the
    /// track's frame rate from the header. The track's DefaultDuration
    /// would then last a fraction of a frame. The first frames are watched
    /// no longer after the call
    fn refuse_a_multiple_of_the_frames_rate(&mut self) -> Result<(), MuxError> {
        let Some(first_steps) = self.first_steps.take() else {
            return Ok(());
        };
        let Some(apart) = steps_apart(&first_steps).filter(|apart| *apart >= 2) else {
            return Ok(());
        };
        let IvfHeader { rate, scale, .. } = self.clock.header;

        Err(MuxError::Failed(format!(
            "the IVF file's header names a frame rate of {rate}/{scale}, and its frames lie \
             {apart} steps of that rate apart"
        )))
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

/// How many steps apart the frames at `steps` lie, where every frame lies
/// that many steps after the frame ahead of it. `None` for fewer than two
/// frames
fn steps_apart(steps: &[u64]) -> Option<u64> {
    let [first, second, ..] = steps else {
        return None;
    };
    let apart = second.checked_sub(*first)?;
    let alike = (steps.windows(2)).all(|pair| pair[1].checked_sub(pair[0]) == Some(apart));

    alike.then_some(apart)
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
    /// it lasts until the next frame listed
    fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError> {
        let Some(next) = self.next.take() else {
            return Ok(None);
        };
        let room = std::mem::replace(&mut self.given, next).bytes;
        self.next = self.read_block(room)?;

        let given = &self.given;
        let lasts = match &self.times {
            Some(times) => times.lasts(given.place),
            None => (self.next.as_ref()).map(|after| self.clock.lasts(given.time, after.time)),
        };
        let mut packet = Packet::new(self.time_of(given), &given.bytes);
        packet.keyframe = given.keyframe;
        packet.duration = lasts.map(Duration::from_nanos);

        Ok(Some(packet))
    }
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

/// The data of the TrackEntry of the track of an IVF file of `header`,
/// whose sequence header codes `facts`, as today's route writes it: the
/// number 1, the type, the language, the codec, `av1c`, the DefaultDuration
/// `frame_nanos`, and the Video master. The plan gives the track its UID.
///
/// The picture's size is the header's, as mkvmerge takes it. A header of
/// no size has the sequence header's largest frame. The display size is
/// the picture's size. mkvmerge sets it so before its AV1 packetizer reads
/// the sequence header (`src/merge/generic_packetizer.cpp:1138-1160`). The
/// packetizer keeps a display size already set (`src/output/p_av1.cpp:56-59`)
fn entry_data(
    header: IvfHeader,
    facts: &SequenceFacts,
    av1c: &[u8],
    frame_nanos: Option<u64>,
) -> Vec<u8> {
    let (largest_width, largest_height) = facts.max_frame_size;
    let stated = |side: u16, largest: u32| match side {
        0 => u64::from(largest),
        side => u64::from(side),
    };
    let (width, height) = (
        stated(header.width, largest_width),
        stated(header.height, largest_height),
    );
    let mut video = Vec::new();
    write_uint(&mut video, id::PIXEL_WIDTH, width);
    write_uint(&mut video, id::PIXEL_HEIGHT, height);
    write_uint(&mut video, id::DISPLAY_WIDTH, width);
    write_uint(&mut video, id::DISPLAY_HEIGHT, height);

    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, VIDEO);
    write_element(&mut data, id::LANGUAGE, UNDETERMINED);
    write_element(&mut data, id::CODEC_ID, b"V_AV1");
    write_element(&mut data, id::CODEC_PRIVATE, av1c);
    if let Some(frame_nanos) = frame_nanos {
        write_uint(&mut data, id::DEFAULT_DURATION, frame_nanos);
    }
    write_element(&mut data, id::LANGUAGE_BCP47, UNDETERMINED);
    write_element(&mut data, id::VIDEO, &video);

    data
}
