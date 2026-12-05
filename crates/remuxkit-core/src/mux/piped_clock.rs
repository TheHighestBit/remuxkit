use std::time::Duration;

use muxkit::ebml::read_uint;
use muxkit::{TrackEntry, id};

use super::MuxError;
use super::piped_steps_back::StepBack;

/// The longest step ahead of a program stream's clock that the read keeps.
/// A packet of sound or picture more than this past the latest time of
/// every track of sound or picture that has started is the first after a
/// jump of the file's clock, which is closed. A gap in one track while
/// another runs on is kept, as is a gap of a second or less. There the
/// file's own times hold the tracks in sync
const LONGEST_KEPT_STEP: Duration = Duration::from_secs(1);

/// How far past the first packet after a jump the read holds what follows,
/// for each track's first packet after the jump. ffmpeg's stream gives a
/// program stream's packets in the order of their decode times. On the
/// test files and the samples' program streams a track's packet lies 120
/// ms behind the stream's latest packet at the most [measured]. A DVD's
/// video object unit lasts 0.4 to 1 s. The bound holds a track whose first
/// packet after the jump comes up to two such units after the jump's first
/// packet
pub(super) const HELD_PAST_A_JUMP: Duration = Duration::from_secs(2);

/// The period of a transport stream's or a program stream's clock: 2^33
/// ticks of 90 kHz
const CLOCK_PERIOD: Duration = Duration::from_nanos((1 << 33) * 1_000_000_000 / 90_000);

/// The ticks of a second of a program stream's clock
const TICKS_PER_SECOND: u128 = 90_000;

/// How many of a file's jumps the job is told of one by one. A DVD title of
/// several camera angles or story branches stores them in turns of a
/// second or so. Read in a row, its clock steps back at every turn
const JUMPS_TOLD_ONE_BY_ONE: usize = 8;

/// Half the period of a transport stream's or a program stream's clock.
/// libavformat adds 2^33 ticks to each time that lies more than 60 s below
/// the file's first time (`libavformat/demux.c`, `wrap_timestamp`). That
/// is right for a clock that wrapped, and wrong for one that stepped back.
/// A step ahead by more than half the period is a step back by less than
/// half
pub(super) const HALF_A_CLOCK_PERIOD: Duration =
    Duration::from_nanos((1 << 32) * 1_000_000_000 / 90_000);

/// The job's messages give times to the millisecond
const WHOLE_MILLISECOND: Duration = Duration::from_millis(1);

/// The TrackType of video (RFC 9559, 5.1.4.1.3)
const VIDEO: u64 = 1;

/// The TrackType of audio
const AUDIO: u64 = 2;

/// The clock of the times of a file that ffmpeg reads
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipedClock {
    /// A clock whose times libavformat does not wrap
    Own,
    /// A transport stream's clock of 33 bits, whose times libavformat wraps
    TransportStream,
    /// A program stream's clock of 33 bits, whose times libavformat wraps.
    /// remuxkit writes the file to ffmpeg's stdin, with each step back of
    /// its clock written ahead (`StepsWrittenAhead`). A jump of its clock is
    /// closed (`ClockJumps`)
    ProgramStream,
    /// An Ogg file's granule positions. ffmpeg times the packets of a page
    /// from the granule position of the page before it
    OggGranules,
}

impl PipedClock {
    /// Whether libavformat wraps the file's times. A time that lies more
    /// than 60 s below the file's first time is moved a period later
    /// (`wrap_timestamp`, `libavformat/demux.c`)
    pub(super) fn wraps(self) -> bool {
        matches!(
            self,
            PipedClock::TransportStream | PipedClock::ProgramStream
        )
    }
}

/// How far a packet of the pipe is moved back by the jumps of the file's
/// clock
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MovedBack {
    By(Duration),
    /// By `by` and the length of jump `jump`, which the read holds the
    /// packet for
    PastJump {
        by: Duration,
        jump: usize,
    },
}

/// What the rule of jumps knows of one track of the pipe
#[derive(Debug, Clone)]
struct TrackAcrossJumps {
    /// Whether the track's jumps are closed. They are for a track of sound
    /// or picture of a program stream
    held: bool,
    /// The track's DefaultDuration, a frame's length
    frame: Option<Duration>,
    /// The latest time of the track in ffmpeg's stream. `None` ahead of the
    /// track's first packet
    latest: Option<Duration>,
    /// How many of the file's jumps the track has gone past
    passed: usize,
    /// How far the track's packets are moved back, without the length of a
    /// jump that is open
    closed: Duration,
}

