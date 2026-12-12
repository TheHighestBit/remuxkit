use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use muxkit::{BlockAdditionMapping, EntryEdits, FlacTotals, Frames, Packet, PacketBuf, TrackEntry};

use super::encode::Encoding;
use super::encoded_entry::{EncodedTrackPlan, bytes_beside_the_encode, encoded_entry};
use super::feed::FedState;
use super::one_track::OneTrackFile;
use super::sync::synced_nanos;
use super::{Mux, MuxError};
use crate::backends::ffmpeg::fed_encode::{FedEncode, Returned};
use crate::dovi::Failure;
use crate::dovi::GpuStreamPatchInTheMux;
use crate::spec::TrackSync;

mod baked_stream;

/// The CodecID of a FLAC track
const FLAC_CODEC_ID: &[u8] = b"A_FLAC";

/// The cluster length that ffmpeg's Matroska muxer is held to on the pipe
/// of an encode, in milliseconds. Its own on a pipe is a second or 32 KiB,
/// and it gives a cluster's blocks once the cluster ends. A cluster a block
/// gives each block as the encoder makes it [measured: an Opus encode
/// held 52 blocks once its feed was read, and 3 with this]
const CLUSTER_TIME_LIMIT: &str = "1";

/// A track of the output that an encode writes
struct EncodedOutput {
    /// Its number in ffmpeg's stream
    in_stream: u64,
    /// Its place among the output's tracks
    place: usize,
    /// Its TrackNumber in the output
    number: u64,
    uid: u64,
    derived: bool,
    edits: EntryEdits,
    /// The sync the output makes of it
    sync: Option<TrackSync>,
    /// The entry the output gives it, once ffmpeg's has come
    entry: Option<TrackEntry>,
    /// The totals of a FLAC track's frames
    flac: Option<FlacTotals>,
}

/// Where the packets of an `EncodedRead` come from
enum Returning<'w> {
    /// The stream ffmpeg writes of an encode. A thread reads it off the pipe
    Pipe {
        process: Option<FedEncode>,
        returned: Option<Receiver<Returned>>,
    },
    /// The stream a bake wrote to a file ahead of the mux, read as the mux
    /// goes
    Stream {
        file: Box<dyn OneTrackFile + 'w>,
        /// The move of the times of the file the bake read, as its reader
        /// moves them
        moved: Duration,
        /// The packet read next, which waits for its source frame
        ahead: Option<PacketBuf>,
    },
}

/// The read of the stream ffmpeg writes of one encode, or of the stream a
/// bake wrote. A thread reads ffmpeg's stream as ffmpeg writes it, and the
/// read takes what the thread found without waiting for more, or waits
/// where the mux has nothing else to write. A bake's stream is read here
/// as far as the mux has read the bake's source frames.
///
/// The encoded packets go out in the order ffmpeg writes them, each at its
/// own time. A carried frame takes the time of its source frame. The entry
/// of each track comes ahead of its first packet, and the mux writes it
/// into the room the head kept for it. The entry of a bake's track is known
/// ahead of the head, and the head holds it
pub(super) struct EncodedRead<'w> {
    /// How a message names the fed track: `video #0`
    label: String,
    /// The reader of the fed track, by its place among the readers. `None`
    /// for a bake whose source track is not read
    pub(super) fed_reader: Option<usize>,
    returning: Returning<'w>,
    state: Option<Rc<RefCell<FedState>>>,
    /// The fed track's entry, as its reader gives it, once the encode runs
    fed_entry: Option<TrackEntry>,
    outputs: Vec<EncodedOutput>,
    /// The mappings of the metadata a carry writes into the frames
    mappings: Vec<BlockAdditionMapping>,
    /// The aspect the plan shows an encoded picture at
    shown_aspect: Option<(u64, u64)>,
    /// The bytes the zones of an x265 line take in each entry
    recorded_zones: u64,
    patch: Option<GpuStreamPatchInTheMux>,
    /// The packets that are back from ffmpeg, in its order, each with its
    /// track's number in ffmpeg's stream
    ready: VecDeque<(u64, PacketBuf)>,
    /// The packet given last. A packet given borrows it
    given: PacketBuf,
    /// The entries to write into the output, each by its track's place
    late: Vec<(usize, TrackEntry)>,
    /// The latest time of a packet that came back and left the carry
    last_returned: Option<Duration>,
    /// The packets that came back
    returned_count: u64,
    /// Whether ffmpeg's stream has ended
    ended: bool,
    /// Whether the encode is no longer waited for, since what waits behind
    /// it passes the bound
    let_go: bool,
}

