use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use muxkit::ebml::{children, uint_child, write_element};
use muxkit::{Additions, FrameBuf, Frames, Packet, PacketBuf, TrackEntry, id};

use super::feed::Feeds;
use super::queue::{Lanes, Spare};
use super::{Mux, MuxError, MuxedTrack, Reading, of_source};
use crate::dovi::{Conversion, Converting, Failure, copied_av1c};
use crate::spec::VideoCodec;

/// The BlockAddID and the BlockAddIDType of ITU-T T.35 metadata, HDR10+
/// for one. A WebM file's entries state no mapping of it
const T35_BLOCK_ADD_ID: u64 = 4;
const T35_MAPPING_TYPE: u64 = 4;

/// The pass of each converted track of one read of a file, and the packets
/// of the read that wait for its frames.
///
/// A converted track's packets go through its pass on their way to the
/// output. Each keeps its time, its duration, its flags and its
/// BlockMores. Its frame is the one the pass gives back, and its own where
/// the pass only reads. An HEVC frame whose NAL unit lengths do not match
/// its size goes out as the source has it. Where the pass changes the
/// track's frames, the job warns of how many such frames the track has.
/// The read gives its packets in its file's order, the converted ones
/// among them, each at the time it has.
///
/// A pass may give a frame back later than it takes it. The read then goes
/// on, and every packet it reads waits behind that frame's packet. The
/// waiting packets count against the bound of the reader's lanes.
///
/// A pass that writes metadata files into the frames gives each frame the
/// entry of its place among the frames shown. A pass that writes metadata
/// files out of the frames writes the entry of each frame into them. The
/// read must not leave a frame out past the file's start for either pass
#[derive(Default)]
pub(super) struct ConversionStage {
    tracks: Vec<ConvertedTrack>,
    waiting: VecDeque<Waiting>,
    /// The place of the oldest waiting packet among all the packets that
    /// waited
    first_waiting: u64,
    /// The packet given last, and its frame where the pass made it. A
    /// packet given borrows them
    given: PacketBuf,
    given_frame: FrameBuf,
    /// The BlockAdditionals of the packet given last that the output
    /// keeps, where the conversion removes others, and where each lies
    kept_additions: Vec<u8>,
    kept_ranges: Vec<(u64, Range<usize>)>,
    /// The buffers of packets that went out, for the next packets to wait
    /// in. A buffer goes to a packet of about its size: one that held a
    /// picture's frame and then a sound's would keep the frame's room
    spare: Spare,
    /// Whether every pass has ended
    ended: bool,
    /// Whether a pass writes metadata files into the frames or out of them
    places_entries: bool,
    /// What the read met and went on from, taken from it while it is read
    met: Vec<String>,
    warnings: Vec<String>,
}

/// A converted track of the read, and its pass
struct ConvertedTrack {
    /// Its number in its file
    number: u64,
    /// The track as the job's messages name it
    label: String,
    conversion: Conversion,
    /// `None` once the pass has ended
    converting: Option<Converting>,
    /// Whether the pass gives a frame back later than it takes it
    holds_frames: bool,
    /// How many frames the pass has been given
    given: u64,
    /// Each frame the pass holds: its decode number, and the place of its
    /// packet among all the packets that waited
    awaited: VecDeque<(u64, u64)>,
    /// The BlockAddIDs whose BlockMores the output leaves out
    removed_additions: Vec<u64>,
}

/// A packet of the read that waits
struct Waiting {
    /// The number of its track in its file
    number: u64,
    /// The packet as its read gave it. A converted packet holds no frame
    /// here
    packet: PacketBuf,
    /// The place of its track among the converted tracks, for a converted
    /// packet
    converted: Option<usize>,
    /// The frame its pass gave back
    frame: Option<FrameBuf>,
    /// The bytes it counts against the lanes' bound: its frames and its
    /// BlockAdditionals as its read gave them
    counted: u64,
}