/// A track's first packet after a jump
#[derive(Debug, Clone, Copy)]
struct FirstAfter {
    /// Its time in ffmpeg's stream
    time: Duration,
    /// The earliest time in ffmpeg's stream of the track's packets after
    /// the jump
    earliest: Duration,
    /// The end in ffmpeg's stream of the track's last packet ahead of the
    /// jump
    end: Duration,
    /// The track's own step
    own: Duration,
    /// Where the output has the track's end ahead of the jump, without the
    /// file's move
    ends: Duration,
}

/// A jump of the file's clock
#[derive(Debug)]
struct Jump {
    /// The time in ffmpeg's stream of the first packet after the jump
    at: Duration,
    /// The latest time in ffmpeg's stream of every track of sound or picture
    /// ahead of the jump
    before: Duration,
    /// The first packet after the jump of each track that took part in the
    /// jump's length. A track takes part where its first packet after the
    /// jump comes while the read holds what follows the jump
    firsts: Vec<Option<FirstAfter>>,
    /// Whether each track started after the jump while it was open. Such a
    /// track is moved back by the jump's length, and takes no part in it
    started_after: Vec<bool>,
    /// The shortest own step. `None` while the read holds what follows the
    /// jump
    length: Option<Duration>,
}

/// What the job is told of a jump
#[derive(Debug)]
enum Told {
    Closed {
        jump: usize,
    },
    /// The track at `place` came past the bound and pauses at the jump
    LatePause {
        place: usize,
        jump: usize,
        pause: Duration,
    },
    /// The jump's length would put the packets of the track at `place`
    /// before its own end, and the track goes on from its end. Its own step
    /// is `own`. It went past the lengths `passed` of earlier jumps that it
    /// has no packet between
    LateStraightOn {
        place: usize,
        jump: usize,
        own: Duration,
        passed: Duration,
    },
}

/// The jumps of a program stream's clock, and how far each packet is moved
/// back to close them.
///
/// A jump's first packet lies more than a second past the latest time of
/// every track of sound or picture that has started. A packet more than a
/// second past the latest of its own track alone is a gap in that track
/// while another runs on. It opens no jump and keeps its time.
///
/// remuxkit writes a program stream's step back on ahead on ffmpeg's stdin
/// (`StepsWrittenAhead`). It comes through ffmpeg's stream as a jump ahead,
/// on every track at one place. The job is told of it as the step back the
/// file has. A step back that the walk does not count reaches ffmpeg.
/// libavformat moves a time that lies more than 60 s below the file's first
/// time a period of the clock later (`wrap_timestamp`,
/// `libavformat/demux.c`). So a step back to there comes through ffmpeg's
/// stream as a step ahead of the period less the step back, on every track
/// at one place. It is closed as a jump, and told as a step back. ffmpeg's
/// stream copy changes the times after a shorter step back ("Non-monotonic
/// DTS"), and the job fails.
///
/// A track's first packet after the jump is its next packet that lies
/// nearer the jump's first packet than the latest time ahead of the jump,
/// however near its own latest it lies. ffmpeg's stream gives a program
/// stream's packets in the order of their decode times, so a packet ahead
/// of the jump that comes after the jump's first packet lies near that
/// latest time. Such a packet belongs ahead of the jump, and is not moved
/// by it.
///
/// ffmpeg's read with `+genpts` times a picture whose PES packet states no
/// time by the pictures after it. Where a DVD's pictures state their times
/// on I pictures alone, the last P picture ahead of the jump takes a time
/// after the jump, and opens it. The B pictures shown ahead of that P
/// picture come after it in the stream, at their own times [measured,
/// ffmpeg n8.1].
///
/// A track's own step is the earliest time of its packets after the jump,
/// less the end of its last packet before the jump. That end is the
/// packet's time and the track's frame. A packet that belongs ahead of the
/// jump and comes while the read holds what follows the jump moves the end
/// later. A picture shown ahead of the first one decoded after the jump
/// gives the earliest time, where it comes while the read holds what
/// follows the jump. One length closes a jump: the shortest own
/// step of the tracks that took part. Each such track's packets after the
/// jump are moved back by it. The track with the shortest step goes
/// straight on. Every other track pauses at the join for its own step less
/// the length. So the tracks keep after the jump the sync that the file's
/// times give them.
///
/// A track that shows its first packet after the jump once the length is
/// known is moved back by the length too. Where that would put the packet
/// before the track's own end, the track goes straight on from its end. A
/// track that starts after the jump is moved back by the length, and takes
/// no part in it. A track that has no packet between two jumps takes part
/// in the later one, by its own step less the earlier one's length
pub(super) struct ClockJumps {
    tracks: Vec<TrackAcrossJumps>,
    jumps: Vec<Jump>,
    /// The nanoseconds each time of the pipe is moved by, ahead of a jump
    moved_nanos: i64,
    told: Vec<Told>,
    /// How many jumps the job was told of one by one
    told_one_by_one: usize,
    /// The first jump the job is not told of one by one
    first_counted: Option<usize>,
}