/// The tracks of the output that the encode or the bake at `source` among
/// the sources of `job` writes. `derived` are those kept beside the fed
/// track, by their numbers in the stream
fn outputs_of(job: &Mux, source: usize, derived: &[u64]) -> Vec<EncodedOutput> {
    (job.tracks.iter().enumerate())
        .filter(|(_, track)| track.source == source)
        .map(|(place, track)| EncodedOutput {
            in_stream: track.number,
            place,
            number: 0,
            uid: track.uid,
            derived: derived.contains(&track.number),
            edits: track.entry.clone(),
            sync: track.sync,
            entry: None,
            flac: None,
        })
        .collect()
}

impl<'w> EncodedRead<'w> {
    /// The read of the encode of `encoding`, which is the source at
    /// `source` among the sources of `job`. Its fed track is read by the
    /// reader at `fed_reader`. Nothing runs until `start`
    pub(super) fn new(job: &Mux, source: usize, encoding: &Encoding, fed_reader: usize) -> Self {
        let mappings = (encoding.carry.as_ref()).map_or_else(Vec::new, |c| c.mappings.clone());
        let patch = encoding.gpu_stream_patch.zip(encoding.run.encoder);

        EncodedRead {
            label: encoding.run.label.clone(),
            fed_reader: Some(fed_reader),
            returning: Returning::Pipe {
                process: None,
                returned: None,
            },
            state: None,
            fed_entry: None,
            outputs: outputs_of(job, source, &encoding.derived),
            mappings,
            shown_aspect: encoding.shown_aspect,
            recorded_zones: encoding.recorded_zones,
            patch: patch.map(|(patch, encoder)| GpuStreamPatchInTheMux::new(patch, encoder.codec)),
            ready: VecDeque::new(),
            given: PacketBuf::default(),
            late: Vec::new(),
            last_returned: None,
            returned_count: 0,
            ended: false,
            let_go: false,
        }
    }

    /// The bytes of a bake's stream. An encode's stream is no file
    pub(super) fn file_length(&self) -> u64 {
        match &self.returning {
            Returning::Pipe { .. } => 0,
            Returning::Stream { file, .. } => file.file_length(),
        }
    }

    /// Whether the output keeps a track the encode writes. An encode that
    /// is only extracted writes nothing to its stdout
    pub(super) fn writes_a_kept_track(&self) -> bool {
        !self.outputs.is_empty()
    }

    /// The bytes the head keeps for the entry of each track the encode
    /// writes, by its place among the output's tracks. `picture` says
    /// whether the fed track is a picture: ffmpeg's entries of x265 tracks
    /// take 2.6 to 2.9 KB, and of audio tracks 70 to 113 bytes. The zones
    /// of an x265 line take their own bytes on top. So do what the entry
    /// takes of `fed`, the fed track's entry, the plan's edits and the
    /// carry's mappings (`bytes_beside_the_encode`)
    pub(super) fn rooms(
        &self,
        picture: bool,
        fed: &TrackEntry,
    ) -> Result<Vec<(usize, u64)>, MuxError> {
        let base: u64 = if picture { 8 * 1024 } else { 1024 };
        let base = base + self.recorded_zones;
        let rooms = self.outputs.iter().map(|output| {
            let beside = bytes_beside_the_encode(fed, &output.edits, &self.mappings)?;

            Ok((output.place, base + beside))
        });

        rooms.collect()
    }

