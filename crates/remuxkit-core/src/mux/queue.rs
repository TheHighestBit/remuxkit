use std::collections::VecDeque;
use std::time::Duration;

use muxkit::{Packet, PacketBuf};

use super::sync::synced_nanos;
use crate::spec::TrackSync;

/// The most bytes of room the spare buffers of one reader's lanes keep.
/// Those of the packets that wait in its conversion stage keep as much
/// again. The lanes take a buffer for each packet they come to hold and give one
/// back for each that goes out, so a few of a size are all that wait
/// between two uses. A UHD film's frames are megabytes, and with a quarter
/// of this room too few of them found a spare buffer: a mux that held two
/// seconds of such a film took a tenth more processor time [measured]
const MOST_SPARE_BYTES: u64 = 32 << 20;

/// Buffers of packets that went out, for the next packets to wait in.
///
/// A buffer goes to a packet that fills at least half of its room, so the
/// packets that wait take about the memory of what they hold. A buffer
/// that once held a video frame and then held an audio frame would keep
/// the video frame's room for it, and a track of many small packets would
/// come to take as many times the largest frame of its file
#[derive(Default)]
pub(super) struct Spare {
    /// The buffers whose room is 2^n bytes or more and less than 2^(n+1),
    /// at `n`
    by_room: Vec<Vec<PacketBuf>>,
    /// The room of all of them
    bytes: u64,
}

impl Spare {
    /// A buffer with room for the `bytes` bytes of a packet. `None` where
    /// no buffer of that room waits
    pub(super) fn take(&mut self, bytes: usize) -> Option<PacketBuf> {
        let room = bytes.checked_next_power_of_two()?;
        let buffer = self.by_room.get_mut(room.ilog2() as usize)?.pop()?;
        self.bytes -= buffer.room() as u64;

        Some(buffer)
    }

    /// Keeps `buffer` for a packet to come, while the spare buffers have
    /// room for less than their bound
    pub(super) fn keep(&mut self, buffer: PacketBuf) {
        let room = buffer.room();
        if room == 0 || self.bytes + room as u64 > MOST_SPARE_BYTES {
            return;
        }

        let of_room = room.ilog2() as usize;
        if self.by_room.len() <= of_room {
            self.by_room.resize_with(of_room + 1, Vec::new);
        }
        self.by_room[of_room].push(buffer);
        self.bytes += room as u64;
    }
}

/// A packet that is read and waits for its turn in the output
pub(super) struct Held {
    /// The track it is of, by its place among the output's tracks
    pub(super) track: usize,
    /// When the output has it, in nanoseconds
    time: i128,
    pub(super) packet: PacketBuf,
}

/// The tracks of one reader that share a sync, and their packets that are
/// read and not yet written, in the order the file has them
struct Lane {
    sync: Option<TrackSync>,
    queue: VecDeque<Held>,
}

/// What the output takes next of a reader
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    /// The reader's next packet, straight from the reader
    Read { time: i128 },
    /// The packet a lane has held the longest
    Queued { lane: usize, time: i128 },
    /// Nothing yet. A lane that holds nothing may still give a packet
    /// ahead of every packet that is known, no earlier than `bound`. The
    /// reader's next packet goes into its lane, and the read goes on
    Hold { bound: i128 },
    /// Nothing yet. The reader is an encode, and none of its packets is
    /// back from ffmpeg. Its next packet comes no earlier than `bound`
    Await { bound: i128 },
}

impl Turn {
    /// When the turn comes, among the turns of the other readers
    pub(super) fn time(&self) -> i128 {
        match self {
            Turn::Read { time } | Turn::Queued { time, .. } => *time,
            Turn::Hold { bound } | Turn::Await { bound } => *bound,
        }
    }
}

/// The order the output gets one reader's packets in, where the reader's
/// tracks are shifted against each other.
///
/// A file is read once, in its own order, and a shifted track's packets no
/// longer belong where the file has them among the others. So each sync
/// has a lane, and a packet waits in its lane until no lane can give an
/// earlier one. mkvmerge queues its packets by track for the same
/// (`src/merge/output_control.cpp:2169-2212`).
///
/// A lane that holds nothing gives no packet earlier than where its sync
/// puts the time the read has come to: a file has its packets in about the
/// order of their times. So a track that is moved later holds nothing
/// back. Its own packets wait, and they are few bytes for as long as the
/// shift. A track that is moved earlier holds the others back, for as long
/// as its shift, which is that much of the file read ahead
pub(super) struct Lanes {
    lanes: Vec<Lane>,
    /// The most bytes of packets the lanes hold between them. Their
    /// buffers have room for up to twice as much
    most_held_bytes: u64,
    held_bytes: u64,
    spare: Spare,
}

