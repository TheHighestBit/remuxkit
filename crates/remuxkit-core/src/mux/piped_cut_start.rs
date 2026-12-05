use std::collections::VecDeque;
use std::time::Duration;

use muxkit::{Packet, PacketBuf};

/// How long a run of frames that ffmpeg's stream times a frame late may
/// last. Such a run is the whole frames that start in the first PES packet
/// of a stream cut inside a frame. A broadcast's PES packet of sound holds
/// one to a few frames, and a DVD's pack of 2 KiB about two. The longest
/// run of the test files lasted 0.8 s, in PES packets of 20 KB. A longer
/// run keeps ffmpeg's times, so the read holds no more of a track than this
pub(super) const LATE_RUN_AT_MOST: Duration = Duration::from_secs(2);

/// How far ffmpeg's stream may put a time from the file's. ffmpeg's stream
/// counts in whole milliseconds
const PIPE_ROUNDS_BY: Duration = Duration::from_millis(1);

/// How ffmpeg's stream times the first frames of a sound stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipedStart {
    /// As the file times them
    AsTheFile,
    /// The stream starts inside a frame of AC-3 or AAC. ffmpeg's stream
    /// times each whole frame that starts in the first PES packet a frame
    /// late. The frame after them has the time of the frame before it
    /// [measured]. `first_packet_dropped` says that ffmpeg leaves out the
    /// packet that holds the part of the cut frame
    InsideAFrame { first_packet_dropped: bool },
    /// A TrueHD stream of a transport stream. ffmpeg's stream of a Blu-ray
    /// file cut at a packet of the stream has the first unit 46 to 64 ms
    /// ahead of where the whole file has it, and the units after it right
    /// [measured]
    TrueHdOfATransportStream,
}

/// The rule by which the read times a sound track's first frames anew
#[derive(Debug)]
enum StartRule {
    /// `PipedStart::InsideAFrame`. `frame` is what a frame lasts.
    /// `left_out_at` is where the output has the packet ahead of the first
    /// frame, which the read left out for holding no whole frame
    LateRun {
        frame: Duration,
        left_out_at: Option<Duration>,
    },
    /// `PipedStart::TrueHdOfATransportStream`. `unit` is what a unit lasts
    FirstUnit { unit: Duration },
}

/// The first frames of a sound track of a pipe, held until their times are
/// known
#[derive(Debug)]
pub(super) struct HeldStart {
    rule: StartRule,
    /// Each frame held, with the time the output gives it
    held: VecDeque<(Duration, PacketBuf)>,
    /// The frame given last, which the packet given borrows
    given: Option<(Duration, PacketBuf)>,
    /// Whether the times of the frames held are known. No frame after
    /// them is held
    known: bool,
    /// Whether the job warns that ffmpeg left out the track's first packet
    warns_of_a_dropped_packet: bool,
}

impl HeldStart {
    /// The hold of a track whose first frames ffmpeg's stream times as
    /// `start` says. A frame of the track lasts `frame`. `None` where the
    /// read keeps ffmpeg's times, and where the frame's length is not known
    pub(super) fn of(start: PipedStart, frame: Option<Duration>) -> Option<HeldStart> {
        let frame = frame.filter(|frame| !frame.is_zero())?;
        let (rule, dropped) = match start {
            PipedStart::AsTheFile => return None,
            PipedStart::InsideAFrame {
                first_packet_dropped,
            } => {
                let rule = StartRule::LateRun {
                    frame,
                    left_out_at: None,
                };
                (rule, first_packet_dropped)
            }
            PipedStart::TrueHdOfATransportStream => (StartRule::FirstUnit { unit: frame }, false),
        };

        Some(HeldStart {
            rule,
            held: VecDeque::new(),
            given: None,
            known: false,
            warns_of_a_dropped_packet: dropped,
        })
    }

    /// Whether the track's next packet is held
    pub(super) fn holds(&self) -> bool {
        !self.known
    }

    /// Takes `time` as where the output has a packet that the read left out
    /// for holding no whole frame. Only such a packet ahead of the track's
    /// first frame counts
    pub(super) fn left_out_at(&mut self, time: Duration) {
        if let StartRule::LateRun { left_out_at, .. } = &mut self.rule
            && self.held.is_empty()
        {
            *left_out_at = Some(time);
        }
    }