    /// Notes the TrackNumber the output gives the track at `place`
    pub(super) fn number_track(&mut self, place: usize, number: u64) {
        if let Some(output) = self.outputs.iter_mut().find(|output| output.place == place) {
            output.number = number;
        }
    }

    /// Starts the read of the encode that `process` runs, whose stream the
    /// thread of `returned` reads. `state` is what the feed shares with it.
    /// `fed_entry` is the fed track's entry
    pub(super) fn start(
        &mut self,
        process: FedEncode,
        returned: Receiver<Returned>,
        state: Rc<RefCell<FedState>>,
        fed_entry: TrackEntry,
    ) {
        self.returning = Returning::Pipe {
            process: Some(process),
            returned: Some(returned),
        };
        self.state = Some(state);
        self.fed_entry = Some(fed_entry);
    }

    /// Reads the stream that `returned` gives, as a thread gives it, with no
    /// ffmpeg and no feed. `fed_entry` is the fed track's entry
    #[cfg(test)]
    pub(super) fn read_by_hand(&mut self, returned: Receiver<Returned>, fed_entry: TrackEntry) {
        self.returning = Returning::Pipe {
            process: None,
            returned: Some(returned),
        };
        self.fed_entry = Some(fed_entry);
    }

    /// Takes what the thread has read of ffmpeg's stream, without waiting.
    /// Reads a bake's stream as far as its carry takes it
    pub(super) fn take_returned(&mut self) -> Result<(), MuxError> {
        while !self.ended {
            let returned = match &mut self.returning {
                Returning::Pipe {
                    returned: Some(returned),
                    ..
                } => returned.try_recv(),
                Returning::Pipe { returned: None, .. } => return Ok(()),
                Returning::Stream { .. } => match self.read_stream()? {
                    true => continue,
                    false => break,
                },
            };
            match returned {
                Ok(item) => self.take(item)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.end_stream()?,
            }
        }

        self.take_carried()
    }

    /// Waits for the thread to read the next part of ffmpeg's stream, and
    /// takes it. A bake's stream is read as far as its carry takes it
    pub(super) fn wait_for_returned(&mut self) -> Result<(), MuxError> {
        if self.ended {
            return Ok(());
        }
        let returned = match &self.returning {
            Returning::Pipe {
                returned: Some(returned),
                ..
            } => returned.recv(),
            Returning::Pipe { returned: None, .. } => return self.end_stream(),
            Returning::Stream { .. } => return self.take_returned(),
        };
        match returned {
            Ok(item) => self.take(item)?,
            Err(_) => self.end_stream()?,
        }

        self.take_returned()
    }

    fn take(&mut self, item: Returned) -> Result<(), MuxError> {
        match item {
            Returned::Entries(entries) => self.take_entries(&entries),
            Returned::Packet(number, packet) => self.take_packet(number, packet),
            Returned::Failed(error) => {
                // ffmpeg reads its feed to its end before it exits
                self.close_feed();
                let failure = match &mut self.returning {
                    Returning::Pipe { process, .. } => {
                        process.as_mut().and_then(FedEncode::stream_failed)
                    }
                    Returning::Stream { .. } => None,
                };
                match failure {
                    Some(failure) => Err(MuxError::Encode(failure)),
                    None => Err(MuxError::Failed(format!(
                        "the encode of {} wrote a stream that does not read: {error}",
                        self.label
                    ))),
                }
            }
        }
    }

