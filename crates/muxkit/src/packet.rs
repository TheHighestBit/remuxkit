use std::ops::Range;
use std::time::Duration;

use super::Frame;

/// What a track holds at one time: one frame, or the frames of a lace,
/// with what goes with them. A reader gives packets and a writer writes
/// them.
///
/// In a Matroska file a packet is one SimpleBlock, or one BlockGroup with
/// its Block and its other children. A packet is no Block element: its
/// time counts from the Segment's start in nanoseconds, not from a cluster
/// in ticks, and a source that is no Matroska file gives packets too
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Packet<'a> {
    /// From the Segment's start
    pub time: Duration,
    /// How long the packet lasts
    pub duration: Option<Duration>,
    /// Whether the duration is written whatever the track's
    /// DefaultDuration. The Matroska reader sets it for a packet whose
    /// BlockGroup has a BlockDuration
    pub keep_duration: bool,
    pub keyframe: bool,
    pub discardable: bool,
    pub invisible: bool,
    pub frames: Frames<'a>,
    pub additions: Additions<'a>,
    /// Nanoseconds cut from the packet's end. Negative cuts from its start
    pub discard_padding: Option<i64>,
    pub codec_state: Option<&'a [u8]>,
    /// Each ReferenceBlock, in nanoseconds from this packet's time
    pub references: &'a [i64],
    /// The children of a BlockGroup that no other field holds, as the
    /// source stores them. A reader leaves CRC-32 and Void out
    pub unnamed_children: &'a [u8],
}

impl<'a> Packet<'a> {
    /// A packet of one frame, with no duration and every flag off
    pub fn new(time: Duration, frame: Frame<'a>) -> Packet<'a> {
        Packet {
            time,
            duration: None,
            keep_duration: false,
            keyframe: false,
            discardable: false,
            invisible: false,
            frames: Frames::one(frame),
            additions: Additions::none(),
            discard_padding: None,
            codec_state: None,
            references: &[],
            unnamed_children: &[],
        }
    }

    /// The packet with everything it borrows held on its own
    pub fn to_buf(&self) -> PacketBuf {
        let mut held = PacketBuf::default();
        held.data.reserve_exact(self.data_bytes());
        held.hold(self);

        held
    }

    /// The bytes of the packet's frames and BlockAdditionals
    fn data_bytes(&self) -> usize {
        let frames = self.frames.iter().map(<[u8]>::len);
        let additions = self
            .additions
            .iter()
            .map(|(_, additional)| additional.len());

        frames.chain(additions).sum()
    }
}

/// A `Packet` held on its own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PacketBuf {
    time: Duration,
    duration: Option<Duration>,
    keep_duration: bool,
    keyframe: bool,
    discardable: bool,
    invisible: bool,
    /// Whether the frames are those of a lace
    laced: bool,
    /// The frames, one after another, then each BlockAdditional
    data: Vec<u8>,
    /// Where each frame lies in `data`
    frame_ranges: Vec<Range<usize>>,
    /// Each BlockAddID, and where its BlockAdditional lies in `data`
    addition_ranges: Vec<(u64, Range<usize>)>,
    discard_padding: Option<i64>,
    codec_state: Option<Vec<u8>>,
    references: Vec<i64>,
    unnamed_children: Vec<u8>,
}

impl PacketBuf {
    /// Makes the buffer hold `packet` in place of what it held, in the
    /// room it has. A queue of packets that takes its buffers back then
    /// allocates only while its packets grow.
    ///
    /// Room that is too small grows to a power of two. So buffers that
    /// grew for packets of about one size have the same room, and each
    /// holds the others' packets without growing again
    pub fn hold(&mut self, packet: &Packet<'_>) {
        self.time = packet.time;
        self.duration = packet.duration;
        self.keep_duration = packet.keep_duration;
        self.keyframe = packet.keyframe;
        self.discardable = packet.discardable;
        self.invisible = packet.invisible;
        self.laced = packet.frames.is_laced();
        self.discard_padding = packet.discard_padding;

        self.data.clear();
        let bytes = packet.data_bytes();
        if self.data.capacity() < bytes {
            let room = bytes.checked_next_power_of_two().unwrap_or(bytes);
            self.data.reserve_exact(room);
        }
        self.frame_ranges.clear();
        for frame in packet.frames.iter() {
            let start = self.data.len();
            self.data.extend_from_slice(frame);
            self.frame_ranges.push(start..self.data.len());
        }
        self.addition_ranges.clear();
        for (id, additional) in packet.additions.iter() {
            let start = self.data.len();
            self.data.extend_from_slice(additional);
            self.addition_ranges.push((id, start..self.data.len()));
        }

        match (&mut self.codec_state, packet.codec_state) {
            (Some(held), Some(state)) => {
                held.clear();
                held.extend_from_slice(state);
            }
            (held, state) => *held = state.map(<[u8]>::to_vec),
        }
        self.references.clear();
        self.references.extend_from_slice(packet.references);
        self.unnamed_children.clear();
        self.unnamed_children
            .extend_from_slice(packet.unnamed_children);
    }

