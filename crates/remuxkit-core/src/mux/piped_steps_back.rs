use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{Mutex, PoisonError};

use memchr::memmem;

/// The ticks of a second of a program stream's clock (ISO/IEC 13818-1,
/// 2.4.3.7)
const TICKS_PER_SECOND: u64 = 90_000;

/// The ticks of a millisecond of a program stream's clock
const TICKS_PER_MILLISECOND: u64 = 90;

/// The period of a program stream's clock: 2^33 ticks
const CLOCK_PERIOD: u64 = 1 << 33;

/// Half the period of a program stream's clock. An SCR that lies this far
/// or further below the one before it is the clock's own wrap
const HALF_A_PERIOD: u64 = 1 << 32;

/// How far past a pack whose SCR steps back the walk looks for the PES
/// times that tell whether the clock stepped back. A DVD's video object
/// unit lasts 0.4 to 1 s
const LOOKED_AT_PAST_A_STEP: u64 = 2 * TICKS_PER_SECOND;

/// How far a picture's packet that states a PTS alone lies below the latest
/// PTS of its own stream where the clock stepped back. Such a PTS is no
/// decode time where the stream reorders its pictures. No picture is shown
/// a second after one that was decoded later: 16 frames of reorder at 24
/// frames a second last 0.67 s
const REORDERED_AT_MOST: u64 = TICKS_PER_SECOND;

/// How far after the latest time of sound and picture ahead of a step back
/// the earliest time after it is written. ffmpeg's stream jumps by this,
/// plus the PTS lead over the SCR of the part after the step, less the
/// lead of the part before it. The leads of the made files and the samples
/// lie from 0.06 to 0.83 s [measured]. The read closes a jump of more than
/// a second (`ClockJumps`). Each step moves the times after it by the step
/// and this length
const WRITTEN_PAST_THE_LATEST: u64 = 10 * TICKS_PER_SECOND;

/// How far below a file's first time libavformat puts the reference of its
/// clock's wrap. A time below the reference is taken a period of the clock
/// later (`update_wrap_reference` and `wrap_timestamp`, `libavformat/demux.c`)
const WRAP_REFERENCE_BELOW_THE_FIRST_TIME: u64 = 60 * TICKS_PER_SECOND;

/// The most bytes the walk holds back past a pack whose SCR steps back. The
/// walk holds 2 s of SCR at the most, as the window ends at the next pack
/// whose SCR steps back. A DVD's stream carries 10.08 Mb/s at the most, so 2
/// s of it take 2.5 MB. The bound is reached where 2 s of SCR carry more
/// than 134 Mb/s, or where the SCR runs slower than the clock. MPEG-2 video
/// of the High profile at High level carries 100 Mb/s at the most (ISO/IEC
/// 13818-2). With its sound 2 s of it take about 26 MB
pub(super) const MOST_HELD_BYTES: u64 = 32 << 20;

/// Why the feed stops where the times written ahead pass the clock's period
const PAST_THE_PERIOD: &str = "the source's clock steps back so often that the times written \
                               ahead pass the clock's period of 26.5 hours";

/// The bytes read of the file at a time. 64 KiB writes fed ffmpeg's stdin
/// faster than ffmpeg reads the file itself [measured]
const FED_AT_A_TIME: usize = 1 << 16;

/// The start code prefix of a pack and a PES packet (ISO/IEC 13818-1,
/// 2.5.3.2)
const START_CODE_PREFIX: [u8; 3] = [0, 0, 1];

/// The `stream_id` of a pack header
const PACK: u8 = 0xBA;

/// The `stream_id`s whose packets ffmpeg's reader passes over by their
/// length: the program stream map, the padding stream and the second private
/// stream (`libavformat/mpeg.c`)
const PASSED_BY_THEIR_LENGTH: [u8; 3] = [0xBC, 0xBE, 0xBF];

/// The `stream_id` of the first private stream. A DVD carries its AC-3,
/// DTS, LPCM and subpictures in it
const PRIVATE_STREAM_1: u8 = 0xBD;

/// The `stream_id` of a stream of the extended ids, as VC-1 has it
const EXTENDED_STREAM: u8 = 0xFD;

/// The sub-stream of the first private stream whose payload starts with the
/// AC-3 syncword 0x0B77. ffmpeg's reader takes it for AC-3, and names it
/// 0x80 (`libavformat/mpeg.c`)
const RAW_AC3: u8 = 0x0B;

/// ffmpeg's name of the stream of a packet of the extended ids. ffmpeg names
/// each such stream by its extension (0xFD55 to 0xFD5F for VC-1). The walk
/// reads no extension, and names them all so
pub(crate) const EXTENDED_STREAMS: u32 = 0x1FD;