impl Lanes {
    /// Lanes that hold `most_held_bytes` of packets between them at the
    /// most
    pub(super) fn new(most_held_bytes: u64) -> Lanes {
        Lanes {
            lanes: Vec::new(),
            most_held_bytes,
            held_bytes: 0,
            spare: Spare::default(),
        }
    }

    /// The lane of the tracks that have `sync`, which is made where there
    /// is none yet
    pub(super) fn lane_of(&mut self, sync: Option<TrackSync>) -> usize {
        if let Some(lane) = self.lanes.iter().position(|lane| lane.sync == sync) {
            return lane;
        }
        self.lanes.push(Lane {
            sync,
            queue: VecDeque::new(),
        });

        self.lanes.len() - 1
    }

    /// The earliest time at which the output has what a track of any lane
    /// has at `time`. Without a lane it is `time`
    pub(super) fn earliest_in_a_lane(&self, time: Duration) -> i128 {
        let in_each = (0..self.lanes.len()).map(|lane| self.time_in(lane, time));
        let nanos = i128::try_from(time.as_nanos()).unwrap_or(i128::MAX);

        in_each.min().unwrap_or(nanos)
    }

    /// When the output has what a lane's track has at `time`
    pub(super) fn time_in(&self, lane: usize, time: Duration) -> i128 {
        let nanos = i128::try_from(time.as_nanos()).unwrap_or(i128::MAX);
        match self.lanes.get(lane).and_then(|lane| lane.sync) {
            Some(sync) => synced_nanos(sync, nanos),
            None => nanos,
        }
    }

    /// What the output takes next. `next` is the reader's next packet: its
    /// lane, and its time in its file. `None` once the reader has ended
    /// and no lane holds a packet
    pub(super) fn turn(&self, next: Option<(usize, Duration)>) -> Option<Turn> {
        let heads = self.lanes.iter().enumerate();
        let queued = heads.filter_map(|(lane, of)| Some((of.queue.front()?.time, lane)));
        let queued = queued.min().map(|(time, lane)| Turn::Queued { lane, time });
        // the reader's next packet is the next of its lane where the lane
        // holds nothing ahead of it
        let read = next.filter(|(lane, _)| self.holds_nothing(*lane));
        let read = read.map(|(lane, time)| Turn::Read {
            time: self.time_in(lane, time),
        });
        // of two packets at one time, the one read first goes first
        let known = match (queued, read) {
            (Some(queued), Some(read)) if read.time() < queued.time() => Some(read),
            (Some(queued), _) => Some(queued),
            (None, read) => read,
        };

        // what a lane that holds nothing may still give: nothing ahead of
        // the time the read has come to, as its sync moves that time
        let bound = next.and_then(|(of_next, time)| {
            let others = (0..self.lanes.len()).filter(|lane| *lane != of_next);
            let waited_for = others.filter(|lane| self.holds_nothing(*lane));
            waited_for.map(|lane| self.time_in(lane, time)).min()
        });

        match (known, bound) {
            (Some(known), Some(bound)) if bound < known.time() => Some(Turn::Hold { bound }),
            (None, Some(bound)) => Some(Turn::Hold { bound }),
            (known, _) => known,
        }
    }

    fn holds_nothing(&self, lane: usize) -> bool {
        self.lanes
            .get(lane)
            .is_none_or(|lane| lane.queue.is_empty())
    }

    /// Holds `packet` of the output's track `track` at the end of `lane`.
    /// Fails once the lanes hold more than their bound
    pub(super) fn hold(
        &mut self,
        lane: usize,
        track: usize,
        packet: &Packet<'_>,
    ) -> Result<(), String> {
        let time = i128::try_from(packet.time.as_nanos()).unwrap_or(i128::MAX);
        let frames = packet.frames.iter().map(<[u8]>::len);
        let additions = packet.additions.iter().map(|(_, data)| data.len());
        let bytes = frames.chain(additions).sum();
        let mut held = self.spare.take(bytes).unwrap_or_default();
        held.hold(packet);
        self.held_bytes += held.len() as u64;
        if let Some(lane) = self.lanes.get_mut(lane) {
            lane.queue.push_back(Held {
                track,
                time,
                packet: held,
            });
        }

        // the packet that comes last past the bound is of whichever track
        // the read came to, so the failure names the file and no track
        let most = self.most_held_bytes >> 20;
        match self.held_bytes > self.most_held_bytes {
            true => Err(format!(
                "more than {most} MiB of the source wait for its shifted tracks"
            )),
            false => Ok(()),
        }
    }

    /// Counts `bytes` of the reader's packets that wait outside the lanes,
    /// for the frames of a conversion. They count against the lanes' bound.
    /// `false` once the lanes and those packets hold more than the bound
    pub(super) fn hold_outside(&mut self, bytes: u64) -> bool {
        self.held_bytes += bytes;

        self.held_bytes <= self.most_held_bytes
    }