impl Waiting {
    /// Whether the packet can go out
    fn is_ready(&self) -> bool {
        self.converted.is_none() || self.frame.is_some()
    }
}

impl ConvertedTrack {
    /// Gives the frame of `packet` to the pass
    fn give(&mut self, packet: &Packet<'_>) -> Result<(), MuxError> {
        let label = &self.label;
        let frame = packet.frames.only().ok_or_else(|| {
            MuxError::Failed(format!(
                "track {label} has a laced block, and its conversion takes a frame a block"
            ))
        })?;
        let ended = || MuxError::Failed(format!("track {label} goes on after its pass ended"));
        let converting = self.converting.as_mut().ok_or_else(ended)?;
        let time = u64::try_from(packet.time.as_nanos()).unwrap_or(u64::MAX);
        converting.frame(self.given, time, frame).map_err(failed)?;
        self.given += 1;

        Ok(())
    }
}

impl ConversionStage {
    /// Begins the pass of `conversion` over `track`, a track of the read,
    /// whose entry the read gives as `entry`. The metadata files the pass
    /// writes into the frames are read here, ahead of the output. They
    /// pass over the entries of the `left_out_ahead` frames the read leaves
    /// out ahead of every frame it gives. Returns the entry the output
    /// gives the track (`converted_entry`)
    pub(super) fn add_track(
        &mut self,
        track: &MuxedTrack,
        conversion: &Conversion,
        entry: &TrackEntry,
        left_out_ahead: u64,
    ) -> Result<TrackEntry, MuxError> {
        let codec_id = entry.child(id::CODEC_ID).map(without_padding);
        let injection = conversion.read_injection().map_err(failed)?;
        let injection = injection.map(|injection| injection.passing_over(left_out_ahead));
        self.places_entries |= injection.is_some() || writes_files_out(conversion);
        let converting = Converting::begin(
            conversion,
            injection,
            &track.label,
            codec_id,
            entry.codec_private(),
        );
        let converting = converting.map_err(failed)?;
        let converting = converting.writing_damaged_frames_unconverted();
        let converted = converted_entry(entry, track.number, conversion)?;
        self.tracks.push(ConvertedTrack {
            number: track.number,
            label: track.label.clone(),
            conversion: conversion.clone(),
            holds_frames: converting.holds_frames(),
            converting: Some(converting),
            given: 0,
            awaited: VecDeque::new(),
            removed_additions: removed_additions(entry, conversion)?,
        });

        Ok(converted)
    }

    /// The place among the converted tracks of the track numbered `number`
    /// in its file
    fn place_of(&self, number: u64) -> Option<usize> {
        self.tracks.iter().position(|track| track.number == number)
    }

    /// The time of the packet `next_packet` gives next, in the file's own
    /// count. `None` at the end. `file` is the read of `source`, one of the
    /// sources of `job`
    pub(super) fn next_time(
        &mut self,
        file: &mut Reading<'_, '_, '_>,
        job: &Mux,
        source: usize,
    ) -> Result<Option<Duration>, MuxError> {
        if let Some(waiting) = self.waiting.front() {
            return Ok(Some(waiting.packet.as_packet().time));
        }

        let time = file.next_time(job, source)?;
        // an HEVC frame the read leaves out after a pass gave its frames
        // back may be shown ahead of them. The files a pass writes out of
        // the frames would lack the frames left out at the end
        let checked =
            |track: &ConvertedTrack| track.holds_frames || writes_files_out(&track.conversion);
        if self.tracks.iter().any(checked) {
            self.check_the_read(file)
                .map_err(|error| of_source(job, source, error))?;
        }

        Ok(time)
    }

    /// The number, in its file, of the track of the packet `next_packet`
    /// gives next
    pub(super) fn next_track(
        &mut self,
        file: &mut Reading<'_, '_, '_>,
        job: &Mux,
        source: usize,
    ) -> Result<Option<u64>, MuxError> {
        match self.waiting.front() {
            Some(waiting) => Ok(Some(waiting.number)),
            None => file.next_track(job, source),
        }
    }