/// A step back of a program stream's clock that the walk wrote ahead. The
/// times are in ticks of 90 kHz, as written
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StepBack {
    /// The latest time of sound and picture ahead of the step
    pub(crate) latest: u64,
    /// The earliest time of sound and picture after the step
    pub(crate) resumes: u64,
    /// The ticks added to each time from the step on
    pub(crate) added: u64,
}

/// What the walk wrote ahead
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WrittenAhead {
    pub(crate) steps: Vec<StepBack>,
    /// The ticks added to the times of each stream from its first timed
    /// packet on, by ffmpeg's name of the stream: its `stream_id` with 0x100
    /// added, and a sub-stream of the first private stream by its number
    pub(crate) added_at_first: Vec<(u32, u64)>,
}

impl WrittenAhead {
    /// The ticks added from the first timed packet on of the stream ffmpeg
    /// names `stream`. 0 for a stream the walk met no timed packet of
    pub(crate) fn added_at_first_of(&self, stream: u32) -> u64 {
        let mut added = self.added_at_first.iter();

        added
            .find(|(of, _)| *of == stream)
            .map_or(0, |(_, added)| *added)
    }
}

/// What a stream carries
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carries {
    Picture,
    Sound,
    /// Neither sound nor picture, as a DVD's subpictures
    Other,
}

/// The times of one stream so far, with the offset
#[derive(Debug, Default, Clone, Copy)]
struct StreamTimes {
    /// The latest decode time. A picture's packet that states a PTS alone
    /// states none
    decoded: Option<u64>,
    /// The latest PTS
    shown: Option<u64>,
}

/// A field of the clock in a header, by the place of its first byte in the
/// file
#[derive(Debug, Clone, Copy)]
enum ClockField {
    /// A PTS, a DTS or an MPEG-1 SCR: 33 bits in five bytes, with three
    /// markers (ISO/IEC 13818-1, 2.4.3.7, and ISO/IEC 11172-1, 2.4.3.2)
    Time(u64),
    /// An MPEG-2 SCR or an ESCR: a base of 33 bits and an extension of 9 in
    /// six bytes, with four markers (ISO/IEC 13818-1, 2.5.3.4)
    Reference(u64),
}

#[derive(Debug, Clone, Copy)]
enum UnitKind {
    /// A pack header whose SCR's markers hold
    Pack { scr: u64 },
    /// A PES packet of the stream that ffmpeg names `stream`
    Pes {
        stream: u32,
        carries: Carries,
        pts: Option<u64>,
        dts: Option<u64>,
    },
}

/// A pack header or a PES header that the walk read
#[derive(Debug, Clone, Copy)]
struct Unit {
    /// The place in the file of its start code
    at: u64,
    kind: UnitKind,
    fields: [Option<ClockField>; 3],
}

/// What the walk makes of the bytes at a start code
enum AtStartCode {
    /// A unit. The scan goes on at the place given
    Unit(Unit, u64),
    /// No unit that holds a field of the clock. The scan goes on at the place
    /// given
    Passed(u64),
    /// The bytes of the header are not all there yet
    Waits,
}

/// Why a read of a header's byte stopped
enum Stop {
    /// The header runs past its packet, or the file ends inside it
    Lost,
    /// The byte is not there yet
    Waits,
}

/// How far the walk looked past a pack whose SCR steps back
enum Looked {
    /// To the end of the window, which holds this many units after the pack
    Window(usize),
    /// Not far enough yet
    Waits,
    /// To the bound of the bytes held. The step does not count
    Bound,
}

/// The 33 bits of a time in the five bytes of `bytes` (ISO/IEC 13818-1,
/// 2.4.3.7). The markers are not read
fn time_in(bytes: &[u8]) -> u64 {
    let [b0, b1, b2, b3, b4] = [0, 1, 2, 3, 4].map(|at| u64::from(bytes[at]));

    (b0 >> 1 & 0x07) << 30 | (b1 << 7 | b2 >> 1) << 15 | (b3 << 7 | b4 >> 1)
}

/// Writes `time` into the five bytes of `bytes`. The four bits ahead of it
/// and its markers stay as they are
fn write_time_in(bytes: &mut [u8], time: u64) {
    bytes[0] = bytes[0] & 0xF1 | ((time >> 30 & 0x07) as u8) << 1;
    bytes[1] = (time >> 22) as u8;
    bytes[2] = bytes[2] & 0x01 | ((time >> 15 & 0x7F) as u8) << 1;
    bytes[3] = (time >> 7) as u8;
    bytes[4] = bytes[4] & 0x01 | ((time & 0x7F) as u8) << 1;
}