    /// Makes the entry of each kept track of ffmpeg's `entries`. The
    /// CodecPrivate of an HEVC track takes the colour a carry or a GPU
    /// patch writes into its SPS
    fn take_entries(&mut self, entries: &[TrackEntry]) -> Result<(), MuxError> {
        for at in 0..self.outputs.len() {
            let in_stream = self.outputs[at].in_stream;
            let mut encoded = (entries.iter())
                .find(|entry| entry.number() == Some(in_stream))
                .cloned()
                .ok_or_else(|| self.no_track(in_stream))?;
            if let Some(codec_private) = encoded.codec_private().map(<[u8]>::to_vec) {
                let patched = match (&mut self.patch, self.state.as_ref()) {
                    (Some(patch), _) => patch.encoded_codec_private(&codec_private),
                    (None, Some(state)) => match &mut state.borrow_mut().carry {
                        Some(carry) => carry.encoded_codec_private(&codec_private),
                        None => Ok(None),
                    },
                    (None, None) => Ok(None),
                };
                if let Some(patched) = patched.map_err(carry_failed)? {
                    encoded.set_codec_private(Some(&patched));
                }
            }

            let Some(fed) = &self.fed_entry else {
                return Err(self.no_track(in_stream));
            };
            let output = &mut self.outputs[at];
            let plan = EncodedTrackPlan {
                number: output.number,
                uid: output.uid,
                derived: output.derived,
                edits: &output.edits,
                mappings: &self.mappings,
                shown_aspect: self.shown_aspect,
            };
            let entry = encoded_entry(fed, &encoded, plan)?;
            let is_flac = entry.child(muxkit::id::CODEC_ID) == Some(FLAC_CODEC_ID);
            output.flac = is_flac.then(FlacTotals::default);
            output.entry = Some(entry.clone());
            self.late.push((output.place, entry));
        }

        Ok(())
    }

    /// Takes `packet`, which ffmpeg wrote for its track `number`. A frame
    /// of a carried encode waits in the carry until the metadata of its
    /// source frame is known. A frame of a GPU encode takes the patch
    fn take_packet(&mut self, number: u64, packet: PacketBuf) -> Result<(), MuxError> {
        self.returned_count += 1;
        let Some(output) = self.outputs.iter_mut().find(|o| o.in_stream == number) else {
            return Err(MuxError::Failed(format!(
                "the encode of {} wrote a packet of its track {number}, which the output does \
                 not take",
                self.label
            )));
        };
        if output.entry.is_none() {
            return Err(MuxError::Failed(format!(
                "the encode of {} wrote a packet of its track {number} ahead of the track's entry",
                self.label
            )));
        }
        let given = packet.as_packet();

        // the frame's length counts in the track's statistics. A FLAC block
        // states none. A frame the sync puts before 0 is no frame of the
        // track, and its samples are no part of the totals
        let time = i128::try_from(given.time.as_nanos()).unwrap_or(i128::MAX);
        let held = (output.sync).is_none_or(|sync| synced_nanos(sync, time) >= 0);
        let mut flac_lasts = None;
        if let Some(totals) = output.flac.as_mut().filter(|_| held) {
            for frame in given.frames.iter() {
                flac_lasts = totals.add(frame)?;
            }
        }

        let mut state = self.state.as_ref().map(|state| state.borrow_mut());
        if let Some(carry) = state.as_mut().and_then(|state| state.carry.as_mut()) {
            let frame = given.frames.iter().collect::<Vec<_>>().concat();
            let time = u64::try_from(given.time.as_nanos()).unwrap_or(u64::MAX);
            carry.returned_frame(time, frame, packet);
            return Ok(());
        }
        drop(state);
        // a frame the carry holds has not come back yet, for the tracks that
        // wait on the encode
        self.last_returned = self.last_returned.max(Some(given.time));

        let patched = match (&mut self.patch, given.frames.only()) {
            (Some(patch), Some(frame)) => Some(patch.rewrite(frame).map_err(carry_failed)?),
            _ => None,
        };
        let mut out = PacketBuf::default();
        let mut made = given;
        if let Some(frame) = &patched {
            made.frames = Frames::one(frame);
        }
        if flac_lasts.is_some() {
            made.duration = flac_lasts;
        }
        out.hold(&made);
        self.ready.push_back((number, out));

        Ok(())
    }