    /// The next packet of the read, with its track's number in its file. A
    /// converted packet has the frame its pass gave back. The packets that
    /// wait count against the bound of `lanes`. A packet of a track that
    /// `feeds` feeds to an encode is fed as it is read
    pub(super) fn next_packet<'r>(
        &'r mut self,
        file: &'r mut Reading<'_, '_, '_>,
        lanes: &mut Lanes,
        feeds: &mut Feeds,
        job: &Mux,
        source: usize,
    ) -> Result<Option<(u64, Packet<'r>)>, MuxError> {
        if self.waiting.is_empty() {
            let number = file.next_track(job, source)?;
            // the look at the next packet reads past what the file leaves
            // out
            self.check_the_read(file)
                .map_err(|error| of_source(job, source, error))?;
            match number.and_then(|number| self.place_of(number)) {
                None => {
                    let next = file.next_packet(job, source)?;
                    if let Some((number, packet)) = &next {
                        feeds.feed(*number, packet, false);
                    }
                    return Ok(next);
                }
                Some(place) if !self.tracks[place].holds_frames => {
                    let converted = self.converted_at_once(place, file, feeds, job, source);
                    return converted.map_err(|error| of_source(job, source, error));
                }
                Some(_) => {}
            }
        }

        loop {
            if self.waiting.front().is_some_and(Waiting::is_ready) {
                break;
            }
            if self.ended {
                return match self.waiting.front() {
                    None => Ok(None),
                    Some(head) => Err(of_source(job, source, self.no_frame_for(head))),
                };
            }

            let read = self.read_ahead(file, lanes, feeds, job, source);
            read.map_err(|error| of_source(job, source, error))?;
        }

        Ok(self.given_from_the_head(lanes))
    }

    /// The next packet of `file`, the read of `source`, which is a packet
    /// of the converted track at `place`. Its pass gives each frame back as
    /// it takes it. A pass that only reads leaves the packet as the read
    /// gives it
    fn converted_at_once<'r>(
        &'r mut self,
        place: usize,
        file: &'r mut Reading<'_, '_, '_>,
        feeds: &mut Feeds,
        job: &Mux,
        source: usize,
    ) -> Result<Option<(u64, Packet<'r>)>, MuxError> {
        let Some((number, packet)) = file.next_packet(job, source)? else {
            return Ok(None);
        };
        feeds.feed(number, &packet, false);
        let track = &mut self.tracks[place];
        track.give(&packet)?;
        let decoded = track.given - 1;
        let converting = track.converting.as_mut();
        let back = converting.and_then(|converting| converting.take().next());
        let frame = match back {
            Some((back, frame)) if back == decoded => frame,
            _ => {
                return Err(MuxError::Failed(format!(
                    "the pass of track {} did not give back frame {decoded} as it took it",
                    track.label
                )));
            }
        };
        // the frame given before is written, and the pass's next frame
        // takes its room
        let written = std::mem::replace(&mut self.given_frame, frame);
        if let Some(converting) = &mut track.converting {
            converting.give_back(written);
        }
        if !self.tracks[place].conversion.changes_frames() {
            return Ok(Some((number, packet)));
        }

        let removed = &self.tracks[place].removed_additions;
        let additions = keep_additions(
            &packet,
            removed,
            &mut self.kept_additions,
            &mut self.kept_ranges,
        );

        let mut converted = packet;
        converted.frames = Frames::one(&self.given_frame);
        if additions {
            converted.additions = Additions::listed(&self.kept_additions, &self.kept_ranges);
        }

        Ok(Some((number, converted)))
    }

    /// Reads the next packet of `file`, the read of `source`, ahead of the
    /// output, for an encode that waits for more of its feed. The packet is
    /// fed where `feeds` feeds its track. `false` at the read's end, once
    /// every packet is read
    pub(super) fn read_one_ahead(
        &mut self,
        file: &mut Reading<'_, '_, '_>,
        lanes: &mut Lanes,
        feeds: &mut Feeds,
        job: &Mux,
        source: usize,
    ) -> Result<bool, MuxError> {
        if self.ended {
            return Ok(false);
        }
        let read = self.read_ahead(file, lanes, feeds, job, source);

        read.map_err(|error| of_source(job, source, error))
    }

    /// Reads the next packet of `file`, the read of `source`, into the
    /// packets that wait. A converted packet's frame goes to its pass, and
    /// the frames the pass gives back go to their packets. A packet that
    /// `feeds` feeds is fed. One the output does not keep then waits for
    /// nothing. At the file's end every pass ends, and gives back the frames
    /// it held. `false` there
    fn read_ahead(
        &mut self,
        file: &mut Reading<'_, '_, '_>,
        lanes: &mut Lanes,
        feeds: &mut Feeds,
        job: &Mux,
        source: usize,
    ) -> Result<bool, MuxError> {
        let Some((number, packet)) = file.next_packet(job, source)? else {
            self.check_the_read(file)?;
            self.end_passes()?;
            return Ok(false);
        };
        feeds.feed(number, &packet, true);
        if feeds.only_feeds(number) {
            return Ok(true);
        }
        let counted = data_bytes(&packet);
        let converted = self.place_of(number);
        let held = match converted {
            Some(place) => {
                let removed = &self.tracks[place].removed_additions;
                let mut without_frame = packet;
                without_frame.frames = Frames::one(&[]);
                let (data, ranges) = (&mut self.kept_additions, &mut self.kept_ranges);
                if keep_additions(&packet, removed, data, ranges) {
                    without_frame.additions = Additions::listed(data, ranges);
                }
                let bytes = data_bytes(&without_frame) as usize;
                let mut held = self.spare.take(bytes).unwrap_or_default();
                held.hold(&without_frame);

                let track = &mut self.tracks[place];
                track.give(&packet)?;
                let placed = self.first_waiting + self.waiting.len() as u64;
                track.awaited.push_back((track.given - 1, placed));

                held
            }
            None => {
                let mut held = self.spare.take(counted as usize).unwrap_or_default();
                held.hold(&packet);

                held
            }
        };
        self.waiting.push_back(Waiting {
            number,
            packet: held,
            converted,
            frame: None,
            counted,
        });
        if !lanes.hold_outside(counted) {
            return Err(self.held_too_much(lanes, feeds));
        }

        // a frame given after a gap in the read is checked before the pass
        // gives any frame back
        self.check_the_read(file)?;
        if let Some(place) = converted {
            self.take_frames_back(place)?;
        }

        Ok(true)
    }

    /// Takes what the read of `file` met so far. Fails where the read left
    /// frames out past the file's start while a pass writes metadata files
    /// into the frames: every frame after the gap would take the entry of
    /// another frame. Fails too while a pass writes metadata files out of
    /// the frames, whatever else it does: those files would lack the frames
    /// left out
    fn check_the_read(&mut self, file: &mut Reading<'_, '_, '_>) -> Result<(), MuxError> {
        if !self.places_entries {
            return Ok(());
        }

        let (met, left_out) = file.take_warnings_noting_frames_left_out();
        self.met.extend(met);
        if !left_out {
            return Ok(());
        }

        let reading = (self.tracks.iter()).find(|track| writes_files_out(&track.conversion));
        if let Some(track) = reading {
            return Err(MuxError::Failed(format!(
                "the source leaves frames out where it is cut short or damaged, and the metadata \
                 files read out of track {} would lack their entries",
                track.label
            )));
        }

        let placing = |track: &&ConvertedTrack| {
            let converting = track.converting.as_ref();
            converting.is_some_and(Converting::takes_metadata_files)
        };
        let labels: Vec<&str> = (self.tracks.iter().filter(placing))
            .map(|track| track.label.as_str())
            .collect();

        Err(MuxError::Failed(format!(
            "the source leaves frames out where it is cut short or damaged, and the frames of \
             track {} after them would take the entries of others in the metadata files its \
             conversion writes into them",
            labels.join(", ")
        )))
    }

    /// What the read met and went on from that the stage took from it
    pub(super) fn take_reader_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.met)
    }

    /// Gives each frame the pass of the converted track at `place` has
    /// given back to its packet
    fn take_frames_back(&mut self, place: usize) -> Result<(), MuxError> {
        let ConversionStage {
            tracks,
            waiting,
            first_waiting,
            ..
        } = self;
        let track = &mut tracks[place];
        let Some(converting) = &mut track.converting else {
            return Ok(());
        };

        for (decoded, frame) in converting.take() {
            give_back(
                track.label.as_str(),
                &mut track.awaited,
                waiting,
                *first_waiting,
                decoded,
                frame,
            )?;
        }

        Ok(())
    }

    /// Ends the pass of each converted track, and gives the frames each
    /// still held to their packets. The warnings of each pass are kept for
    /// `finish`. A pass that was given no frame fails, as the copy's does
    fn end_passes(&mut self) -> Result<(), MuxError> {
        self.ended = true;
        let ConversionStage {
            tracks,
            waiting,
            first_waiting,
            warnings,
            ..
        } = self;
        for track in tracks.iter_mut() {
            let Some(converting) = track.converting.take() else {
                continue;
            };
            if track.given == 0 {
                return Err(MuxError::Failed(format!(
                    "track {} has no block for its pass",
                    track.label
                )));
            }

            let unconverted = converting.frames_written_unconverted();
            let (summary, mut frames) = converting.finish().map_err(failed)?;
            for (decoded, frame) in frames.take() {
                let label = track.label.as_str();
                give_back(
                    label,
                    &mut track.awaited,
                    waiting,
                    *first_waiting,
                    decoded,
                    frame,
                )?;
            }
            let ended = track.conversion.warnings_of_ended_pass(&summary);
            warnings.extend(ended.map_err(failed)?);
            // a pass that only reads writes every frame as the source has it
            if unconverted > 0 && track.conversion.changes_frames() {
                warnings.push(unconverted_frames_warning(&track.label, unconverted));
            }
        }

        Ok(())
    }

    /// The packet that waited the longest, which is ready. It goes out of
    /// the waiting packets and out of the bound of `lanes`
    fn given_from_the_head(&mut self, lanes: &mut Lanes) -> Option<(u64, Packet<'_>)> {
        let head = self.waiting.pop_front()?;
        self.first_waiting += 1;
        lanes.release_outside(head.counted);
        let gone = std::mem::replace(&mut self.given, head.packet);
        self.spare.keep(gone);
        if let Some(frame) = head.frame {
            self.given_frame = frame;
        }

        let mut packet = self.given.as_packet();
        if head.converted.is_some() {
            packet.frames = Frames::one(&self.given_frame);
        }

        Some((head.number, packet))
    }

    /// The failure of a read whose waiting packets and lanes hold more than
    /// the lanes' bound. It names the converted track whose frame the
    /// oldest packet waits for, or else the encode the read feeds
    fn held_too_much(&self, lanes: &Lanes, feeds: &Feeds) -> MuxError {
        let most = lanes.most_held_bytes() >> 20;
        let head = self.waiting.front().and_then(|head| head.converted);
        let waited_for = head.and_then(|place| self.tracks.get(place));
        if let (None, Some(encode)) = (waited_for, feeds.first_label()) {
            return MuxError::Failed(format!(
                "more than {most} MiB of the source wait for the encode of {encode}"
            ));
        }
        let label = waited_for.map_or("", |track| track.label.as_str());

        MuxError::Failed(format!(
            "more than {most} MiB of the source wait for the frames of the conversion of track \
             {label}"
        ))
    }

    /// The failure of `head`, a converted packet whose pass ended and gave
    /// its frame not back
    fn no_frame_for(&self, head: &Waiting) -> MuxError {
        let track = head.converted.and_then(|place| self.tracks.get(place));
        let label = track.map_or("", |track| track.label.as_str());

        MuxError::Failed(format!(
            "the pass of track {label} ended without a frame of the track's packet at {:?}",
            head.packet.as_packet().time
        ))
    }

    /// Ends the pass of each converted track that has not ended, once the
    /// read has given every packet. Returns the warnings of every pass
    pub(super) fn finish(&mut self, job: &Mux, source: usize) -> Result<Vec<String>, MuxError> {
        if !self.ended {
            self.end_passes()
                .map_err(|error| of_source(job, source, error))?;
        }
        if let Some(head) = self.waiting.front() {
            return Err(of_source(job, source, self.no_frame_for(head)));
        }

        Ok(std::mem::take(&mut self.warnings))
    }
}