/// The base of 33 bits of a clock reference in the six bytes of `bytes`
/// (ISO/IEC 13818-1, 2.5.3.4)
fn reference_in(bytes: &[u8]) -> u64 {
    let [b0, b1, b2, b3, b4] = [0, 1, 2, 3, 4].map(|at| u64::from(bytes[at]));

    (b0 >> 3 & 0x07) << 30
        | (b0 & 0x03) << 28
        | b1 << 20
        | (b2 >> 3 & 0x1F) << 15
        | (b2 & 0x03) << 13
        | b3 << 5
        | (b4 >> 3 & 0x1F)
}

/// Writes `base` into the six bytes of a clock reference. The bits ahead of
/// it, its markers and its extension stay as they are
fn write_reference_in(bytes: &mut [u8], base: u64) {
    bytes[0] = bytes[0] & 0xC4 | ((base >> 30 & 0x07) as u8) << 3 | (base >> 28 & 0x03) as u8;
    bytes[1] = (base >> 20) as u8;
    bytes[2] = bytes[2] & 0x04 | ((base >> 15 & 0x1F) as u8) << 3 | (base >> 13 & 0x03) as u8;
    bytes[3] = (base >> 5) as u8;
    bytes[4] = bytes[4] & 0x07 | ((base & 0x1F) as u8) << 3;
}

/// Whether the four markers of the clock reference in `bytes` hold
fn reference_markers_hold(bytes: &[u8]) -> bool {
    bytes[0] & 0x04 != 0 && bytes[2] & 0x04 != 0 && bytes[4] & 0x04 != 0 && bytes[5] & 0x01 != 0
}

/// Whether the three markers of the time in `bytes` hold
fn time_markers_hold(bytes: &[u8]) -> bool {
    bytes[0] & 0x01 != 0 && bytes[2] & 0x01 != 0 && bytes[4] & 0x01 != 0
}

/// How far `later` lies after `earlier` on the clock, in ticks. A step of
/// half the period or more the other way is a step back
fn ticks_after(later: u64, earlier: u64) -> i64 {
    let ahead = later.wrapping_sub(earlier).wrapping_add(HALF_A_PERIOD) % CLOCK_PERIOD;

    ahead as i64 - HALF_A_PERIOD as i64
}

/// Whether `scr` lies below `before`, the SCR of the pack before it, by less
/// than half the clock's period. An SCR half a period or more below is the
/// clock's own wrap
fn lies_below(scr: u64, before: u64) -> bool {
    let below = before.wrapping_sub(scr) % CLOCK_PERIOD;

    below > 0 && below < HALF_A_PERIOD
}

/// What the stream that ffmpeg names `stream` carries. Under the first
/// private stream a DVD numbers AC-3, DTS, LPCM, MLP and E-AC-3 from 0x80 to
/// 0xCF, and its subpictures from 0x20 to 0x3F
fn carried_by(stream: u32) -> Carries {
    match stream {
        0x1E0..=0x1EF | EXTENDED_STREAMS => Carries::Picture,
        0x1C0..=0x1DF | 0x80..=0xCF => Carries::Sound,
        _ => Carries::Other,
    }
}

/// Whether a packet of a stream that carries `carries` steps back against
/// `times`, its stream's times so far. `pts` and `dts` are its times, with
/// the offset.
///
/// A decode time is a DTS. A packet of sound that states a PTS alone states
/// its decode time. Decode times rise, so one at or below the latest of its
/// stream steps back. A picture's packet that states a PTS alone states a
/// decode time only where the stream reorders no picture. It steps back
/// where it lies more than `REORDERED_AT_MOST` below the stream's latest
/// PTS. It steps back too where it lies at that PTS: no two pictures are
/// shown at one time
fn steps_back_against(times: &StreamTimes, carries: Carries, pts: u64, dts: Option<u64>) -> bool {
    match (carries, dts) {
        (Carries::Picture, None) => times.shown.is_some_and(|shown| {
            let after = ticks_after(pts, shown);
            after == 0 || after < -(REORDERED_AT_MOST as i64)
        }),
        _ => {
            let decoded = dts.unwrap_or(pts);
            times
                .decoded
                .is_some_and(|before| ticks_after(decoded, before) <= 0)
        }
    }
}