    /// Counts `bytes` of the packets that waited outside the lanes as gone
    pub(super) fn release_outside(&mut self, bytes: u64) {
        self.held_bytes = self.held_bytes.saturating_sub(bytes);
    }

    /// The most bytes of packets the lanes and the packets outside them hold
    /// between them
    pub(super) fn most_held_bytes(&self) -> u64 {
        self.most_held_bytes
    }

    /// The packet `lane` has held the longest
    pub(super) fn take(&mut self, lane: usize) -> Option<Held> {
        let held = self.lanes.get_mut(lane)?.queue.pop_front()?;
        self.held_bytes = self.held_bytes.saturating_sub(held.packet.len() as u64);

        Some(held)
    }

    /// Takes back the buffer of a packet that went out
    pub(super) fn give_back(&mut self, packet: PacketBuf) {
        self.spare.keep(packet);
    }

    /// The bytes the buffers of the lanes have room for, those in use and
    /// those that are spare
    #[cfg(test)]
    fn room(&self) -> u64 {
        let queued = self.lanes.iter().flat_map(|lane| lane.queue.iter());
        let in_use: u64 = queued.map(|held| held.packet.room() as u64).sum();

        in_use + self.spare.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn shifted(shift_ms: i64) -> Option<TrackSync> {
        Some(TrackSync {
            shift_ms,
            stretch: None,
        })
    }

    const MILLI: i128 = 1_000_000;

    /// A bound no test here comes near
    const MOST_HELD_BYTES: u64 = 1 << 30;

    /// A reader whose tracks share one sync has one lane, and every packet
    /// goes out as it is read
    #[test]
    fn one_lane_gives_each_packet_as_it_is_read() {
        let mut lanes = Lanes::new(MOST_HELD_BYTES);
        let lane = lanes.lane_of(None);
        assert_eq!(lanes.lane_of(None), lane);

        let next = Some((lane, ms(40)));
        assert_eq!(lanes.turn(next), Some(Turn::Read { time: 40 * MILLI }));
        assert_eq!(lanes.turn(None), None);
    }

    /// A track that is moved later holds nothing back: the others go out
    /// as they are read. Its own packet waits until the read has come to
    /// its new time
    #[test]
    fn a_track_moved_later_waits_and_holds_nothing_back() {
        let mut lanes = Lanes::new(MOST_HELD_BYTES);
        let (plain, later) = (lanes.lane_of(None), lanes.lane_of(shifted(100)));

        // a packet of the others, with nothing held
        assert_eq!(
            lanes.turn(Some((plain, ms(40)))),
            Some(Turn::Read { time: 40 * MILLI })
        );
        // the moved track's packet at 50 ms belongs at 150 ms. The others
        // may still give packets from 50 ms on
        let line = (later, ms(50));
        assert_eq!(
            lanes.turn(Some(line)),
            Some(Turn::Hold { bound: 50 * MILLI })
        );
        let moved = Packet::new(ms(150), b"a line");
        lanes.hold(later, 2, &moved).unwrap();

        assert_eq!(
            lanes.turn(Some((plain, ms(120)))),
            Some(Turn::Read { time: 120 * MILLI })
        );
        let queued = Turn::Queued {
            lane: later,
            time: 150 * MILLI,
        };
        assert_eq!(lanes.turn(Some((plain, ms(160)))), Some(queued));
        let held = lanes.take(later).unwrap();
        assert_eq!((held.track, held.packet.as_packet().time), (2, ms(150)));
        lanes.give_back(held.packet);
        assert_eq!(
            lanes.turn(Some((plain, ms(160)))),
            Some(Turn::Read { time: 160 * MILLI })
        );
    }

    /// A track that is moved earlier holds the others back, until the read
    /// has come as far past them as the track is moved: only then can no
    /// packet of it belong ahead of them
    #[test]
    fn a_track_moved_earlier_holds_the_others_back_by_its_shift() {
        let mut lanes = Lanes::new(MOST_HELD_BYTES);
        let (plain, earlier) = (lanes.lane_of(None), lanes.lane_of(shifted(-100)));

        // the moved track may still give a packet at 0 - 100 ms
        let frame = (plain, ms(0));
        assert_eq!(
            lanes.turn(Some(frame)),
            Some(Turn::Hold {
                bound: -100 * MILLI
            })
        );
        let held = lanes.hold(plain, 0, &Packet::new(ms(0), b"a frame"));
        held.unwrap();
        lanes.hold(plain, 0, &Packet::new(ms(40), b"more")).unwrap();

        // the moved track's packet at 100 ms belongs at 0, with the frame
        // held first
        let queued = |time: i128| Turn::Queued { lane: plain, time };
        assert_eq!(lanes.turn(Some((earlier, ms(100)))), Some(queued(0)));
        lanes.take(plain).unwrap();
        assert_eq!(
            lanes.turn(Some((earlier, ms(100)))),
            Some(Turn::Read { time: 0 })
        );
        // the read has come to 132 ms, so nothing of the moved track comes
        // ahead of 32 ms. The frame at 40 ms waits on
        assert_eq!(
            lanes.turn(Some((earlier, ms(132)))),
            Some(Turn::Read { time: 32 * MILLI })
        );

        // at the reader's end what is held goes out
        assert_eq!(lanes.turn(None), Some(queued(40 * MILLI)));
        lanes.take(plain).unwrap();
        assert_eq!(lanes.turn(None), None);
    }

    /// The lanes hold their bound at the most, and say so past it. What
    /// went out counts no longer
    #[test]
    fn the_lanes_hold_no_more_than_their_bound() {
        let mut lanes = Lanes::new(4 << 20);
        let plain = lanes.lane_of(None);
        let frame = vec![0u8; 1 << 20];
        for millis in 0..4 {
            let held = lanes.hold(plain, 0, &Packet::new(ms(millis), &frame));
            assert_eq!(held, Ok(()));
        }
        let buffer = lanes.take(plain).unwrap().packet;
        lanes.give_back(buffer);
        let again = lanes.hold(plain, 0, &Packet::new(ms(4), &frame));
        assert_eq!(again, Ok(()));

        let past = lanes.hold(plain, 0, &Packet::new(ms(5), b"one more"));
        assert!(
            past.unwrap_err()
                .starts_with("more than 4 MiB of the source")
        );
    }

    /// The lanes take about the memory of what they hold, whatever the
    /// sizes of the packets that went through their buffers. A film's
    /// video frames are hundreds of kilobytes and a keyframe is more, and
    /// its audio packets are dozens of bytes and many: no buffer that held
    /// a frame may hold an audio packet after it and keep the frame's room
    #[test]
    fn the_lanes_buffers_take_about_the_memory_of_what_they_hold() {
        let mut lanes = Lanes::new(MOST_HELD_BYTES);
        let plain = lanes.lane_of(None);
        let keyframe = vec![1u8; 1_500_000];
        let frame = vec![2u8; 300_000];
        let audio = [3u8; 60];

        // two seconds of the film wait at any time: each packet that comes
        // sends out the one that came two seconds before it
        let mut most_room_over_held = 0.0f64;
        let mut held = 0u64;
        for millis in (0..120_000u64).step_by(5) {
            let mut coming = vec![(1, &audio[..])];
            match millis {
                at if at % 1000 == 0 => coming.push((0, &keyframe[..])),
                at if at % 40 == 0 => coming.push((0, &frame[..])),
                _ => {}
            }
            for (track, data) in coming {
                lanes
                    .hold(plain, track, &Packet::new(ms(millis), data))
                    .unwrap();
                held += data.len() as u64;
            }
            while let Some(Turn::Queued { time, .. }) = lanes.turn(None) {
                if time + 2000 * MILLI > i128::from(millis) * MILLI {
                    break;
                }

                let out = lanes.take(plain).unwrap();
                held -= out.packet.len() as u64;
                lanes.give_back(out.packet);
            }
            assert_eq!(lanes.held_bytes, held);
            if millis >= 2000 {
                let over = lanes.room() as f64 / held as f64;
                most_room_over_held = most_room_over_held.max(over);
            }
        }

        // a buffer's room is the next power of two over its packet, and the
        // spare ones are a few
        assert!(
            most_room_over_held < 2.5,
            "the buffers have room for {most_room_over_held} times what they hold"
        );
        assert!(lanes.spare.bytes <= MOST_SPARE_BYTES);
    }

    /// A buffer that comes back holds the next packet of about its size,
    /// and no new one is made for it
    #[test]
    fn a_buffer_that_went_out_holds_the_next_packet_of_its_size() {
        let mut lanes = Lanes::new(MOST_HELD_BYTES);
        let plain = lanes.lane_of(None);
        let frame = vec![0u8; 300_000];
        lanes.hold(plain, 0, &Packet::new(ms(0), &frame)).unwrap();
        let first = lanes.take(plain).unwrap().packet;
        let room = first.room();
        lanes.give_back(first);
        assert_eq!(lanes.room(), room as u64);

        lanes
            .hold(plain, 0, &Packet::new(ms(40), &frame[..280_000]))
            .unwrap();
        assert_eq!(
            lanes.room(),
            room as u64,
            "the spare buffer holds the packet"
        );
        // a packet of another size leaves it be
        let again = lanes.take(plain).unwrap().packet;
        lanes.give_back(again);
        lanes
            .hold(plain, 1, &Packet::new(ms(40), b"audio"))
            .unwrap();
        assert!(lanes.room() > room as u64);
        assert!(lanes.room() < room as u64 + 64);
    }
}