    /// The bytes of the packet's frames and BlockAdditionals
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// The bytes of frames and BlockAdditionals the buffer has room for.
    /// It is what the buffer takes of memory, but for a few dozen bytes
    pub fn room(&self) -> usize {
        self.data.capacity()
    }

    /// Whether the packet holds no byte of a frame or a BlockAdditional
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_packet(&self) -> Packet<'_> {
        let frames = match (self.laced, &self.frame_ranges[..]) {
            (false, [only]) => Frames::one(&self.data[only.clone()]),
            _ => Frames::laced(&self.data, &self.frame_ranges),
        };

        Packet {
            time: self.time,
            duration: self.duration,
            keep_duration: self.keep_duration,
            keyframe: self.keyframe,
            discardable: self.discardable,
            invisible: self.invisible,
            frames,
            additions: Additions::listed(&self.data, &self.addition_ranges),
            discard_padding: self.discard_padding,
            codec_state: self.codec_state.as_deref(),
            references: &self.references,
            unnamed_children: &self.unnamed_children,
        }
    }
}

/// The frames of one packet: one frame, or the frames of a lace
#[derive(Debug, Clone, Copy)]
pub struct Frames<'a> {
    data: &'a [u8],
    /// Where each frame of a lace lies in `data`. `None` for a packet that
    /// is not laced, whose one frame is all of `data`
    laced: Option<&'a [Range<usize>]>,
}

impl<'a> Frames<'a> {
    pub fn one(frame: Frame<'a>) -> Frames<'a> {
        Frames {
            data: frame,
            laced: None,
        }
    }

    /// The frames of a lace. Each of `frames` lies in `data`
    pub fn laced(data: &'a [u8], frames: &'a [Range<usize>]) -> Frames<'a> {
        Frames {
            data,
            laced: Some(frames),
        }
    }

    pub fn count(&self) -> usize {
        self.laced.map_or(1, <[Range<usize>]>::len)
    }

    /// Whether the frames are those of a lace, however many it holds
    pub fn is_laced(&self) -> bool {
        self.laced.is_some()
    }

    /// The frames but the first `count`, as the frames of a lace. For a
    /// caller that leaves out the frames of a lace that lie before its
    /// file's start
    pub fn without_first(&self, count: usize) -> Frames<'a> {
        match self.laced {
            Some(frames) => Frames {
                data: self.data,
                laced: Some(&frames[count.min(frames.len())..]),
            },
            None if count == 0 => *self,
            None => Frames {
                data: self.data,
                laced: Some(&[]),
            },
        }
    }

    /// The frame of a packet that is not laced
    pub fn only(&self) -> Option<Frame<'a>> {
        self.laced.is_none().then_some(self.data)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = Frame<'a>> + 'a {
        let (data, laced) = (self.data, self.laced);
        let frame = move |n: usize| match laced {
            Some(frames) => &data[frames[n].clone()],
            None => data,
        };

        (0..self.count()).map(frame)
    }
}

/// The BlockMores of one packet
#[derive(Debug, Clone, Copy)]
pub struct Additions<'a> {
    data: &'a [u8],
    listed: Listed<'a>,
}

#[derive(Debug, Clone, Copy)]
enum Listed<'a> {
    /// One BlockMore of this BlockAddID, whose BlockAdditional is all of
    /// the data
    One(u64),
    /// Each BlockAddID, and where its BlockAdditional lies in the data
    Ranges(&'a [(u64, Range<usize>)]),
}