impl ClockJumps {
    /// The jumps of the tracks of `entries`, the tracks of the pipe of a
    /// file on `clock`, whose times are moved by `moved_nanos`. The tracks
    /// of sound and picture of a program stream are held to them. A frame
    /// of a track is its entry's DefaultDuration
    pub(super) fn new(clock: PipedClock, entries: &[TrackEntry], moved_nanos: i64) -> ClockJumps {
        let track_type = |entry: &TrackEntry| {
            let track_type = entry.child(id::TRACK_TYPE);
            track_type.and_then(|data| read_uint(data).ok())
        };
        let tracks = (entries.iter())
            .map(|entry| TrackAcrossJumps {
                held: clock == PipedClock::ProgramStream
                    && matches!(track_type(entry), Some(VIDEO | AUDIO)),
                frame: entry.default_duration(),
                latest: None,
                passed: 0,
                closed: Duration::ZERO,
            })
            .collect();

        ClockJumps {
            tracks,
            jumps: Vec::new(),
            moved_nanos,
            told: Vec::new(),
            told_one_by_one: 0,
            first_counted: None,
        }
    }

    /// Takes `time` as the time of the next packet of track `place` of the
    /// pipe, which the job names `label`. Gives how far the packet is moved
    /// back.
    ///
    /// A packet more than a second past the latest time of every track that
    /// has started opens a jump. The jump open ahead of it is closed first.
    /// Else, where the track has not gone past the newest jump, and the
    /// packet lies nearer that jump's first packet than the latest time
    /// ahead of it, the packet is the track's first after the jump. While
    /// that jump is open the track takes part in its length.
    ///
    /// A track's first packet takes part in no jump. It is moved back by
    /// each closed jump, and by the open one where it lies nearer that
    /// jump's first packet than the latest time ahead of it. Where it lies
    /// more than a second past the latest time of every other track, it
    /// opens a jump.
    ///
    /// Fails where the track's frame is not known
    pub(super) fn place_packet(
        &mut self,
        place: usize,
        time: Duration,
        label: &str,
    ) -> Result<MovedBack, MuxError> {
        let jumps = self.jumps.len();
        let every_latest = self.latest_of_every_track();
        let midway = self.midway_of_the_newest_jump();
        let Some(track) = self.tracks.get_mut(place).filter(|track| track.held) else {
            return Ok(MovedBack::By(Duration::ZERO));
        };
        let opens = every_latest.is_some_and(|every| time > every + LONGEST_KEPT_STEP);
        let Some(latest) = track.latest else {
            track.latest = Some(time);
            if opens {
                self.close_open_jump();
                self.push_jump(time, every_latest.unwrap_or_default());
            }
            let midway = self.midway_of_the_newest_jump();
            return Ok(self.start_track(place, time, midway));
        };
        let follows = !opens && track.passed < jumps && midway.is_some_and(|midway| time > midway);
        if !follows && !opens {
            track.latest = Some(latest.max(time));
            return Ok(self.place_among_the_tracks_packets(place, time, midway));
        }

        let Some(frame) = track.frame else {
            return Err(MuxError::Failed(format!(
                "the source's times of track {label} jump {:.3} s ahead after {:.3} s, and the \
                 length of its frames is not known",
                (time - latest).as_secs_f64(),
                latest.as_secs_f64()
            )));
        };
        track.latest = Some(latest.max(time));
        let first = FirstAfter {
            time,
            earliest: time,
            end: latest + frame,
            own: time.saturating_sub(latest + frame),
            ends: (latest + frame).saturating_sub(track.closed),
        };

        Ok(match follows {
            true => self.follow_jump(place, jumps - 1, first),
            false => {
                self.close_open_jump();
                self.open_jump(place, first, every_latest.unwrap_or_default())
            }
        })
    }

