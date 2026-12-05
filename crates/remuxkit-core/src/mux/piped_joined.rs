use std::collections::VecDeque;
use std::io::Read;
use std::time::Duration;

use muxkit::{Chapters, Frames, MatroskaStream, Packet, PacketBuf, SegmentInfo, Tags, Warning};

use super::MuxError;
use super::piped_clock::{ClockJumps, HELD_PAST_A_JUMP, MovedBack};
use super::piped_ffmpeg::Ffmpeg;
use super::piped_steps_back::StepBack;

/// The most bytes the packets held across a jump take ahead of
/// `JoinedStream::hold_at_most`
const MOST_HELD_BYTES: u64 = 1 << 30;

/// A packet that the read holds while a jump's length is not known
#[derive(Debug)]
struct HeldPacket {
    /// Its track's number in ffmpeg's stream
    number: u64,
    packet: PacketBuf,
    /// Its time in ffmpeg's stream
    time: Duration,
    moved_back: MovedBack,
}

/// ffmpeg's stream of a file, with each jump of the file's clock closed
/// (`ClockJumps`). Each time it gives is moved back by the jumps before it.
///
/// The stream's next packet is placed before it is looked at
/// (`place_next`). Where it is the first packet after a jump, the read
/// holds what follows the jump, in the stream's order, until the jump's
/// length is known. That is once each track of sound or picture has a
/// packet after the jump (`ClockJumps::every_track_past_the_open_jump`),
/// or once the stream lies `HELD_PAST_A_JUMP` past the jump's first packet,
/// or once the packets held take more than the mux's bound of bytes, or at
/// the stream's end
pub(super) struct JoinedStream<R: Read> {
    stream: MatroskaStream<R>,
    jumps: ClockJumps,
    held: VecDeque<HeldPacket>,
    /// The bytes of the packets of `held`
    held_bytes: u64,
    most_held: u64,
    /// The packet held that was given last. The output takes its bytes
    /// before the next call that changes the read
    given: Option<PacketBuf>,
    /// How far the stream's next packet is moved back, once it is placed
    head: Option<Duration>,
    /// The latest time of a packet read of the stream, as ffmpeg's stream
    /// has it
    latest_read: Option<Duration>,
}

impl<R: Read> JoinedStream<R> {
    pub(super) fn new(stream: MatroskaStream<R>, jumps: ClockJumps) -> JoinedStream<R> {
        JoinedStream {
            stream,
            jumps,
            held: VecDeque::new(),
            held_bytes: 0,
            most_held: MOST_HELD_BYTES,
            given: None,
            head: None,
            latest_read: None,
        }
    }

    /// Holds the packets after a jump to `most_held_bytes` at the most.
    /// Past it the jump's length is taken of the tracks that have a packet
    /// after the jump
    pub(super) fn hold_at_most(&mut self, most_held_bytes: u64) {
        self.most_held = most_held_bytes;
    }

    pub(super) fn info(&self) -> &SegmentInfo {
        self.stream.info()
    }

    pub(super) fn chapters(&self) -> Option<&Chapters> {
        self.stream.chapters()
    }

    pub(super) fn tags(&self) -> Option<&Tags> {
        self.stream.tags()
    }

    /// What the stream's read met and went on from
    pub(super) fn take_warnings(&mut self) -> Vec<Warning> {
        self.stream.take_warnings()
    }

    /// A warning for each jump that was closed. `labels` names the pipe's
    /// tracks as the job's messages name them. `steps_back` are the steps
    /// back of the file's clock written ahead on ffmpeg's stdin
    pub(super) fn take_jump_warnings(
        &mut self,
        labels: &[String],
        steps_back: &[StepBack],
    ) -> Vec<String> {
        self.jumps.take_warnings(labels, steps_back)
    }

    /// The latest time of a packet read of the stream, as ffmpeg's stream
    /// has it, without the jumps closed
    pub(super) fn latest_read(&self) -> Option<Duration> {
        self.latest_read
    }