/// Gives `frame`, frame `decoded` that the pass of the track `label` gave
/// back, to the packet that waits for it. `awaited` holds the frames the
/// pass holds, with the places of their packets. `first_waiting` is the
/// place of the oldest packet of `waiting`
fn give_back(
    label: &str,
    awaited: &mut VecDeque<(u64, u64)>,
    waiting: &mut VecDeque<Waiting>,
    first_waiting: u64,
    decoded: u64,
    frame: FrameBuf,
) -> Result<(), MuxError> {
    let next = awaited.pop_front();
    let packet = next
        .filter(|(awaited, _)| *awaited == decoded)
        .and_then(|(_, placed)| waiting.get_mut(placed.checked_sub(first_waiting)? as usize));
    let Some(packet) = packet else {
        return Err(MuxError::Failed(format!(
            "the pass of track {label} gave back frame {decoded}, which no packet waits for"
        )));
    };
    packet.frame = Some(frame);

    Ok(())
}

/// The warning of the `frames` frames of track `label` whose NAL unit
/// lengths do not match their sizes, which went out as the source has them
fn unconverted_frames_warning(label: &str, frames: u64) -> String {
    match frames {
        1 => format!(
            "track {label}: 1 frame whose NAL unit lengths do not match its size is written as \
             the source has it, without the conversion"
        ),
        n => format!(
            "track {label}: {n} frames whose NAL unit lengths do not match their sizes are \
             written as the source has them, without the conversion"
        ),
    }
}