    /// Takes `time` as the time of the first packet of the track at `place`.
    /// `midway` lies halfway from the latest time ahead of the newest jump
    /// to the jump's first packet. The track goes past each closed jump, and
    /// past the open one where the packet lies after `midway`
    fn start_track(&mut self, place: usize, time: Duration, midway: Option<Duration>) -> MovedBack {
        let closed: Duration = self.jumps.iter().filter_map(|jump| jump.length).sum();
        let open = self.jumps.len().checked_sub(1);
        let open = open.filter(|jump| self.jumps[*jump].length.is_none());
        let past_the_open = open.filter(|_| midway.is_some_and(|midway| time > midway));
        let track = &mut self.tracks[place];
        track.closed = closed;
        track.passed = match (open, past_the_open) {
            (Some(open), None) => open,
            _ => self.jumps.len(),
        };

        match past_the_open {
            Some(jump) => {
                self.jumps[jump].started_after[place] = true;
                MovedBack::PastJump { by: closed, jump }
            }
            None => MovedBack::By(closed),
        }
    }

    /// The time in ffmpeg's stream halfway from the latest time ahead of the
    /// newest jump to the jump's first packet. `None` ahead of the first
    /// jump
    fn midway_of_the_newest_jump(&self) -> Option<Duration> {
        let newest = self.jumps.last();

        newest.map(|jump| jump.before + (jump.at - jump.before) / 2)
    }

    /// The latest time in ffmpeg's stream of every track of sound or
    /// picture. `None` ahead of the first packet of each
    fn latest_of_every_track(&self) -> Option<Duration> {
        let held = self.tracks.iter().filter(|track| track.held);

        held.filter_map(|track| track.latest).max()
    }

    /// Opens a jump at `at`, the time in ffmpeg's stream of its first
    /// packet. The latest time ahead of it is `before`
    fn push_jump(&mut self, at: Duration, before: Duration) {
        self.jumps.push(Jump {
            at,
            before,
            firsts: vec![None; self.tracks.len()],
            started_after: vec![false; self.tracks.len()],
            length: None,
        });
    }

    /// Opens a jump whose first packet is `first`, of the track at `place`.
    /// The latest time ahead of it is `before`. The track takes part in it
    /// by its own step less the lengths of the earlier jumps it has no
    /// packet between
    fn open_jump(&mut self, place: usize, first: FirstAfter, before: Duration) -> MovedBack {
        self.push_jump(first.time, before);
        let jump = self.jumps.len() - 1;
        let track = &self.tracks[place];
        let skipped = self.jumps[track.passed..jump].iter();
        let skipped: Duration = skipped.filter_map(|jump| jump.length).sum();
        let track = &mut self.tracks[place];
        track.closed += skipped;
        track.passed = jump + 1;
        self.jumps[jump].firsts[place] = Some(FirstAfter {
            own: first.own.saturating_sub(skipped),
            ..first
        });

        MovedBack::PastJump {
            by: track.closed,
            jump,
        }
    }