/// A program stream, with its clock written on ahead past each step back.
///
/// The walk reads the pack headers and the PES headers as ffmpeg's reader
/// does (`libavformat/mpeg.c`). It goes from one start code to the next. A
/// pack header is passed over, and its SCR read where its markers hold. A
/// PES packet of a stream is passed over by its length. Where its header
/// does not read, the scan goes on behind the start code. ffmpeg's reader
/// reads no SCR and no ESCR.
///
/// A pack whose SCR lies below the SCR of the pack before it, by less than
/// half the clock's period, may be a step back of the clock. Its window
/// ends at the first pack whose SCR lies more than 2 s after its own, or at
/// the first pack whose SCR lies below the SCR of the pack before it. The
/// step counts where a PES packet of sound or picture in the window steps
/// back against the times of its own stream (`steps_back_against`). Where
/// the step counts, an offset grows so that the earliest PTS of sound and
/// picture in the window lies 10 s after the latest PTS before the pack.
/// The growth is rounded up to a whole millisecond. From that pack on the
/// offset is added to every SCR, PTS, DTS and ESCR, modulo the clock's
/// period. Every other byte goes on as it is.
///
/// The walk holds the bytes from such a pack on until it knows whether the
/// step counts. Past `MOST_HELD_BYTES` the step does not count.
///
/// ffmpeg's stream takes the times as written in one run until they pass a
/// period of the clock past libavformat's reference of its wrap. Past it
/// ffmpeg's stream would take them a period earlier, and the feed stops
/// (`passes_the_clocks_period`)
pub(crate) struct StepsWrittenAhead {
    /// The bytes not yet given, from the place `held_at` of the file on
    held: Vec<u8>,
    held_at: u64,
    /// The place in the file up to which the bytes are given
    given_to: u64,
    /// The place in the file up to which the bytes are ready to be given
    ready_to: u64,
    /// The place in the file where the scan for the next start code goes on
    scan: u64,
    /// The units read, whose fields are not yet written
    units: VecDeque<Unit>,
    /// The ticks added to each time
    offset: u64,
    /// The latest SCR, as the file has it
    last_scr: Option<u64>,
    /// The latest PTS of sound and picture, with the offset
    latest: Option<u64>,
    /// The times so far of each stream of sound and picture, by ffmpeg's
    /// name of the stream
    streams: HashMap<u32, StreamTimes>,
    /// The streams whose first timed packet the walk met
    timed: Vec<u32>,
    /// The decode time of the file's first timed packet, as the file has it
    first_time: Option<u64>,
    /// `latest`, with a period of the clock for each wrap of the clock since
    /// the file's first time of sound or picture
    reach: u64,
    /// Whether the times written ahead passed a period of the clock past
    /// libavformat's reference of its wrap
    past_the_period: bool,
    /// What was written ahead since the last `take_written`
    written: WrittenAhead,
}

impl StepsWrittenAhead {
    pub(crate) fn new() -> StepsWrittenAhead {
        StepsWrittenAhead {
            held: Vec::new(),
            held_at: 0,
            given_to: 0,
            ready_to: 0,
            scan: 0,
            units: VecDeque::new(),
            offset: 0,
            last_scr: None,
            latest: None,
            streams: HashMap::new(),
            timed: Vec::new(),
            first_time: None,
            reach: 0,
            past_the_period: false,
            written: WrittenAhead::default(),
        }
    }

    /// Takes the file's next `bytes`. The bytes `ready` gave before are
    /// given
    pub(crate) fn take(&mut self, bytes: &[u8]) {
        self.give_the_ready();
        self.held.extend_from_slice(bytes);
        self.walk_on(false);
    }

    /// Takes the file's end. Every byte is ready then
    pub(crate) fn take_the_end(&mut self) {
        self.give_the_ready();
        self.walk_on(true);
    }

    /// The bytes that go on next, written ahead
    pub(crate) fn ready(&self) -> &[u8] {
        let from = (self.given_to - self.held_at) as usize;
        let to = (self.ready_to - self.held_at) as usize;

        &self.held[from..to]
    }

    /// What was written ahead since the last call. It is known before the
    /// bytes it holds for are ready
    pub(crate) fn take_written(&mut self) -> WrittenAhead {
        std::mem::take(&mut self.written)
    }

    /// Whether the times written ahead passed a period of the clock past
    /// libavformat's reference of its wrap. The reference lies 60 s below
    /// the file's first time, and at 0 where that is below 0
    /// (`update_wrap_reference`, `libavformat/demux.c`). Past it ffmpeg's
    /// stream takes the times a period earlier. It is told only where the
    /// walk added to the times
    pub(crate) fn passes_the_clocks_period(&self) -> bool {
        self.past_the_period
    }