impl<'a> Additions<'a> {
    pub fn none() -> Additions<'a> {
        Additions {
            data: &[],
            listed: Listed::Ranges(&[]),
        }
    }

    /// One BlockMore of BlockAddID `id`
    pub fn one(id: u64, additional: &'a [u8]) -> Additions<'a> {
        Additions {
            data: additional,
            listed: Listed::One(id),
        }
    }

    /// The BlockMores of `listed`: each BlockAddID, and where its
    /// BlockAdditional lies in `data`
    pub fn listed(data: &'a [u8], listed: &'a [(u64, Range<usize>)]) -> Additions<'a> {
        Additions {
            data,
            listed: Listed::Ranges(listed),
        }
    }

    pub fn count(&self) -> usize {
        match self.listed {
            Listed::One(_) => 1,
            Listed::Ranges(listed) => listed.len(),
        }
    }

    /// The BlockAdditional of the first BlockMore with BlockAddID `id`
    pub fn get(&self, id: u64) -> Option<&'a [u8]> {
        self.iter().find(|(found, _)| *found == id).map(|(_, a)| a)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (u64, &'a [u8])> + 'a {
        let (data, listed) = (self.data, self.listed);
        let addition = move |n: usize| match listed {
            Listed::One(id) => (id, data),
            Listed::Ranges(listed) => (listed[n].0, &data[listed[n].1.clone()]),
        };

        (0..self.count()).map(addition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_held_on_its_own_gives_the_packet_back() {
        let lace = [0..2, 2..3, 3..7];
        let additions = [(1, 0..3), (4, 3..4)];
        let references = [-40_000_000, 80_000_000];
        let mut packet = Packet::new(Duration::from_millis(1040), b"");
        packet.duration = Some(Duration::from_millis(40));
        packet.keep_duration = true;
        packet.discardable = true;
        packet.frames = Frames::laced(b"aabcccc", &lace);
        packet.additions = Additions::listed(b"onex", &additions);
        packet.discard_padding = Some(-5);
        packet.codec_state = Some(b"state");
        packet.references = &references;
        packet.unnamed_children = &[0xFB, 0x81, 0x01];

        let held = packet.to_buf();
        let back = held.as_packet();
        assert_eq!(back.time, packet.time);
        assert_eq!(back.duration, packet.duration);
        let flags = |p: &Packet| (p.keep_duration, p.keyframe, p.discardable, p.invisible);
        assert_eq!(flags(&back), flags(&packet));
        let frames: Vec<&[u8]> = back.frames.iter().collect();
        assert_eq!(frames, [&b"aa"[..], b"b", b"cccc"]);
        assert_eq!(back.frames.only(), None);
        let read: Vec<(u64, &[u8])> = back.additions.iter().collect();
        assert_eq!(read, [(1, &b"one"[..]), (4, b"x")]);
        assert_eq!(back.additions.get(4), Some(&b"x"[..]));
        assert_eq!(back.additions.get(2), None);
        assert_eq!(back.discard_padding, Some(-5));
        assert_eq!(back.codec_state, Some(&b"state"[..]));
        assert_eq!(back.references, references);
        assert_eq!(back.unnamed_children, [0xFB, 0x81, 0x01]);
    }

    #[test]
    fn a_packet_of_one_frame_is_told_from_a_lace_of_one() {
        let one = Packet::new(Duration::ZERO, b"frame");
        assert_eq!(one.frames.only(), Some(&b"frame"[..]));
        assert_eq!(one.to_buf().as_packet().frames.only(), Some(&b"frame"[..]));

        let lace = [Range { start: 0, end: 5 }];
        let mut laced = one;
        laced.frames = Frames::laced(b"frame", &lace);
        assert_eq!((laced.frames.count(), laced.frames.only()), (1, None));
        let held = laced.to_buf();
        assert_eq!(held.as_packet().frames.only(), None);
        let frames: Vec<&[u8]> = held.as_packet().frames.iter().collect();
        assert_eq!(frames, [b"frame"]);
    }

    #[test]
    fn one_addition_is_listed_by_its_id() {
        let additions = Additions::one(4, b"rpu");
        assert_eq!(additions.count(), 1);
        assert_eq!(additions.get(4), Some(&b"rpu"[..]));
        assert_eq!(additions.get(1), None);
        assert_eq!(Additions::none().count(), 0);
    }
}