    /// Takes `first`, the first packet after jump `jump` of the track at
    /// `place`, which has not gone past the jump. Its own step is the one
    /// since the track's last packet. Each earlier jump the track has not
    /// gone past is closed, and the track had no packet after it
    fn follow_jump(&mut self, place: usize, jump: usize, first: FirstAfter) -> MovedBack {
        let track = &self.tracks[place];
        let skipped = self.jumps[track.passed..jump].iter();
        let passed: Duration = skipped.filter_map(|jump| jump.length).sum();
        let own = first.own;
        let own_past = own.checked_sub(passed);
        let length = self.jumps[jump].length;
        let track = &mut self.tracks[place];
        track.passed = jump + 1;
        if let (None, Some(own_past)) = (length, own_past) {
            track.closed += passed;
            self.jumps[jump].firsts[place] = Some(FirstAfter {
                own: own_past,
                ..first
            });

            return MovedBack::PastJump {
                by: track.closed,
                jump,
            };
        }

        let along = passed + length.unwrap_or_default();
        match length.is_some() && own >= along {
            true => {
                track.closed += along;
                let pause = own - along;
                if !pause.is_zero() {
                    self.told.push(Told::LatePause { place, jump, pause });
                }
            }
            false => {
                track.closed += own;
                self.told.push(Told::LateStraightOn {
                    place,
                    jump,
                    own,
                    passed,
                });
            }
        }

        MovedBack::By(track.closed)
    }

    /// Takes `time` as the time of a packet of the track at `place`, which
    /// is no first packet after a jump. `midway` lies halfway from the
    /// latest time ahead of the newest jump to the jump's first packet.
    ///
    /// Where the track takes part in the open jump, a packet that lies
    /// halfway or less belongs ahead of the jump. It moves the track's end
    /// ahead of the jump later, and is not moved by the jump. A later packet
    /// that lies earlier than the track's packets after the jump gives its
    /// own step. A picture after an open group of pictures is shown ahead of
    /// the picture decoded first after the jump
    fn place_among_the_tracks_packets(
        &mut self,
        place: usize,
        time: Duration,
        midway: Option<Duration>,
    ) -> MovedBack {
        let track = &self.tracks[place];
        let (closed, frame) = (track.closed, track.frame.unwrap_or_default());
        let open = self.jumps.last_mut().filter(|jump| jump.length.is_none());
        let Some(first) = open.and_then(|jump| jump.firsts[place].as_mut()) else {
            return self.moved_back_now(place);
        };
        if midway.is_some_and(|midway| time <= midway) {
            let end = time + frame;
            if end > first.end {
                let later = end - first.end;
                first.end = end;
                first.ends += later;
                first.own = first.own.saturating_sub(later);
            }

            return MovedBack::By(closed);
        }

        if time < first.earliest {
            first.own = first.own.saturating_sub(first.earliest - time);
            first.earliest = time;
        }

        self.moved_back_now(place)
    }

    /// How far the next packet of the track at `place` is moved back, where
    /// it is no first packet after a jump
    pub(super) fn moved_back_now(&self, place: usize) -> MovedBack {
        let Some(track) = self.tracks.get(place) else {
            return MovedBack::By(Duration::ZERO);
        };
        let open = self.jumps.len().checked_sub(1).filter(|jump| {
            let jump = &self.jumps[*jump];
            jump.length.is_none() && (jump.firsts[place].is_some() || jump.started_after[place])
        });

        match open {
            Some(jump) => MovedBack::PastJump {
                by: track.closed,
                jump,
            },
            None => MovedBack::By(track.closed),
        }
    }

    /// How far `moved` moves a packet back. The length of a jump that is
    /// open counts as 0
    pub(super) fn moved_back(&self, moved: MovedBack) -> Duration {
        match moved {
            MovedBack::By(by) => by,
            MovedBack::PastJump { by, jump } => {
                let length = self.jumps.get(jump).and_then(|jump| jump.length);
                by + length.unwrap_or_default()
            }
        }
    }

    /// The time in ffmpeg's stream of the first packet after the jump that
    /// is open. `None` where no jump is open
    pub(super) fn open_jump_at(&self) -> Option<Duration> {
        let open = self.jumps.last().filter(|jump| jump.length.is_none());

        open.map(|jump| jump.at)
    }

    /// Whether every track of sound or picture that has a packet has gone
    /// past the jump that is open. Each track that takes part in it has a
    /// packet after its first one too. A picture shown ahead of the first
    /// one decoded after the jump comes ahead of that packet
    pub(super) fn every_track_past_the_open_jump(&self) -> bool {
        let Some(jump) = self.jumps.last().filter(|jump| jump.length.is_none()) else {
            return false;
        };
        let mut started = (self.tracks.iter().zip(&jump.firsts))
            .filter(|(track, _)| track.held && track.latest.is_some());

        started.all(|(track, first)| {
            let past = track.passed >= self.jumps.len();
            let later = first.is_none_or(|first| track.latest > Some(first.time));
            past && later
        })
    }