    /// Drops the bytes `ready` gave. The bytes held move to the front once
    /// the bytes given take more room than they do
    fn give_the_ready(&mut self) {
        self.given_to = self.ready_to;
        let given = (self.given_to - self.held_at) as usize;
        if given > self.held.len() - given {
            self.held.drain(..given);
            self.held_at = self.given_to;
        }
    }

    /// The place in the file where the bytes held end
    fn held_to(&self) -> u64 {
        self.held_at + self.held.len() as u64
    }

    /// Reads the units of the bytes held, and writes the fields of each unit
    /// it can. The bytes ahead of the first unit not written are ready
    fn walk_on(&mut self, at_end: bool) {
        self.read_units(at_end);
        self.write_units(at_end);
        let unread = self.scan.min(self.held_to());
        self.ready_to = self.units.front().map_or(unread, |unit| unit.at);
    }

    /// Reads the units from the scan's place to the end of the bytes held
    fn read_units(&mut self, at_end: bool) {
        loop {
            let held_to = self.held_to();
            if self.scan >= held_to {
                return;
            }

            let from = (self.scan - self.held_at) as usize;
            let found = memmem::find(&self.held[from..], &START_CODE_PREFIX);
            let found = found.filter(|found| from + found + 3 < self.held.len());
            let Some(found) = found else {
                // the last three bytes may start a start code
                self.scan = match at_end {
                    true => held_to,
                    false => self.scan.max(held_to.saturating_sub(3)),
                };
                return;
            };
            let code = self.scan + found as u64;
            match self.unit_at(code, at_end) {
                AtStartCode::Unit(unit, next) => {
                    self.units.push_back(unit);
                    self.scan = next;
                }
                AtStartCode::Passed(next) => self.scan = next,
                AtStartCode::Waits => {
                    self.scan = code;
                    return;
                }
            }
        }
    }

    /// What the bytes at the start code at `code` are
    fn unit_at(&self, code: u64, at_end: bool) -> AtStartCode {
        let bytes = &self.held[(code - self.held_at) as usize..];
        let id = bytes[3];
        let passed = code + 4;
        let waits = match at_end {
            true => AtStartCode::Passed(passed),
            false => AtStartCode::Waits,
        };
        if id == PACK {
            return match pack_header(bytes) {
                Some(Some((scr, field))) => {
                    let unit = Unit {
                        at: code,
                        kind: UnitKind::Pack { scr },
                        fields: [Some(field.at(code)), None, None],
                    };
                    AtStartCode::Unit(unit, passed)
                }
                Some(None) => AtStartCode::Passed(passed),
                None => waits,
            };
        }

        let sound_picture_or_private =
            matches!(id, PRIVATE_STREAM_1 | 0xC0..=0xEF | EXTENDED_STREAM);
        if !sound_picture_or_private && !PASSED_BY_THEIR_LENGTH.contains(&id) {
            return AtStartCode::Passed(passed);
        }

        let Some(length) = bytes.get(4..6) else {
            return waits;
        };
        let end = code + 6 + u64::from(u16::from_be_bytes([length[0], length[1]]));
        if !sound_picture_or_private {
            return AtStartCode::Passed(end);
        }

        match pes_header(bytes, id, at_end) {
            Ok(Some(pes)) => {
                let fields = pes.fields.map(|field| field.map(|field| field.at(code)));
                let unit = Unit {
                    at: code,
                    kind: UnitKind::Pes {
                        stream: pes.stream,
                        carries: carried_by(pes.stream),
                        pts: pes.pts,
                        dts: pes.dts,
                    },
                    fields,
                };
                AtStartCode::Unit(unit, end)
            }
            Ok(None) => AtStartCode::Passed(end),
            Err(PesStop::Lost) => AtStartCode::Passed(passed),
            Err(PesStop::PassedAt(at)) => AtStartCode::Passed(code + at as u64),
            Err(PesStop::Waits) => AtStartCode::Waits,
        }
    }

    /// Writes the fields of the units read, in their order. At a pack whose
    /// SCR steps back it waits for the window past it first
    fn write_units(&mut self, at_end: bool) {
        while let Some(&unit) = self.units.front() {
            if let UnitKind::Pack { scr } = unit.kind {
                if self.may_step_back_at(scr) {
                    match self.look_past(&unit, scr, at_end) {
                        Looked::Window(units) => self.write_ahead_where_the_step_counts(units),
                        Looked::Waits => return,
                        Looked::Bound => {}
                    }
                }

                self.last_scr = Some(scr);
            }

            self.units.pop_front();
            self.note_times_of(&unit);
            self.write_fields_of(&unit);
        }
    }