/// Lays out the BlockAdditionals of `packet` that the output keeps in
/// `data`, with where each lies in `ranges`, where the output leaves out
/// those of the BlockAddIDs of `removed`. `false`, with nothing laid out,
/// where the packet has none of those
fn keep_additions(
    packet: &Packet<'_>,
    removed: &[u64],
    data: &mut Vec<u8>,
    ranges: &mut Vec<(u64, Range<usize>)>,
) -> bool {
    let removes = |(id, _): &(u64, &[u8])| removed.contains(id);
    if !packet.additions.iter().any(|addition| removes(&addition)) {
        return false;
    }

    data.clear();
    ranges.clear();
    for (id, additional) in packet.additions.iter().filter(|a| !removes(a)) {
        let start = data.len();
        data.extend_from_slice(additional);
        ranges.push((id, start..data.len()));
    }

    true
}

/// Whether the pass of `conversion` writes metadata files out of the
/// frames: an RPU file or an HDR10+ JSON. A pass that changes no frame
/// reads the frames for such files
fn writes_files_out(conversion: &Conversion) -> bool {
    let files = conversion.rpu_out.is_some() || conversion.hdr10plus_out.is_some();

    files || !conversion.changes_frames()
}

/// The bytes of `packet`'s frames and BlockAdditionals
fn data_bytes(packet: &Packet<'_>) -> u64 {
    let frames = packet.frames.iter().map(|frame| frame.len() as u64);
    let additions = packet.additions.iter().map(|(_, data)| data.len() as u64);

    frames.chain(additions).sum()
}