    /// Closes the jump that is open, by the shortest own step of the tracks
    /// that took part. Each track that took part or started after the jump
    /// is moved back by it
    pub(super) fn close_open_jump(&mut self) {
        let Some(at) = self.jumps.len().checked_sub(1) else {
            return;
        };
        let jump = &mut self.jumps[at];
        if jump.length.is_some() {
            return;
        }

        let owns = jump.firsts.iter().flatten().map(|first| first.own);
        let length = owns.min().unwrap_or_default();
        jump.length = Some(length);
        let moved = jump.firsts.iter().zip(&jump.started_after);
        for (track, (first, started_after)) in self.tracks.iter_mut().zip(moved) {
            if first.is_some() || *started_after {
                track.closed += length;
            }
        }

        // a jump of no length leaves each track at its times
        if length >= WHOLE_MILLISECOND / 2 {
            self.told.push(Told::Closed { jump: at });
        }
    }

    /// Where the output has jump `jump`, in seconds. That is the end ahead
    /// of the jump of the track with the shortest own step
    fn output_at(&self, jump: usize) -> f64 {
        let firsts = self.jumps[jump].firsts.iter().flatten();
        let shortest = firsts.min_by_key(|first| first.own);
        let ends = shortest.map_or(Duration::ZERO, |first| first.ends);
        let nanos = i128::try_from(ends.as_nanos()).unwrap_or(i128::MAX);

        (nanos + i128::from(self.moved_nanos)) as f64 / 1e9
    }

    /// A warning for each of the file's first 8 jumps that were closed, and
    /// for each track that came past the bound at one of them. One more
    /// warning counts the jumps after those. `labels` names the tracks as
    /// the job's messages name them. `steps_back` are the steps back of the
    /// file's clock that were written ahead
    pub(super) fn take_warnings(
        &mut self,
        labels: &[String],
        steps_back: &[StepBack],
    ) -> Vec<String> {
        let told = std::mem::take(&mut self.told);
        let mut counted = 0;
        let mut warnings = Vec::new();
        for told in &told {
            let jump = match *told {
                Told::Closed { jump }
                | Told::LatePause { jump, .. }
                | Told::LateStraightOn { jump, .. } => jump,
            };
            if matches!(told, Told::Closed { .. }) {
                match self.told_one_by_one < JUMPS_TOLD_ONE_BY_ONE {
                    true => self.told_one_by_one += 1,
                    false => {
                        self.first_counted.get_or_insert(jump);
                    }
                }
            }

            if self.first_counted.is_some_and(|first| jump >= first) {
                counted += usize::from(matches!(told, Told::Closed { .. }));
                continue;
            }

            warnings.push(self.word(told, labels, steps_back));
        }

        if counted > 0 {
            let times = match counted {
                1 => "1 more time".to_owned(),
                counted => format!("{counted} more times"),
            };
            warnings.push(format!(
                "the source's times jump ahead or step back {times}, and the output closes each \
                 jump. A DVD title with several camera angles or story branches is stored so. \
                 Its parts are written one after another"
            ));
        }

        warnings
    }

    /// The warning of `told`
    fn word(&self, told: &Told, labels: &[String], steps_back: &[StepBack]) -> String {
        let label = |place: usize| labels.get(place).map_or("", String::as_str);

        match *told {
            Told::Closed { jump } => self.closed_jump(jump, labels, steps_back),
            Told::LatePause { place, jump, pause } => format!(
                "track {} has no packet within {} s after the jump at {:.3} s. Track {} \
                 pauses {:.3} s at the join",
                label(place),
                HELD_PAST_A_JUMP.as_secs(),
                self.output_at(jump),
                label(place),
                pause.as_secs_f64()
            ),
            Told::LateStraightOn {
                place,
                jump,
                own,
                passed,
            } => {
                let length = self.jumps[jump].length.unwrap_or_default();
                let later = (passed + length).saturating_sub(own);
                format!(
                    "track {}'s packets after the jump at {:.3} s would lie before its own \
                     end. Track {} goes straight on at the join. From there it lies {:.3} s \
                     later against the other tracks than the source's times put it",
                    label(place),
                    self.output_at(jump),
                    label(place),
                    later.as_secs_f64()
                )
            }
        }
    }