    /// Places the stream's next packet: how far it is moved back. Where it
    /// is the first packet after a jump, reads on and holds what follows,
    /// until the jump's length is known. The packets held go out first.
    /// `labels` names the pipe's tracks. A failure of the stream stops
    /// `ffmpeg`
    pub(super) fn place_next(
        &mut self,
        ffmpeg: &mut Ffmpeg,
        labels: &[String],
    ) -> Result<(), MuxError> {
        loop {
            let open = self.jumps.open_jump_at();
            match (self.held.is_empty(), open) {
                (false, None) => return Ok(()),
                (true, None) if self.head.is_some() => return Ok(()),
                _ => {}
            }

            let time = match self.stream.next_time() {
                Ok(time) => time,
                Err(error) => return Err(ffmpeg.stopped(error)),
            };
            let Some(time) = time else {
                self.jumps.close_open_jump();
                return Ok(());
            };
            if let Some(at) = open
                && (time > at + HELD_PAST_A_JUMP || self.held_bytes > self.most_held)
            {
                self.jumps.close_open_jump();
                continue;
            }

            let number = match self.stream.next_track() {
                Ok(number) => number.unwrap_or(0),
                Err(error) => return Err(ffmpeg.stopped(error)),
            };
            let place = usize::try_from(number).unwrap_or(0).wrapping_sub(1);
            let label = labels.get(place).map_or("", String::as_str);
            let moved_back = self.jumps.place_packet(place, time, label)?;
            self.latest_read = Some(self.latest_read.map_or(time, |latest| latest.max(time)));
            if self.held.is_empty() && self.jumps.open_jump_at().is_none() {
                self.head = Some(self.jumps.moved_back(moved_back));
                return Ok(());
            }

            match self.stream.next_packet() {
                Ok(Some((number, packet))) => {
                    let held = packet.to_buf();
                    self.held_bytes += held.len() as u64;
                    self.held.push_back(HeldPacket {
                        number,
                        packet: held,
                        time,
                        moved_back,
                    });
                }
                Ok(None) => {}
                Err(error) => return Err(ffmpeg.stopped(error)),
            }

            if self.jumps.every_track_past_the_open_jump() {
                self.jumps.close_open_jump();
            }
        }
    }

    /// How far the stream's next packet is moved back. A packet that was
    /// not placed is moved back as its track is now
    fn head_moved_back(&mut self) -> Result<Duration, muxkit::Error> {
        if let Some(head) = self.head {
            return Ok(head);
        }

        let number = self.stream.next_track()?.unwrap_or(0);
        let place = usize::try_from(number).unwrap_or(0).wrapping_sub(1);

        Ok(self.jumps.moved_back(self.jumps.moved_back_now(place)))
    }

    /// The time of the packet `next_packet` gives next, with the jumps
    /// before it closed. `None` at the end
    pub(super) fn next_time(&mut self) -> Result<Option<Duration>, muxkit::Error> {
        if let Some(held) = self.held.front() {
            let moved_back = self.jumps.moved_back(held.moved_back);
            return Ok(Some(held.time.saturating_sub(moved_back)));
        }

        let Some(time) = self.stream.next_time()? else {
            return Ok(None);
        };

        Ok(Some(time.saturating_sub(self.head_moved_back()?)))
    }

    /// The TrackNumber of the packet `next_packet` gives next. `None` at the
    /// end
    pub(super) fn next_track(&mut self) -> Result<Option<u64>, muxkit::Error> {
        if let Some(held) = self.held.front() {
            return Ok(Some(held.number));
        }

        self.stream.next_track()
    }

    /// The frames of the packet `next_packet` gives next. The packet stays
    /// to be given. `None` at the end
    pub(super) fn next_frames(&mut self) -> Result<Option<Frames<'_>>, muxkit::Error> {
        if let Some(held) = self.held.front() {
            return Ok(Some(held.packet.as_packet().frames));
        }

        self.stream.next_frames()
    }

    /// The next packet in the stream's order, with its TrackNumber, at its
    /// time with the jumps before it closed. `None` at the end
    pub(super) fn next_packet(&mut self) -> Result<Option<(u64, Packet<'_>)>, muxkit::Error> {
        if let Some(held) = self.held.pop_front() {
            let moved_back = self.jumps.moved_back(held.moved_back);
            self.held_bytes -= held.packet.len() as u64;
            let given = self.given.insert(held.packet);
            let mut packet = given.as_packet();
            packet.time = held.time.saturating_sub(moved_back);

            return Ok(Some((held.number, packet)));
        }

        let moved_back = self.head_moved_back()?;
        self.head = None;
        let next = self.stream.next_packet()?;

        Ok(next.map(|(number, mut packet)| {
            packet.time = packet.time.saturating_sub(moved_back);
            (number, packet)
        }))
    }
}