    /// Whether the clock may step back at a pack whose SCR is `scr`. It does
    /// where `scr` lies below the latest SCR, and a time of sound or picture
    /// lies ahead of it
    fn may_step_back_at(&self, scr: u64) -> bool {
        let below = self.last_scr.is_some_and(|last| lies_below(scr, last));

        below && self.latest.is_some()
    }

    /// How far the units read reach past `pack`, whose SCR is `scr`. The
    /// window past it ends at the first pack whose SCR lies more than 2 s
    /// after `scr`, at the first pack whose SCR lies below the SCR of the
    /// pack before it, or at the file's end. A window that ends
    /// `MOST_HELD_BYTES` or more past the pack reaches the bound. That holds
    /// however the file's bytes come
    fn look_past(&self, pack: &Unit, scr: u64, at_end: bool) -> Looked {
        let bound = pack.at + MOST_HELD_BYTES;
        let mut past = self.units.iter().skip(1);
        let mut before = scr;
        let ends = past.position(|unit| match unit.kind {
            UnitKind::Pack { scr: later } => {
                let ends = ticks_after(later, scr) > LOOKED_AT_PAST_A_STEP as i64
                    || lies_below(later, before);
                before = later;
                ends
            }
            UnitKind::Pes { .. } => false,
        });

        match ends {
            Some(units) if self.units[units + 1].at >= bound => Looked::Bound,
            Some(units) => Looked::Window(units),
            // each unit that starts ahead of the scan's place is read
            None if self.scan >= bound => Looked::Bound,
            None if at_end => Looked::Window(self.units.len() - 1),
            None => Looked::Waits,
        }
    }

    /// Takes the window of the `units` after the pack that leads the units
    /// read. Where a packet of sound or picture in it steps back against its
    /// stream's times, the offset grows so that the window's earliest time
    /// lies 10 s after the latest time
    fn write_ahead_where_the_step_counts(&mut self, units: usize) {
        let mut earliest: Option<u64> = None;
        let mut stepped_back = false;
        for unit in self.units.iter().skip(1).take(units) {
            let UnitKind::Pes {
                stream,
                carries,
                pts: Some(pts),
                dts,
            } = unit.kind
            else {
                continue;
            };
            if carries == Carries::Other {
                continue;
            }

            let shown = (pts + self.offset) % CLOCK_PERIOD;
            if earliest.is_none_or(|earliest| ticks_after(shown, earliest) < 0) {
                earliest = Some(shown);
            }

            let decoded = dts.map(|dts| (dts + self.offset) % CLOCK_PERIOD);
            let times = self.streams.get(&stream);
            stepped_back |=
                times.is_some_and(|times| steps_back_against(times, carries, shown, decoded));
        }

        let (Some(earliest), Some(latest)) = (earliest, self.latest) else {
            return;
        };
        if !stepped_back {
            return;
        }

        let added = ticks_after(latest, earliest) + WRITTEN_PAST_THE_LATEST as i64;
        let Ok(added) = u64::try_from(added) else {
            return;
        };
        let added = added.div_ceil(TICKS_PER_MILLISECOND) * TICKS_PER_MILLISECOND;
        self.offset = (self.offset + added) % CLOCK_PERIOD;
        self.written.steps.push(StepBack {
            latest,
            resumes: (earliest + added) % CLOCK_PERIOD,
            added,
        });
    }

    /// Takes the times of `unit`, where it is a timed PES packet. The
    /// offset of a stream's first timed packet is written down
    fn note_times_of(&mut self, unit: &Unit) {
        let UnitKind::Pes {
            stream,
            carries,
            pts: Some(pts),
            dts,
        } = unit.kind
        else {
            return;
        };
        if !self.timed.contains(&stream) {
            self.timed.push(stream);
            self.written.added_at_first.push((stream, self.offset));
        }

        if self.first_time.is_none() {
            self.first_time = Some(dts.unwrap_or(pts));
        }

        if carries == Carries::Other {
            return;
        }

        let shown = (pts + self.offset) % CLOCK_PERIOD;
        let times = self.streams.entry(stream).or_default();
        if carries == Carries::Sound || dts.is_some() {
            times.decoded = Some((dts.unwrap_or(pts) + self.offset) % CLOCK_PERIOD);
        }

        if times
            .shown
            .is_none_or(|before| ticks_after(shown, before) > 0)
        {
            times.shown = Some(shown);
        }

        match self.latest {
            None => self.reach = shown,
            Some(latest) => {
                let ahead = ticks_after(shown, latest);
                if ahead <= 0 {
                    return;
                }

                self.reach += ahead as u64;
            }
        }

        self.latest = Some(shown);
        // libavformat's reference lies 60 s below the first time, and is no
        // lower than 0
        let first = self.first_time.unwrap_or_default();
        let reference = first.saturating_sub(WRAP_REFERENCE_BELOW_THE_FIRST_TIME);
        self.past_the_period |= self.offset != 0 && self.reach >= CLOCK_PERIOD + reference;
    }