    /// Where ffmpeg's stream has the time `ticks` of the clock, near jump
    /// `jump`. ffmpeg's stream rounds each time to the nearest millisecond,
    /// and has a time as the clock has it or a period later
    /// (`wrap_timestamp`, `libavformat/demux.c`)
    fn in_the_stream_near(&self, ticks: u64, jump: usize) -> Duration {
        let millis = (2 * u128::from(ticks) * 1000 + TICKS_PER_SECOND) / (2 * TICKS_PER_SECOND);
        let time = Duration::from_millis(millis as u64);
        let wrapped = time + CLOCK_PERIOD;
        let at = self.jumps[jump].at;

        match wrapped.abs_diff(at) < time.abs_diff(at) {
            true => wrapped,
            false => time,
        }
    }

    /// How long the span of `step` in ffmpeg's stream, from the latest time
    /// ahead of it to the earliest time after it, meets the span of jump
    /// `jump`. `None` where they do not meet
    fn meeting(&self, step: &StepBack, jump: usize) -> Option<Duration> {
        let latest = self.in_the_stream_near(step.latest, jump);
        let resumes = self.in_the_stream_near(step.resumes, jump);
        let from = latest.max(self.jumps[jump].before);
        let to = resumes.min(self.jumps[jump].at);

        to.checked_sub(from).filter(|meets| !meets.is_zero())
    }

    /// How far ffmpeg's stream was moved ahead within jump `jump` by
    /// `steps_back`, the steps back written ahead. A step lies within the
    /// one jump it meets most, and within the first of two it meets alike
    fn written_ahead_within(&self, jump: usize, steps_back: &[StepBack]) -> Duration {
        let within = steps_back.iter().filter(|step| {
            let Some(here) = self.meeting(step, jump) else {
                return false;
            };
            let mut others = (0..self.jumps.len()).filter(|other| *other != jump);
            others.all(|other| match self.meeting(step, other) {
                Some(there) => there < here || (there == here && other > jump),
                None => true,
            })
        });

        within
            .map(|step| {
                let nanos = u128::from(step.added) * 1_000_000_000 / TICKS_PER_SECOND;
                Duration::from_nanos(nanos as u64)
            })
            .sum()
    }

    /// The warning of jump `jump`, which was closed: where it is, how far,
    /// and how long each track pauses there.
    ///
    /// A jump that steps back written ahead made is told as the step back
    /// the file has: the time they moved ffmpeg's stream ahead, less the
    /// jump's length. So is a jump of more than half the clock's period,
    /// which libavformat made a period later
    fn closed_jump(&self, jump: usize, labels: &[String], steps_back: &[StepBack]) -> String {
        let at = self.output_at(jump);
        let mut moved_ahead = self.written_ahead_within(jump, steps_back);
        let jump = &self.jumps[jump];
        let length = jump.length.unwrap_or_default();
        if length > HALF_A_CLOCK_PERIOD {
            moved_ahead += CLOCK_PERIOD;
        }

        let how = match length.checked_sub(moved_ahead) {
            Some(ahead) => format!("jump {:.3} s ahead", ahead.as_secs_f64()),
            None => format!("step back {:.3} s", (moved_ahead - length).as_secs_f64()),
        };
        let pauses: Vec<String> = (jump.firsts.iter().zip(labels))
            .filter_map(|(first, label)| {
                let pause = first.as_ref()?.own.checked_sub(length);
                let pause = pause.filter(|pause| !pause.is_zero())?;
                Some(format!(
                    " Track {label} pauses {:.3} s at the join.",
                    pause.as_secs_f64()
                ))
            })
            .collect();
        let started = self
            .tracks
            .iter()
            .filter(|track| track.held && track.latest.is_some());
        let every_track_took_part = (started.count()) == jump.firsts.iter().flatten().count();
        let pauses = match (pauses.is_empty(), every_track_took_part) {
            (true, true) => " Each track goes straight on at the join".to_owned(),
            (true, false) => String::new(),
            (false, _) => pauses.concat().trim_end_matches('.').to_owned(),
        };

        format!("the source's times {how} at {at:.3} s, and the output closes the jump.{pauses}")
    }
}
