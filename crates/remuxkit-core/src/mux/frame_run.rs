use std::ops::Range;

/// The bytes of the length ahead of each unit of a block
const LENGTH_BYTES: usize = 4;

/// What one picture of a bare stream is, by the rules of its codec
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Picture {
    /// The picture order count, which ranks the pictures from one keyframe
    /// to the next in the order they are shown. It may be below 0
    pub(super) order: i64,
    pub(super) keyframe: bool,
    /// Whether no other picture refers to the picture, so that a decoder
    /// may drop it
    pub(super) discardable: bool,
    /// Whether the picture is left out, since no decoder shows it right
    pub(super) left_out: bool,
    /// Units that go ahead of the picture's access unit, each behind a
    /// length of four bytes
    pub(super) ahead: Vec<u8>,
}

/// An access unit that the run has read
#[derive(Debug)]
struct ReadFrame {
    /// Its bytes. `None` for a frame left out, whose bytes are dropped
    bytes: Option<Range<usize>>,
    order: i64,
    keyframe: bool,
    discardable: bool,
}

/// A frame of the run that is being given
#[derive(Debug)]
struct ShownFrame {
    bytes: Range<usize>,
    keyframe: bool,
    discardable: bool,
    /// Its place among the frames of its run in the order they are shown
    shown: u64,
}

/// A frame as the run gives it
#[derive(Debug, PartialEq, Eq)]
pub(super) struct GivenFrame<'a> {
    /// Its units, each behind a length of four bytes
    pub(super) bytes: &'a [u8],
    /// Its place among the stream's frames in the order they are shown,
    /// from 0. The frames left out hold places among them
    pub(super) shown: u64,
    pub(super) keyframe: bool,
    pub(super) discardable: bool,
}

/// The access unit whose units are being read
#[derive(Debug)]
struct OpenUnit {
    start: usize,
    picture: Option<Picture>,
}

/// The frames of a bare stream from one keyframe to the next. A run is
/// held until the keyframe that ends it is read, since a frame later in
/// the stream may be shown earlier. Its frames are then given in the order
/// they are decoded in, each with its place in the order they are shown
/// in.
///
/// Each frame is one access unit: its units one after another, each behind
/// its length in four bytes. The bytes of a frame that is left out are
/// dropped as soon as its access unit ends. The frame keeps its place among
/// the frames of its run in the order they are shown.
///
/// The frames read ahead of the first keyframe that is kept are a run of
/// their own
#[derive(Debug, Default)]
pub(super) struct FrameRun {
    /// The units of the run being given, then those read since
    data: Vec<u8>,
    /// The frames of the run being read, in the order they are decoded in
    read: Vec<ReadFrame>,
    /// The kept frames of the run being given, in the order they are
    /// decoded in
    giving: Vec<ShownFrame>,
    /// The frames of `giving` given so far
    given: usize,
    /// Where the bytes of the run being given end in `data`
    giving_ends: usize,
    /// The frames of the run being given, with those left out
    giving_places: u64,
    /// The frames ahead of the run being given, with those left out
    shown_before: u64,
    open: Option<OpenUnit>,
    left_out: u64,
}

impl FrameRun {
    /// The bytes the run holds
    pub(super) fn held_bytes(&self) -> usize {
        self.data.len()
    }

    /// The pictures left out so far
    pub(super) fn left_out(&self) -> u64 {
        self.left_out
    }

    /// The frames of the runs read whole, those left out among them. Once
    /// the stream has ended, they are the stream's frames
    pub(super) fn places(&self) -> u64 {
        self.shown_before + self.giving_places
    }

    /// Starts a unit at the end of the bytes, behind room for its length.
    /// Returns where the unit starts, and the bytes to append the unit's to.
    /// The bytes of a run given whole go first
    pub(super) fn begin_unit(&mut self) -> (usize, &mut Vec<u8>) {
        self.drop_a_given_run();
        let start = self.data.len();
        self.data.extend_from_slice(&[0; LENGTH_BYTES]);
        if self.open.is_none() {
            self.open = Some(OpenUnit {
                start,
                picture: None,
            });
        }

        (start, &mut self.data)
    }

    /// Writes the length of the unit that starts at `start`, and returns
    /// its bytes. `None` for a unit longer than a length of four bytes
    /// counts
    pub(super) fn end_unit(&mut self, start: usize) -> Option<&[u8]> {
        let unit = start + LENGTH_BYTES;
        let length = u32::try_from(self.data.len() - unit).ok()?;
        self.data[start..unit].copy_from_slice(&length.to_be_bytes());

        Some(&self.data[unit..])
    }

    /// Takes back the unit that starts at `start`
    pub(super) fn drop_unit(&mut self, start: usize) {
        self.data.truncate(start);
        if self.open.as_ref().is_some_and(|open| open.start >= start) {
            self.open = None;
        }
    }

    /// Ends the access unit being read ahead of the unit that starts at
    /// `start`, which starts the next one
    pub(super) fn start_access_unit(&mut self, start: usize) {
        let start = match self.open.take() {
            Some(open) if open.start < start => start - self.close(open, start),
            _ => start,
        };

        self.open = Some(OpenUnit {
            start,
            picture: None,
        });
    }