    /// Adds the offset to each field of `unit`
    fn write_fields_of(&mut self, unit: &Unit) {
        if self.offset == 0 {
            return;
        }

        for field in unit.fields.into_iter().flatten() {
            match field {
                ClockField::Time(at) => {
                    let at = (at - self.held_at) as usize;
                    let bytes = &mut self.held[at..at + 5];
                    write_time_in(bytes, (time_in(bytes) + self.offset) % CLOCK_PERIOD);
                }
                ClockField::Reference(at) => {
                    let at = (at - self.held_at) as usize;
                    let bytes = &mut self.held[at..at + 6];
                    let base = (reference_in(bytes) + self.offset) % CLOCK_PERIOD;
                    write_reference_in(bytes, base);
                }
            }
        }
    }
}

/// A field of the clock, by its place in its header
#[derive(Debug, Clone, Copy)]
enum FieldInHeader {
    Time(usize),
    Reference(usize),
}

impl FieldInHeader {
    /// The field in the header whose start code lies at `code` in the file
    fn at(self, code: u64) -> ClockField {
        match self {
            FieldInHeader::Time(at) => ClockField::Time(code + at as u64),
            FieldInHeader::Reference(at) => ClockField::Reference(code + at as u64),
        }
    }
}

/// The SCR of the pack header that `bytes` start with, and its field.
/// `Some(None)` where the pack states none whose markers hold. `None` where
/// the bytes end before the SCR does.
///
/// An MPEG-2 pack header starts '01' after its start code (ISO/IEC 13818-1,
/// 2.5.3.3), and an MPEG-1 pack header '0010' (ISO/IEC 11172-1, 2.4.3.2)
fn pack_header(bytes: &[u8]) -> Option<Option<(u64, FieldInHeader)>> {
    let form = *bytes.get(4)?;
    if form & 0xC0 == 0x40 {
        let field = bytes.get(4..10)?;
        let scr = reference_markers_hold(field).then(|| reference_in(field));
        return Some(scr.map(|scr| (scr, FieldInHeader::Reference(4))));
    }

    if form & 0xF0 == 0x20 {
        let field = bytes.get(4..9)?;
        let scr = time_markers_hold(field).then(|| time_in(field));
        return Some(scr.map(|scr| (scr, FieldInHeader::Time(4))));
    }

    Some(None)
}

/// The fields of a PES header
struct PesHeader {
    /// ffmpeg's name of the packet's stream
    stream: u32,
    pts: Option<u64>,
    dts: Option<u64>,
    fields: [Option<FieldInHeader>; 3],
}

/// Why the read of a PES header stopped
enum PesStop {
    /// The header does not read. ffmpeg's reader scans on behind the start
    /// code
    Lost,
    /// The header does not read. ffmpeg's reader scans on from this place in
    /// the packet
    PassedAt(usize),
    Waits,
}

impl From<Stop> for PesStop {
    fn from(stop: Stop) -> PesStop {
        match stop {
            Stop::Lost => PesStop::Lost,
            Stop::Waits => PesStop::Waits,
        }
    }
}