    /// Holds `packet`, the track's next frame, at its time in ffmpeg's
    /// stream as the output has it. Where the frames held before it are
    /// timed by its time, their times become known
    pub(super) fn take(&mut self, packet: &Packet<'_>) {
        match self.rule {
            StartRule::LateRun { frame, left_out_at } => {
                self.time_late_run_by(packet.time, frame, left_out_at);
            }
            StartRule::FirstUnit { unit } => self.time_first_unit_by(packet.time, unit),
        }

        let mut held = PacketBuf::default();
        held.hold(packet);
        self.held.push_back((packet.time, held));
    }

    /// Times the frames held of a late run, where the next frame lies at
    /// `time`. A frame lasts `frame`.
    ///
    /// A frame at the time of the frame before it ends the run. Each frame
    /// held then takes the time ffmpeg gave the packet before it. The first
    /// takes the time of the packet left out ahead of it, at `left_out_at`,
    /// or its own time less a frame where ffmpeg dropped that packet.
    ///
    /// A frame that lies other than one frame after the frame before it
    /// ends the hold too. The frames held then keep ffmpeg's times. So do
    /// frames held for `LATE_RUN_AT_MOST` (`end_held_behind`). ffmpeg's
    /// stream has the frames right where the stream's first PES packet
    /// states no time [measured]. Their hold ends at that bound
    fn time_late_run_by(&mut self, time: Duration, frame: Duration, left_out_at: Option<Duration>) {
        let (Some((first, _)), Some((last, _))) = (self.held.front(), self.held.back()) else {
            return;
        };
        let (first, last) = (*first, *last);
        if time.abs_diff(last) <= PIPE_ROUNDS_BY {
            let mut before = left_out_at.unwrap_or(first.saturating_sub(frame));
            for (held_time, _) in &mut self.held {
                before = std::mem::replace(held_time, before);
            }
            self.known = true;
            return;
        }

        self.known = time.saturating_sub(last).abs_diff(frame) > PIPE_ROUNDS_BY;
    }

    /// Times the first unit held, where the next unit lies at `time`. A unit
    /// lasts `unit`. The first unit lies one unit before the second, where
    /// ffmpeg's stream has it further back than that
    fn time_first_unit_by(&mut self, time: Duration, unit: Duration) {
        let Some((first, _)) = self.held.front_mut() else {
            return;
        };

        if time.saturating_sub(*first) > unit + PIPE_ROUNDS_BY {
            *first = time.saturating_sub(unit);
        }
        self.known = true;
    }

    /// Gives the frames held at the times they have, where `time`, the time
    /// of the pipe's next packet, lies more than `LATE_RUN_AT_MOST` past the
    /// first of them. The track then holds no frame for that long
    pub(super) fn end_held_behind(&mut self, time: Duration) {
        let first = self.held.front().map(|(first, _)| *first);

        self.known |= first.is_some_and(|first| time > first + LATE_RUN_AT_MOST);
    }

    /// Where the frame held next lies, where its time is known. `the_end`
    /// says that the pipe has no more packets
    pub(super) fn next_time(&self, the_end: bool) -> Option<Duration> {
        let (time, _) = self.held.front()?;

        (self.known || the_end).then_some(*time)
    }

    /// The frame held next, where its time is known (`next_time`)
    pub(super) fn give(&mut self, the_end: bool) -> Option<Packet<'_>> {
        self.next_time(the_end)?;
        self.given = self.held.pop_front();
        let (time, held) = self.given.as_ref()?;
        let mut packet = held.as_packet();
        packet.time = *time;

        Some(packet)
    }

    /// A warning of the part of a frame that ffmpeg left out of the
    /// track's start, once. `label` names the track as the job's messages
    /// name it
    pub(super) fn take_warning(&mut self, label: &str) -> Option<String> {
        let warns = std::mem::take(&mut self.warns_of_a_dropped_packet);

        warns.then(|| {
            format!(
                "track {label}: the source starts inside a frame, and that part of a frame is left \
                 out"
            )
        })
    }
}