    /// Takes each frame the carry has written its metadata into. It goes
    /// out at the time of its source frame
    fn take_carried(&mut self) -> Result<(), MuxError> {
        let Some(state) = &self.state else {
            return Ok(());
        };
        let mut state = state.borrow_mut();
        if let Some(failure) = state.carry_failed.take() {
            return Err(carry_failed(failure));
        }
        let Some(carry) = &mut state.carry else {
            return Ok(());
        };

        let number = self.outputs.first().map_or(1, |output| output.in_stream);
        for carried in carry.take_carried().map_err(carry_failed)? {
            let mut made = carried.block.as_packet();
            made.frames = Frames::one(&carried.frame);
            made.time = Duration::from_nanos(carried.source_time);
            self.last_returned = self.last_returned.max(Some(made.time));
            let mut out = PacketBuf::default();
            out.hold(&made);
            self.ready.push_back((number, out));
        }

        Ok(())
    }

    /// Notes that ffmpeg's stream, or a bake's, has ended. A stream that
    /// ends while its feed is open, or one whose ffmpeg stopped reading its
    /// feed, means that ffmpeg stopped early. A stream without a kept track
    /// fails by ffmpeg's exit, where ffmpeg failed. A FLAC track takes its
    /// totals. A bake's stream may end ahead of its source track
    fn end_stream(&mut self) -> Result<(), MuxError> {
        self.ended = true;
        let fed_on = self.state.as_ref().is_some_and(|state| {
            let state = state.borrow();
            state.feed.is_some() || state.stopped
        });
        let missing = self.outputs.iter().find(|output| output.entry.is_none());
        let missing = missing.map(|output| output.in_stream);
        if fed_on || missing.is_some() {
            self.close_feed();
        }
        if let Returning::Pipe {
            process: Some(process),
            ..
        } = &mut self.returning
        {
            if fed_on {
                return Err(MuxError::Encode(process.stopped_early()));
            }
            if missing.is_some()
                && let Some(failure) = process.stream_failed()
            {
                return Err(MuxError::Encode(failure));
            }
        }
        if let Some(in_stream) = missing {
            return Err(self.no_track(in_stream));
        }

        for output in &mut self.outputs {
            let Some(entry) = &mut output.entry else {
                continue;
            };
            if let (Some(totals), Some(private)) = (&output.flac, entry.codec_private()) {
                let finished = totals.finished_codec_private(private)?;
                entry.set_codec_private(Some(&finished));
                self.late.push((output.place, entry.clone()));
            }
        }

        Ok(())
    }

    /// Closes ffmpeg's stdin, where the feed is still open, without the
    /// frames it may still take
    fn close_feed(&mut self) {
        if let Some(state) = &self.state {
            state.borrow_mut().feed = None;
        }
    }

    fn no_track(&self, in_stream: u64) -> MuxError {
        MuxError::Failed(format!(
            "the encode of {} wrote no track {in_stream}",
            self.label
        ))
    }

    /// The entries to write into the output since the last call, each by
    /// its track's place among the output's tracks
    pub(super) fn take_late_entries(&mut self) -> Vec<(usize, TrackEntry)> {
        std::mem::take(&mut self.late)
    }

    /// The time of the packet `next_packet` gives next. `None` where none
    /// is back yet, and at the stream's end
    pub(super) fn next_time(&self) -> Option<Duration> {
        self.ready
            .front()
            .map(|(_, packet)| packet.as_packet().time)
    }

    /// The number in ffmpeg's stream of the track of the packet
    /// `next_packet` gives next
    pub(super) fn next_track(&self) -> Option<u64> {
        self.ready.front().map(|(number, _)| *number)
    }

    pub(super) fn next_packet(&mut self) -> Option<(u64, Packet<'_>)> {
        let (number, packet) = self.ready.pop_front()?;
        self.given = packet;

        Some((number, self.given.as_packet()))
    }

