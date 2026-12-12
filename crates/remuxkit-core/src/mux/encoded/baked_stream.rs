use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use muxkit::{PacketBuf, TrackEntry};

use super::super::baked::of_baked_stream;
use super::super::encoded_entry::with_static_hdr10;
use super::super::feed::{FedState, begun_carry};
use super::super::one_track::OneTrackFile;
use super::super::{BakedStream, Baking, Mux, MuxError};
use super::{EncodedRead, Returning, outputs_of};
use crate::dovi::GpuStreamPatchInTheMux;
use crate::spec::VideoCodec;

impl<'w> EncodedRead<'w> {
    /// The read of `file`, the stream of `baking`, which is the source at
    /// `source` among the sources of `job`. The track the bake read is read
    /// by the reader at `fed_reader`, where a carry takes its metadata.
    /// Nothing is carried until `begin_bake`
    pub(in crate::mux) fn of_bake(
        job: &Mux,
        source: usize,
        baking: &Baking,
        file: Box<dyn OneTrackFile + 'w>,
        fed_reader: Option<usize>,
    ) -> Self {
        let mappings = (baking.carry.as_ref()).map_or_else(Vec::new, |c| c.mappings.clone());
        let codec = match baking.stream {
            BakedStream::Hevc(_) => VideoCodec::Hevc,
            BakedStream::Av1(_) => VideoCodec::Av1,
        };

        EncodedRead {
            label: baking.label.clone(),
            fed_reader,
            returning: Returning::Stream {
                file,
                moved: Duration::ZERO,
                ahead: None,
            },
            state: None,
            fed_entry: None,
            outputs: outputs_of(job, source, &[]),
            mappings,
            shown_aspect: baking.shown_aspect,
            recorded_zones: 0,
            patch: (baking.gpu_stream_patch).map(|patch| GpuStreamPatchInTheMux::new(patch, codec)),
            ready: VecDeque::new(),
            given: PacketBuf::default(),
            late: Vec::new(),
            last_returned: None,
            returned_count: 0,
            ended: false,
            let_go: false,
        }
    }

    /// Begins the read of a bake's stream. `fed` is the entry of the track
    /// the bake read. The carry of `baking` learns how its source frames are
    /// split. The entry of the baked track is made as an encode's is, with
    /// the bake's static HDR10 values written in (`with_static_hdr10`). It
    /// goes into the head (`entry_ahead_of_the_head`)
    pub(in crate::mux) fn begin_bake(
        &mut self,
        baking: &Baking,
        fed: TrackEntry,
    ) -> Result<(), MuxError> {
        let Returning::Stream { file, .. } = &self.returning else {
            return Ok(());
        };
        let stream_entry = file.entry().clone();
        if let Some(carry) = &baking.carry {
            let carry = begun_carry(carry, &fed)?;
            let state = FedState::without_ffmpeg(Some(carry));
            self.state = Some(Rc::new(RefCell::new(state)));
        }

        self.fed_entry = Some(fed);
        self.take_entries(std::slice::from_ref(&stream_entry))?;
        for (place, entry) in std::mem::take(&mut self.late) {
            let entry = with_static_hdr10(&entry, baking.static_hdr10)?;
            if let Some(output) = self.outputs.iter_mut().find(|output| output.place == place) {
                output.entry = Some(entry);
            }
        }

        Ok(())
    }

    /// The entry of the output's track at `place`, where it is known ahead
    /// of the head: a bake's. `None` for an encode's, whose entry comes with
    /// ffmpeg's
    pub(in crate::mux) fn entry_ahead_of_the_head(&self, place: usize) -> Option<&TrackEntry> {
        let output = self.outputs.iter().find(|output| output.place == place);

        output.and_then(|output| output.entry.as_ref())
    }

    /// Moves the times of a bake's stream later by `moved`: the move of the
    /// file the bake read, which its reader gives its tracks
    pub(in crate::mux) fn move_stream(&mut self, moved: Duration) {
        if let Returning::Stream { moved: stream, .. } = &mut self.returning {
            *stream = moved;
        }
    }

    /// What the reader of the track a bake read feeds its carry. `None`
    /// without a carry
    pub(in crate::mux) fn carried_state(&self) -> Option<Rc<RefCell<FedState>>> {
        self.state.clone()
    }

    /// Reads the next packet of a bake's stream while no packet is ready,
    /// and gives it on: to the carry once its source frame has come, and
    /// without a carry at once. Returns whether the read can go on. The
    /// stream's end ends the read
    pub(super) fn read_stream(&mut self) -> Result<bool, MuxError> {
        let Returning::Stream { file, moved, ahead } = &mut self.returning else {
            return Ok(false);
        };
        if ahead.is_none() {
            if !self.ready.is_empty() {
                return Ok(false);
            }

            let read = file.next_packet();
            let Some(packet) = read.map_err(|error| of_baked_stream(&self.label, error))? else {
                self.end_stream()?;
                return Ok(false);
            };
            let mut moved_packet = packet;
            moved_packet.time = packet.time.saturating_add(*moved);
            let mut held = PacketBuf::default();
            held.hold(&moved_packet);
            *ahead = Some(held);
        }

        // a frame the carry is given ahead of its source frame finds none
        let time = (ahead.as_ref()).map_or(Duration::ZERO, |packet| packet.as_packet().time);
        let time = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        let waits = (self.state.as_ref()).is_some_and(|state| {
            let carry = &state.borrow().carry;
            carry
                .as_ref()
                .is_some_and(|carry| !carry.has_source_frame_at(time))
        });
        let Some(packet) = ahead.take_if(|_| !waits) else {
            return Ok(false);
        };

        let number = self.outputs.first().map_or(0, |output| output.in_stream);
        self.take_packet(number, packet)?;
        self.take_carried()?;

        Ok(self.ready.is_empty())
    }
}