/// `codec_id` without the NUL bytes a Matroska string may end with
fn without_padding(codec_id: &[u8]) -> &[u8] {
    let end = codec_id
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |at| at + 1);

    &codec_id[..end]
}

/// `failure` of a pass
pub(super) fn failed(failure: Failure) -> MuxError {
    match failure {
        Failure::Cancelled => MuxError::Cancelled,
        Failure::Io(error) => error.into(),
        Failure::Stream(reason) => MuxError::Failed(reason),
    }
}

/// The BlockAddIDType of the BlockAdditionMapping whose data is `mapping`
fn mapping_type(mapping: &[u8]) -> Result<Option<u64>, MuxError> {
    let fields = children(mapping)?;

    Ok(uint_child(&fields, id::BLOCK_ADD_ID_TYPE)?)
}

/// `entry`, the entry the read gives of track `number`, with the edits
/// `conversion` makes of it. The mappings of the BlockAddIDTypes the
/// conversion removes go. Its mappings come after the entry's fields. An
/// AV1 track's av1C loses the RPU and the HDR10+ metadata the frames now
/// hold (`Conversion::av1c_edit`). They are the edits a Matroska copy makes
/// of a converted track's entry (`KeptTrack`). The copy also sets the
/// conversion's MaxBlockAdditionID. The muxer states the highest BlockAddID
/// of the blocks it writes in its place (RFC 9559, 5.1.4.1.16)
fn converted_entry(
    entry: &TrackEntry,
    number: u64,
    conversion: &Conversion,
) -> Result<TrackEntry, MuxError> {
    let edits = &conversion.mappings;
    let av1 = entry.child(id::CODEC_ID).map(without_padding)
        == Some(VideoCodec::Av1.codec_id().as_bytes());
    let removed = |mapping: &[u8]| -> Result<bool, MuxError> {
        Ok(mapping_type(mapping)?.is_some_and(|kind| edits.remove.contains(&kind)))
    };

    let mut data = Vec::with_capacity(entry.data().len());
    for field in children(entry.data())? {
        match field.header.id {
            id::BLOCK_ADDITION_MAPPING if removed(field.data)? => {}
            id::CODEC_PRIVATE if av1 && conversion.strips_av1c() => {
                let av1c = copied_av1c(number, field.data).map_err(MuxError::Failed)?;
                write_element(&mut data, id::CODEC_PRIVATE, &av1c);
            }
            _ => data.extend_from_slice(field.bytes),
        }
    }
    for mapping in &edits.add {
        mapping.write(&mut data);
    }

    Ok(TrackEntry::from_source(&data)?)
}

/// The BlockAddIDs of `entry`'s BlockMores that the conversion leaves out:
/// those of the mappings of the BlockAddIDTypes it removes. A WebM file's
/// ITU-T T.35 BlockMores have no mapping. They go where the conversion
/// removes that type
fn removed_additions(entry: &TrackEntry, conversion: &Conversion) -> Result<Vec<u64>, MuxError> {
    let removes = &conversion.mappings.remove;
    let mut removed = Vec::new();
    for field in children(entry.data())? {
        if field.header.id != id::BLOCK_ADDITION_MAPPING
            || !mapping_type(field.data)?.is_some_and(|kind| removes.contains(&kind))
        {
            continue;
        }
        let mapping = children(field.data)?;
        removed.extend(uint_child(&mapping, id::BLOCK_ADD_ID_VALUE)?);
    }
    if removes.contains(&T35_MAPPING_TYPE) && !entry.maps_block_add_id(T35_BLOCK_ADD_ID) {
        removed.push(T35_BLOCK_ADD_ID);
    }

    Ok(removed)
}