    /// Whether the stream has ended and every packet of it has gone out. A
    /// bake's stream may end while the carry holds frames
    pub(super) fn is_done(&self) -> bool {
        let carrying = (self.state.as_ref()).is_some_and(|state| {
            let carry = &state.borrow().carry;
            carry.as_ref().is_some_and(|carry| carry.holds_a_frame())
        });

        self.ended && self.ready.is_empty() && !carrying
    }

    /// The time no packet the encode gives later lies before, while none
    /// is back. `None` where the mux does not wait for the encode: before
    /// its feed has a packet, and once it is let go
    pub(super) fn awaited_from(&self) -> Option<Duration> {
        if self.let_go || !self.writes_a_kept_track() {
            return None;
        }

        let first_fed = self
            .state
            .as_ref()
            .and_then(|state| state.borrow().first_fed);
        self.last_returned.or(first_fed)
    }

    /// Lets the encode go where what waits behind it in the read of its fed
    /// track passes `most`, since the fed track's last packet. A packet of
    /// the fed track that comes later makes the mux wait for it again
    pub(super) fn let_go_past(&mut self, most: u64) {
        let waiting = (self.state.as_ref()).map_or(0, |state| state.borrow().waiting_since_fed);
        self.let_go = waiting > most;
    }

    /// Whether the feed of the encode is open. A bake's carry is fed until
    /// the track the bake read ends
    pub(super) fn feeds_on(&self) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        let state = state.borrow();

        match &self.returning {
            Returning::Pipe { .. } => state.feed.is_some(),
            Returning::Stream { .. } => !state.ended,
        }
    }

    /// Waits for ffmpeg to exit. Returns the warnings of the encode: the
    /// leading frames a video encode left out, or the carry's, and those of
    /// ffmpeg's log. A bake's are its carry's and its stream reader's
    pub(super) fn finish(&mut self) -> Result<Vec<String>, MuxError> {
        let taken = |state: &Option<Rc<RefCell<FedState>>>| {
            (state.as_ref()).and_then(|state| state.borrow_mut().carry.take())
        };
        let process = match &mut self.returning {
            Returning::Pipe { process, .. } => process.take(),
            Returning::Stream { file, .. } => {
                let mut warnings = file.take_warnings();
                if let Some(carry) = taken(&self.state) {
                    warnings.extend(carry.finish().map_err(carry_failed)?);
                }

                return Ok(warnings);
            }
        };
        let Some(process) = process else {
            return Ok(Vec::new());
        };
        let carry = taken(&self.state);
        let fed = (self.state.as_ref()).map_or(0, |state| state.borrow().fed);
        let missing = match &carry {
            Some(_) => None,
            None => process.missing_blocks_warning(fed, self.returned_count),
        };
        let mut warnings = process.finish().map_err(MuxError::Encode)?;
        match carry {
            Some(carry) => warnings.extend(carry.finish().map_err(carry_failed)?),
            None => warnings.extend(missing),
        }

        Ok(warnings)
    }
}

/// `failure` of the carry or the patch of an encode's frames
pub(super) fn carry_failed(failure: Failure) -> MuxError {
    match failure {
        Failure::Cancelled => MuxError::Cancelled,
        Failure::Io(error) => error.into(),
        Failure::Stream(reason) => MuxError::Carry(reason),
    }
}

/// ffmpeg's arguments of an encode the mux reads, with its Matroska
/// clusters on the pipe held to a block each (`CLUSTER_TIME_LIMIT`)
pub(super) fn with_short_clusters(args: &[OsString]) -> Vec<OsString> {
    let pipe = args.iter().position(|arg| arg == "pipe:1");
    let muxer = pipe.and_then(|at| at.checked_sub(2));
    let matroska = muxer.filter(|at| args[*at] == "-f" && args[at + 1] == "matroska");
    let Some(at) = matroska else {
        return args.to_vec();
    };

    let mut short = args[..at].to_vec();
    short.extend(["-cluster_time_limit".into(), CLUSTER_TIME_LIMIT.into()]);
    short.extend_from_slice(&args[at..]);

    short
}