    /// Gives the access unit being read its picture, and puts the units the
    /// picture names ahead of it. The units of the access unit that
    /// `gives_way` names give way to those. A keyframe that is kept ends the
    /// run read ahead of it
    pub(super) fn picture(&mut self, mut picture: Picture, gives_way: impl Fn(&[u8]) -> bool) {
        let Some(start) = self.open.as_ref().map(|open| open.start) else {
            return;
        };
        let ahead = std::mem::take(&mut picture.ahead);
        if !ahead.is_empty() {
            self.drop_units(start, gives_way);
            self.data.splice(start..start, ahead);
        }
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let ends_the_run = picture.keyframe && !picture.left_out && !self.read.is_empty();
        open.picture = Some(picture);
        if ends_the_run {
            let start = open.start;
            self.end_the_run(start);
        }
    }

    /// Leaves out each unit from `start` to the end of the bytes that
    /// `dropped` names, in one pass
    fn drop_units(&mut self, start: usize, dropped: impl Fn(&[u8]) -> bool) {
        let (mut read, mut written) = (start, start);
        while let Some(length) = (self.data.get(read..)).and_then(<[u8]>::first_chunk) {
            let end = read + LENGTH_BYTES + u32::from_be_bytes(*length) as usize;
            let unit = self.data.get(read + LENGTH_BYTES..end);
            if unit.is_none_or(|unit| !dropped(unit)) {
                let end = end.min(self.data.len());
                self.data.copy_within(read..end, written);
                written += end - read;
            }
            read = end;
        }
        self.data.truncate(written);
    }

    /// Ends the stream: the access unit being read is its last, and the
    /// run being read its last. Returns whether that access unit had no
    /// picture, and is left out
    pub(super) fn end_the_stream(&mut self) -> bool {
        self.drop_a_given_run();
        let unpictured = self
            .open
            .as_ref()
            .is_some_and(|open| open.picture.is_none());
        if let Some(open) = self.open.take() {
            let end = self.data.len();
            self.close(open, end);
        }
        let end = self.data.len();
        self.end_the_run(end);

        unpictured
    }

    /// The next frame to give. `None` until a run is read whole, and once
    /// it is given
    pub(super) fn next_frame(&self) -> Option<GivenFrame<'_>> {
        self.frame_of_the_run(self.given)
    }

    /// The next frame to give, which is then given
    pub(super) fn take_frame(&mut self) -> Option<GivenFrame<'_>> {
        let place = self.given;
        self.given = (place + 1).min(self.giving.len());

        self.frame_of_the_run(place)
    }

    /// The frame at `place` of the run being given, in the order the run's
    /// frames are decoded in
    fn frame_of_the_run(&self, place: usize) -> Option<GivenFrame<'_>> {
        let frame = self.giving.get(place)?;

        Some(GivenFrame {
            bytes: &self.data[frame.bytes.clone()],
            shown: self.shown_before + frame.shown,
            keyframe: frame.keyframe,
            discardable: frame.discardable,
        })
    }

    /// Whether a run is read whole and not yet given
    pub(super) fn has_a_run(&self) -> bool {
        self.given < self.giving.len()
    }

    /// Drops the bytes of a run given whole, where there is one. Its frames
    /// go ahead of the next run's
    fn drop_a_given_run(&mut self) {
        if self.has_a_run() {
            return;
        }

        self.shown_before += self.giving_places;
        self.data.drain(..self.giving_ends);
        if let Some(open) = self.open.as_mut() {
            open.start -= self.giving_ends;
        }
        self.giving.clear();
        self.given = 0;
        self.giving_ends = 0;
        self.giving_places = 0;
    }

    /// Makes the access unit `open` that ends at `end` a frame of the run.
    /// Its bytes are dropped where it holds no picture or a picture left
    /// out. Returns the bytes dropped
    fn close(&mut self, open: OpenUnit, end: usize) -> usize {
        let kept = (open.picture.as_ref()).is_some_and(|picture| !picture.left_out);
        if let Some(picture) = open.picture {
            self.left_out += u64::from(!kept);
            self.read.push(ReadFrame {
                bytes: kept.then_some(open.start..end),
                order: picture.order,
                keyframe: picture.keyframe,
                discardable: picture.discardable,
            });
        }
        if kept {
            return 0;
        }

        self.data.drain(open.start..end);
        end - open.start
    }

    /// Makes the frames read the run that is given, which ends at `end` in
    /// the bytes. Of two frames of one count, the one decoded first is
    /// shown first. A frame left out takes its place, and is not given
    fn end_the_run(&mut self, end: usize) {
        let mut by_order: Vec<usize> = (0..self.read.len()).collect();
        by_order.sort_by_key(|&place| (self.read[place].order, place));
        let mut shown = vec![0; self.read.len()];
        for (rank, place) in by_order.into_iter().enumerate() {
            shown[place] = rank as u64;
        }

        self.giving_places = self.read.len() as u64;
        self.giving = (self.read.drain(..).zip(shown))
            .filter_map(|(frame, shown)| {
                Some(ShownFrame {
                    bytes: frame.bytes?,
                    keyframe: frame.keyframe,
                    discardable: frame.discardable,
                    shown,
                })
            })
            .collect();
        self.given = 0;
        self.giving_ends = end;
    }
}