/// The header of the PES packet of `stream_id` `id` that `bytes` start
/// with. `None` for a packet of the first private stream without a payload.
/// ffmpeg's reader refuses such a packet, and reads no time of it. Where the
/// bytes end inside the header, the read waits for more, but `at_end`.
///
/// An MPEG-1 header holds up to 16 stuffing bytes, the STD buffer's size
/// behind '01', then '0010' and a PTS, '0011' and a PTS and a DTS, or
/// 0x0F (ISO/IEC 11172-1, 2.4.3.3). ffmpeg's reader takes any number of
/// stuffing bytes.
///
/// An MPEG-2 header starts '10'. Its second flags byte starts with the
/// PTS_DTS_flags and the ESCR_flag, and the header's length follows. The
/// PTS, the DTS and the ESCR follow in that order (ISO/IEC 13818-1,
/// 2.4.3.7). ffmpeg's reader takes a DTS only behind a PTS.
///
/// Under the first private stream the payload's first byte is the
/// sub-stream. ffmpeg names a packet of another stream by its `stream_id`
/// with 0x100 added
fn pes_header(bytes: &[u8], id: u8, at_end: bool) -> Result<Option<PesHeader>, PesStop> {
    let length = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let packet_end = 6 + length;
    let byte = |at: usize| match (at < packet_end, bytes.get(at)) {
        (false, _) => Err(Stop::Lost),
        (true, Some(byte)) => Ok(*byte),
        (true, None) if at_end => Err(Stop::Lost),
        (true, None) => Err(Stop::Waits),
    };
    let reach = |at: usize| byte(at).map(|_| ());
    let time = |at: usize| -> Result<u64, Stop> {
        reach(at + 4)?;
        Ok(time_in(&bytes[at..at + 5]))
    };

    let mut at = 6;
    let mut first = byte(at)?;
    while first == 0xFF {
        at += 1;
        first = byte(at)?;
    }

    at += 1;
    if first & 0xC0 == 0x40 {
        first = byte(at + 1)?;
        at += 2;
    }

    let mut header = PesHeader {
        stream: 0x100 | u32::from(id),
        pts: None,
        dts: None,
        fields: [None; 3],
    };
    let payload = if first & 0xE0 == 0x20 {
        let pts_at = at - 1;
        header.pts = Some(time(pts_at)?);
        header.fields[0] = Some(FieldInHeader::Time(pts_at));
        match first & 0x10 != 0 {
            true => {
                header.dts = Some(time(pts_at + 5)?);
                header.fields[1] = Some(FieldInHeader::Time(pts_at + 5));
                pts_at + 10
            }
            false => pts_at + 5,
        }
    } else if first & 0xC0 == 0x80 {
        let flags = byte(at)?;
        let header_length = usize::from(byte(at + 1)?);
        let fields_at = at + 2;
        let payload = fields_at + header_length;
        if payload > packet_end {
            return Err(PesStop::Lost);
        }

        let times = match flags >> 6 {
            0b10 => 1,
            0b11 => 2,
            _ => 0,
        };
        if 5 * times > header_length {
            return Err(PesStop::Lost);
        }

        if times > 0 {
            header.pts = Some(time(fields_at)?);
            header.fields[0] = Some(FieldInHeader::Time(fields_at));
        }

        if times > 1 {
            header.dts = Some(time(fields_at + 5)?);
            header.fields[1] = Some(FieldInHeader::Time(fields_at + 5));
        }

        let escr_at = fields_at + 5 * times;
        if flags & 0x20 != 0 && escr_at + 6 <= payload {
            reach(escr_at + 5)?;
            let escr = &bytes[escr_at..escr_at + 6];
            if reference_markers_hold(escr) {
                header.fields[2] = Some(FieldInHeader::Reference(escr_at));
            }
        }

        payload
    } else if first == 0x0F {
        at
    } else {
        return Err(PesStop::PassedAt(at));
    };

    if id == PRIVATE_STREAM_1 {
        if payload >= packet_end {
            return Ok(None);
        }

        let sub_stream = byte(payload)?;
        let raw_ac3 =
            sub_stream == RAW_AC3 && payload + 1 < packet_end && byte(payload + 1)? == 0x77;
        header.stream = match raw_ac3 {
            true => 0x80,
            false => u32::from(sub_stream),
        };
    }

    Ok(Some(header))
}

/// Writes the program stream that `file` holds to `stdin`, with its clock
/// written on ahead past each step back (`StepsWrittenAhead`). What is
/// written ahead goes into `written` before ffmpeg can read its bytes.
/// `stdin` is closed at the file's end.
///
/// Fails where the file cannot be read, and where the times written ahead
/// pass the clock's period. The reason is worded. A write that fails ends
/// the feed: ffmpeg has stopped reading, and its own log says why
pub(crate) fn feed_with_steps_written_ahead(
    mut file: impl Read,
    mut stdin: impl Write,
    written: &Mutex<WrittenAhead>,
) -> Result<(), String> {
    let mut walk = StepsWrittenAhead::new();
    let mut read = vec![0; FED_AT_A_TIME];
    loop {
        let count = match file.read(&mut read) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("the source could not be read: {error}")),
        };
        match count {
            0 => walk.take_the_end(),
            count => walk.take(&read[..count]),
        }

        let new = walk.take_written();
        if new != WrittenAhead::default() {
            let mut written = written.lock().unwrap_or_else(PoisonError::into_inner);
            written.steps.extend(new.steps);
            written.added_at_first.extend(new.added_at_first);
        }

        if walk.passes_the_clocks_period() {
            return Err(PAST_THE_PERIOD.to_owned());
        }

        if stdin.write_all(walk.ready()).is_err() || count == 0 {
            return Ok(());
        }
    }
}
