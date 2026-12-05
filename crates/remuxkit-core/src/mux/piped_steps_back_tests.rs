//! A program stream's clock written on ahead past each step back. Each test
//! builds a stream by hand, pack by pack, and the stream it expects: the
//! same bytes, with each SCR, PTS, DTS and ESCR from a step on later by the
//! ticks the rule adds there.
//!
//! The rule: a pack whose SCR lies below the one before it, by less than
//! half the clock's period, opens a window. The window ends at the first
//! pack whose SCR lies more than 2 s after its own, or below the SCR of the
//! pack before it. The step counts where a PES packet of sound or picture
//! in the window steps back against its own stream. A DTS, or a PTS of
//! sound, steps back where it lies at or below the latest decode time of
//! its stream. A picture's PTS without a DTS steps back where it lies at
//! the latest PTS of its stream, or more than 1 s below it. The earliest
//! PTS of sound and picture in the window is then written 10 s after the
//! latest PTS ahead of the pack, rounded up to a whole millisecond.
//!
//! Each stream is written whole, and a byte at a time, and both give the
//! same bytes

use std::io::{self, Cursor, Read, Write};
use std::sync::Mutex;

use super::piped_steps_back::{
    MOST_HELD_BYTES, StepBack, StepsWrittenAhead, WrittenAhead, feed_with_steps_written_ahead,
};

/// The period of the clock: 2^33 ticks of 90 kHz
const PERIOD: u64 = 1 << 33;

/// The ticks of 90 kHz of `millis` milliseconds
fn ms(millis: u64) -> u64 {
    millis * 90
}

/// What the tests build a program stream of. Times are in ticks of 90 kHz
#[derive(Debug, Clone)]
enum Part {
    /// An MPEG-2 pack header with this SCR (ISO/IEC 13818-1, 2.5.3.3)
    Pack(u64),
    /// An MPEG-1 pack header with this SCR (ISO/IEC 11172-1, 2.4.3.2)
    Mpeg1Pack(u64),
    /// An MPEG-2 PES packet of `stream_id` `id` (ISO/IEC 13818-1, 2.4.3.7).
    /// Under the first private stream its payload starts with `sub`
    Pes {
        id: u8,
        sub: Option<u8>,
        pts: Option<u64>,
        dts: Option<u64>,
        escr: Option<u64>,
    },
    /// An MPEG-1 PES packet (ISO/IEC 11172-1, 2.4.3.3), with `stuffing`
    /// bytes and the STD buffer's size where `std` is set
    Mpeg1Pes {
        id: u8,
        stuffing: usize,
        std: bool,
        pts: Option<u64>,
        dts: Option<u64>,
    },
    /// An MPEG-2 pack header with this SCR and an SCR extension
    ExtendedPack { scr: u64, extension: u16 },
    /// A picture's MPEG-2 PES packet that states an ESCR alone, with an
    /// extension
    Escr { escr: u64, extension: u16 },
    /// An MPEG audio PES packet at this PTS, whose middle marker does not
    /// hold
    Unmarked(u64),
    /// Padding: a packet of the padding stream of `length` bytes
    Padding(usize),
    /// Bytes as they are
    Bytes(Vec<u8>),
}

/// A picture's PES packet at `pts`, decoded at `dts`
fn picture(pts: u64, dts: Option<u64>) -> Part {
    Part::Pes {
        id: 0xE0,
        sub: None,
        pts: Some(pts),
        dts,
        escr: None,
    }
}

/// An MPEG audio PES packet at `pts`
fn sound(pts: u64) -> Part {
    Part::Pes {
        id: 0xC0,
        sub: None,
        pts: Some(pts),
        dts: None,
        escr: None,
    }
}

/// A PES packet of the first private stream's sub-stream `sub` at `pts`: a
/// DVD's AC-3 at 0x80, its first subpictures at 0x20
fn private(sub: u8, pts: u64) -> Part {
    Part::Pes {
        id: 0xBD,
        sub: Some(sub),
        pts: Some(pts),
        dts: None,
        escr: None,
    }
}

/// The five bytes of `time` behind the four bits `prefix`, with its three
/// markers (ISO/IEC 13818-1, 2.4.3.7)
fn time_field(prefix: u8, time: u64) -> [u8; 5] {
    let time = time % PERIOD;

    [
        prefix << 4 | (time >> 29 & 0x0E) as u8 | 1,
        (time >> 22) as u8,
        (time >> 14 & 0xFE) as u8 | 1,
        (time >> 7) as u8,
        (time << 1 & 0xFE) as u8 | 1,
    ]
}

/// The six bytes of a clock reference of base `base` and extension
/// `extension` behind the two bits `top`, with its four markers (ISO/IEC
/// 13818-1, 2.5.3.4)
fn reference_field(top: u8, base: u64, extension: u16) -> [u8; 6] {
    let base = base % PERIOD;

    [
        top << 6 | (base >> 27 & 0x38) as u8 | 0x04 | (base >> 28 & 0x03) as u8,
        (base >> 20) as u8,
        (base >> 12 & 0xF8) as u8 | 0x04 | (base >> 13 & 0x03) as u8,
        (base >> 5) as u8,
        (base << 3 & 0xF8) as u8 | 0x04 | (extension >> 7 & 0x03) as u8,
        (extension << 1 & 0xFE) as u8 | 0x01,
    ]
}

/// Bytes of a payload that hold no start code
fn payload(length: usize) -> Vec<u8> {
    vec![0xAA; length]
}

/// `body` behind the start code of `id` and the length of what follows it
fn packet(id: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 1, id];
    out.extend((body.len() as u16).to_be_bytes());
    out.extend(body);

    out
}

/// The bytes of `parts`
fn stream(parts: &[Part]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Pack(scr) => {
                out.extend([0, 0, 1, 0xBA]);
                out.extend(reference_field(0b01, *scr, 0));
                // the rate of a DVD in units of 50 bytes, two markers, and
                // no stuffing
                out.extend([0x01, 0x89, 0xC3, 0xF8]);
            }
            Part::ExtendedPack { scr, extension } => {
                out.extend([0, 0, 1, 0xBA]);
                out.extend(reference_field(0b01, *scr, *extension));
                out.extend([0x01, 0x89, 0xC3, 0xF8]);
            }
            Part::Escr { escr, extension } => {
                let mut body = vec![0x81, 0x20, 6];
                body.extend(reference_field(0b11, *escr, *extension));
                body.extend(payload(40));
                out.extend(packet(0xE0, &body));
            }
            Part::Unmarked(pts) => {
                let mut body = vec![0x81, 0x80, 5];
                let mut time = time_field(0b0010, *pts);
                time[2] &= 0xFE;
                body.extend(time);
                body.extend(payload(40));
                out.extend(packet(0xC0, &body));
            }
            Part::Mpeg1Pack(scr) => {
                out.extend([0, 0, 1, 0xBA]);
                out.extend(time_field(0b0010, *scr));
                // a marker, the rate in 22 bits and a marker
                out.extend([0x80, 0x0D, 0x05]);
            }
            Part::Pes {
                id,
                sub,
                pts,
                dts,
                escr,
            } => {
                let mut fields = Vec::new();
                match (pts, dts) {
                    (Some(pts), Some(dts)) => {
                        fields.extend(time_field(0b0011, *pts));
                        fields.extend(time_field(0b0001, *dts));
                    }
                    (Some(pts), None) => fields.extend(time_field(0b0010, *pts)),
                    _ => {}
                }

                if let Some(escr) = escr {
                    fields.extend(reference_field(0b11, *escr, 0));
                }

                let times = u8::from(pts.is_some()) << 7 | u8::from(dts.is_some()) << 6;
                let flags = times | u8::from(escr.is_some()) << 5;
                let mut body = vec![0x81, flags, fields.len() as u8];
                body.extend(fields);
                body.extend(sub);
                body.extend(payload(40));
                out.extend(packet(*id, &body));
            }
            Part::Mpeg1Pes {
                id,
                stuffing,
                std,
                pts,
                dts,
            } => {
                let mut body = vec![0xFF; *stuffing];
                if *std {
                    // '01', the scale and the size of the STD buffer
                    body.extend([0x60, 0x2E]);
                }

                match (pts, dts) {
                    (Some(pts), Some(dts)) => {
                        body.extend(time_field(0b0011, *pts));
                        body.extend(time_field(0b0001, *dts));
                    }
                    (Some(pts), None) => body.extend(time_field(0b0010, *pts)),
                    _ => body.push(0x0F),
                }

                body.extend(payload(40));
                out.extend(packet(*id, &body));
            }
            Part::Padding(length) => out.extend(packet(0xBE, &vec![0xFF; *length])),
            Part::Bytes(bytes) => out.extend(bytes),
        }
    }

    out
}

/// `parts`, with each time of the parts from `from` on `ticks` later
fn moved(parts: &[Part], from: usize, ticks: u64) -> Vec<Part> {
    let later = |time: &Option<u64>| time.map(|time| (time + ticks) % PERIOD);
    let move_part = |part: &Part| match part {
        Part::Pack(scr) => Part::Pack((scr + ticks) % PERIOD),
        Part::Mpeg1Pack(scr) => Part::Mpeg1Pack((scr + ticks) % PERIOD),
        Part::ExtendedPack { scr, extension } => Part::ExtendedPack {
            scr: (scr + ticks) % PERIOD,
            extension: *extension,
        },
        Part::Escr { escr, extension } => Part::Escr {
            escr: (escr + ticks) % PERIOD,
            extension: *extension,
        },
        Part::Unmarked(pts) => Part::Unmarked((pts + ticks) % PERIOD),
        Part::Pes {
            id,
            sub,
            pts,
            dts,
            escr,
        } => Part::Pes {
            id: *id,
            sub: *sub,
            pts: later(pts),
            dts: later(dts),
            escr: later(escr),
        },
        Part::Mpeg1Pes {
            id,
            stuffing,
            std,
            pts,
            dts,
        } => Part::Mpeg1Pes {
            id: *id,
            stuffing: *stuffing,
            std: *std,
            pts: later(pts),
            dts: later(dts),
        },
        other => other.clone(),
    };
    let (ahead, after) = parts.split_at(from);

    ahead
        .iter()
        .cloned()
        .chain(after.iter().map(move_part))
        .collect()
}

/// `bytes` written ahead, fed `at_a_time` bytes at a time, and the steps
/// back the walk wrote
fn written_ahead(bytes: &[u8], at_a_time: usize) -> (Vec<u8>, Vec<StepBack>) {
    let mut walk = StepsWrittenAhead::new();
    let mut out = Vec::new();
    let mut steps = Vec::new();
    for chunk in bytes.chunks(at_a_time) {
        walk.take(chunk);
        steps.extend(walk.take_written().steps);
        out.extend(walk.ready());
    }

    walk.take_the_end();
    steps.extend(walk.take_written().steps);
    out.extend(walk.ready());

    (out, steps)
}

/// The 33 bits of the time in the five bytes at `at` of `bytes`
fn time_at(bytes: &[u8], at: usize) -> u64 {
    let byte = |nth: usize| u64::from(bytes[at + nth]);

    (byte(0) >> 1 & 0x07) << 30
        | (byte(1) << 7 | byte(2) >> 1) << 15
        | (byte(3) << 7 | byte(4) >> 1)
}

/// The base of 33 bits of the clock reference in the six bytes at `at` of
/// `bytes`
fn reference_at(bytes: &[u8], at: usize) -> u64 {
    let byte = |nth: usize| u64::from(bytes[at + nth]);

    (byte(0) >> 3 & 0x07) << 30
        | (byte(0) & 0x03) << 28
        | byte(1) << 20
        | (byte(2) >> 3) << 15
        | (byte(2) & 0x03) << 13
        | byte(3) << 5
        | byte(4) >> 3
}

/// Writes `input` ahead whole and a byte at a time. Both give the bytes of
/// `expected`. Gives the steps back written
fn assert_written_as(input: &[Part], expected: &[Part]) -> Vec<StepBack> {
    let bytes = stream(input);
    let (whole, steps) = written_ahead(&bytes, bytes.len().max(1));
    let (byte_by_byte, steps_by_byte) = written_ahead(&bytes, 1);
    let expected = stream(expected);

    assert_eq!(whole.len(), expected.len());
    let differs = whole
        .iter()
        .zip(&expected)
        .position(|(out, expected)| out != expected);
    assert_eq!(differs, None, "the first byte that differs");
    assert!(byte_by_byte == whole, "fed a byte at a time");
    assert_eq!(steps_by_byte, steps);

    steps
}

/// Two parts of picture and sound. The first runs from 1 s of the clock.
/// The second starts with a pack whose SCR lies at 0.5 s, and the picture's
/// decode time there lies below its latest
fn two_parts() -> Vec<Part> {
    vec![
        Part::Pack(ms(1000)),
        picture(ms(1200), Some(ms(1100))),
        Part::Pack(ms(1040)),
        sound(ms(1150)),
        Part::Pack(ms(1080)),
        picture(ms(1240), None),
        Part::Pack(ms(500)),
        picture(ms(700), Some(ms(600))),
        Part::Pack(ms(540)),
        sound(ms(650)),
        Part::Pack(ms(580)),
        picture(ms(740), None),
    ]
}

/// The latest time ahead of the step is the picture's at 1,240 ms. The
/// earliest after it is the sound's at 650 ms. So from the step's pack on
/// each field is 1,240 less 650 ms, and 10 s, later: 10,590 ms. The pack
/// header at the step starts 209 bytes in, and the next picture's PTS and
/// DTS 9 and 14 bytes into its PES packet
#[test]
fn a_step_back_that_counts_puts_the_earliest_time_after_it_10_s_past_the_latest() {
    let parts = two_parts();

    let steps = assert_written_as(&parts, &moved(&parts, 6, ms(10_590)));

    let step = StepBack {
        latest: ms(1240),
        resumes: ms(11_240),
        added: ms(10_590),
    };
    assert_eq!(steps, [step]);
    let (out, _) = written_ahead(&stream(&parts), 1 << 16);
    assert_eq!(out[209..213], [0, 0, 1, 0xBA]);
    assert_eq!(reference_at(&out, 213), ms(11_090));
    assert_eq!(time_at(&out, 223 + 9), ms(11_290));
    assert_eq!(time_at(&out, 223 + 14), ms(11_190));
}

/// The earliest time after the step is 650 ms and one tick. 1,240 ms less
/// that, and 10 s, is 953,099 ticks, which is no whole millisecond. Rounded
/// up to one it is 953,100 ticks: 10,590 ms
#[test]
fn the_ticks_added_are_rounded_up_to_a_whole_millisecond() {
    let mut parts = two_parts();
    parts[9] = sound(ms(650) + 1);

    let steps = assert_written_as(&parts, &moved(&parts, 6, ms(10_590)));

    assert_eq!(steps[0].added, ms(10_590));
    assert_eq!(steps[0].resumes, ms(11_240) + 1);
}

/// An SCR that steps back while every stream's times run on is no step of
/// the clock. Nothing changes: one SCR 0.2 s lower from the middle on, or
/// one pack's SCR at 0
#[test]
fn an_scr_that_steps_back_while_the_times_run_on_changes_nothing() {
    let lower_from_the_middle = vec![
        Part::Pack(ms(1000)),
        picture(ms(1200), Some(ms(1100))),
        Part::Pack(ms(1040)),
        sound(ms(1150)),
        Part::Pack(ms(840)),
        picture(ms(1280), Some(ms(1240))),
        Part::Pack(ms(880)),
        sound(ms(1182)),
    ];
    let one_at_0 = vec![
        Part::Pack(ms(1000)),
        picture(ms(1200), Some(ms(1100))),
        Part::Pack(0),
        sound(ms(1150)),
        Part::Pack(ms(1080)),
        picture(ms(1280), Some(ms(1240))),
    ];

    for parts in [lower_from_the_middle, one_at_0] {
        assert_eq!(assert_written_as(&parts, &parts), []);
    }
}

/// A step back of a subpicture's time is no step of the clock. The sound
/// and the picture run on past the SCR's step
#[test]
fn a_subpicture_that_steps_back_does_not_count() {
    let parts = vec![
        Part::Pack(ms(1000)),
        picture(ms(1200), Some(ms(1100))),
        private(0x20, ms(1300)),
        Part::Pack(ms(500)),
        private(0x20, ms(700)),
        sound(ms(1250)),
        picture(ms(1240), Some(ms(1140))),
    ];

    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// A DVD's AC-3 under the first private stream counts. Its decode time
/// steps back from 1,250 to 600 ms. The picture after the step comes 2 s
/// of SCR on, and lies outside the window. So the earliest time is the
/// AC-3's: 1,250 less 600 ms, and 10 s
#[test]
fn a_dvds_ac3_that_steps_back_counts_and_the_window_ends_2_s_past_the_step() {
    let parts = vec![
        Part::Pack(ms(1000)),
        private(0x80, ms(1250)),
        Part::Pack(ms(500)),
        private(0x80, ms(600)),
        Part::Pack(ms(2501)),
        picture(ms(400), None),
    ];

    let steps = assert_written_as(&parts, &moved(&parts, 2, ms(10_650)));

    assert_eq!(steps[0].resumes, ms(11_250));
}

/// Each form of header the standards have, around a step: an MPEG-2 pack
/// and an MPEG-1 pack, MPEG-2 PES headers with a PTS, with a PTS and a DTS,
/// with neither, and with an ESCR, and MPEG-1 PES headers with stuffing,
/// the STD buffer's size, a PTS, a PTS and a DTS, and neither. Each time
/// after the step moves, and nothing else
#[test]
fn every_form_of_header_moves_its_times_and_nothing_else() {
    let mpeg1 = |stuffing, std, pts, dts| Part::Mpeg1Pes {
        id: 0xC0,
        stuffing,
        std,
        pts,
        dts,
    };
    let parts = vec![
        Part::Mpeg1Pack(ms(1000)),
        mpeg1(2, true, Some(ms(1200)), None),
        Part::Pack(ms(1010)),
        Part::Pes {
            id: 0xE0,
            sub: None,
            pts: Some(ms(1300)),
            dts: Some(ms(1220)),
            escr: Some(ms(1005)),
        },
        Part::Mpeg1Pack(ms(400)),
        mpeg1(0, true, Some(ms(500)), Some(ms(480))),
        mpeg1(16, false, None, None),
        mpeg1(0, false, Some(ms(520)), None),
        Part::Pack(ms(410)),
        Part::Pes {
            id: 0xE0,
            sub: None,
            pts: None,
            dts: None,
            escr: Some(ms(405)),
        },
        Part::Pes {
            id: 0xE0,
            sub: None,
            pts: Some(ms(600)),
            dts: None,
            escr: None,
        },
    ];

    // 1,300 less 500 ms, and 10 s
    let steps = assert_written_as(&parts, &moved(&parts, 4, ms(10_800)));

    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].resumes, ms(11_300));
}

/// Two steps: each moves what follows it, and the second adds to the
/// first. The second part runs past 2 s of SCR after the first step, to a
/// picture at 2,800 ms: 13,390 ms as written. The third part's earliest
/// time is 150 ms, 10,740 ms as written. The second step adds 13,390 less
/// 10,740 ms, and 10 s
#[test]
fn a_second_step_adds_to_the_first() {
    let mut parts = two_parts();
    parts.extend([
        Part::Pack(ms(2600)),
        picture(ms(2800), None),
        Part::Pack(ms(100)),
        picture(ms(200), Some(ms(160))),
        Part::Pack(ms(140)),
        sound(ms(150)),
    ]);
    let once = moved(&parts, 6, ms(10_590));

    let steps = assert_written_as(&parts, &moved(&once, 14, ms(12_650)));

    assert_eq!(steps.len(), 2);
    assert_eq!(steps[1].latest, ms(13_390));
    assert_eq!(steps[1].resumes, ms(23_390));
}

/// The clock's own wrap: the SCR goes from just below 2^33 ticks to just
/// above 0, and the times run on past the wrap. That is no step back
#[test]
fn the_clocks_own_wrap_is_no_step_back() {
    let near_the_wrap = PERIOD - ms(100);
    let parts = vec![
        Part::Pack(near_the_wrap),
        picture(near_the_wrap + ms(80), Some(near_the_wrap + ms(40))),
        Part::Pack(ms(20)),
        sound(ms(70)),
        picture(ms(140), Some(ms(100))),
    ];

    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// A step back whose times as written run past the clock's wrap: they are
/// written modulo 2^33 ticks. The first part lies 2 s below the wrap
#[test]
fn times_written_past_the_wrap_go_on_from_0() {
    let start = PERIOD - ms(2000);
    let parts = vec![
        Part::Pack(start),
        picture(start + ms(200), Some(start + ms(100))),
        Part::Pack(start + ms(40)),
        sound(start + ms(150)),
        Part::Pack(start - ms(500)),
        picture(start - ms(300), Some(start - ms(400))),
        sound(start - ms(350)),
    ];

    // 200 ms less -350 ms, and 10 s
    let steps = assert_written_as(&parts, &moved(&parts, 4, ms(10_550)));

    assert_eq!(steps[0].resumes, ms(8200));
}

/// Where the walk loses its place it goes on at the next start code that
/// ffmpeg's reader takes (`libavformat/mpeg.c`): bytes without a start code,
/// a start code of no stream, a PES packet of length 0, and one whose
/// header starts with a byte of no form. The bytes go on as they are, and
/// the times after them move
#[test]
fn bytes_the_walk_loses_its_place_in_go_on_as_they_are() {
    let mut parts = two_parts();
    let lost = [
        Part::Bytes(vec![0x12, 0x34, 0x00, 0x00, 0x01, 0xB5, 0x56]),
        Part::Bytes(vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00]),
        Part::Bytes(vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x03, 0x05, 0x66, 0x77]),
    ];
    parts.splice(7..7, lost);

    assert_written_as(&parts, &moved(&parts, 6, ms(10_590)));
}

/// The walk holds the bytes from a pack whose SCR steps back until the SCR
/// runs 2 s past it. Past `MOST_HELD_BYTES` held, the step does not count,
/// and every byte goes on as it is, fed whole or in chunks. With less
/// padding the step counts
#[test]
fn a_step_whose_window_holds_more_than_the_bound_does_not_count() {
    let padded = |bytes: u64| {
        let mut parts = two_parts();
        let packets = bytes.div_ceil(60_000) as usize;
        parts.splice(8..8, (0..packets).map(|_| Part::Padding(60_000 - 6)));
        parts.extend([Part::Pack(ms(3000)), sound(ms(3000))]);
        parts
    };

    let past_the_bound = padded(MOST_HELD_BYTES);
    let bytes = stream(&past_the_bound);
    for at_a_time in [1 << 10, 1 << 16, bytes.len()] {
        let (out, steps) = written_ahead(&bytes, at_a_time);
        assert!(out == bytes, "{at_a_time} at a time");
        assert_eq!(steps, []);
    }

    let within = padded(MOST_HELD_BYTES / 2);
    let bytes = stream(&within);
    let (out, steps) = written_ahead(&bytes, 1 << 16);
    assert!(out == stream(&moved(&within, 6, ms(10_590))));
    assert_eq!(steps.len(), 1);
}

/// Fed in chunks of 64 KiB, the walk never holds back more than the bound,
/// a chunk and a packet of padding, where the window runs past the bound.
/// Fed whole, every byte is ready before the file's end
#[test]
fn the_walk_holds_no_more_than_the_bound() {
    let mut parts = two_parts();
    let packets = (MOST_HELD_BYTES * 2).div_ceil(60_000) as usize;
    parts.splice(8..8, (0..packets).map(|_| Part::Padding(60_000 - 6)));
    let bytes = stream(&parts);
    let most = MOST_HELD_BYTES as usize + (1 << 16) + 60_000;

    let mut walk = StepsWrittenAhead::new();
    let mut given = 0;
    for (nth, chunk) in bytes.chunks(1 << 16).enumerate() {
        walk.take(chunk);
        given += walk.ready().len();
        let taken = (nth << 16) + chunk.len();
        assert!(taken - given <= most, "{} bytes held", taken - given);
    }

    let mut walk = StepsWrittenAhead::new();
    walk.take(&bytes);
    assert!(walk.ready().len() + 3 >= bytes.len());
}

/// The window past a step back ends at the first pack whose SCR lies more
/// than 2 s after the step's own. A sign in a pack 2 s on counts, and so
/// does one 1.9 s on. One in a pack 2 s and a tick on does not
#[test]
fn a_sign_2_s_of_scr_past_the_step_counts_and_one_past_2_s_does_not() {
    let sign_after = |after: u64| {
        vec![
            Part::Pack(ms(1000)),
            sound(ms(1150)),
            Part::Pack(ms(500)),
            Part::Pack(ms(500) + after),
            sound(ms(600)),
        ]
    };

    for after in [ms(1900), ms(2000)] {
        let parts = sign_after(after);
        // 1,150 less 600 ms, and 10 s
        assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
    }

    let parts = sign_after(ms(2000) + 1);
    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// The window past a step back ends at the next pack whose SCR steps back.
/// That pack is looked at by itself. The first step's earliest time is the
/// sound at 600 ms: 1,150 less 600 ms, and 10 s, are added. The second
/// step's latest time is 600 ms, 11,150 ms as written, and its earliest is
/// 400 ms, 10,950 ms as written: 200 ms and 10 s more are added
#[test]
fn the_window_ends_at_the_next_pack_whose_scr_steps_back() {
    let parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(500)),
        sound(ms(600)),
        Part::Pack(ms(300)),
        sound(ms(400)),
    ];
    let once = moved(&parts, 2, ms(10_550));

    let steps = assert_written_as(&parts, &moved(&once, 4, ms(10_200)));

    assert_eq!(steps.len(), 2);
}

/// A second step back within 2 s of the first ends the first one's window,
/// so the first step counts though more than the bound follows the second
/// before the SCR runs 2 s on. The second step reaches the bound, and does
/// not count
#[test]
fn a_step_whose_window_a_second_step_ends_counts_though_the_bound_follows() {
    let mut parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(500)),
        sound(ms(600)),
        Part::Pack(ms(300)),
    ];
    let packets = MOST_HELD_BYTES.div_ceil(60_000) as usize;
    parts.extend((0..packets).map(|_| Part::Padding(60_000 - 6)));
    parts.extend([Part::Pack(ms(3000)), sound(ms(3100))]);
    let bytes = stream(&parts);

    let (out, steps) = written_ahead(&bytes, 1 << 16);

    assert!(out == stream(&moved(&parts, 2, ms(10_550))));
    assert_eq!(steps.len(), 1);
}

/// A decode time rises. A sound's PTS at its stream's latest decode time
/// steps back: 1,150 less 1,150 ms, and 10 s, are added. So does a
/// picture's DTS at its stream's latest: 1,200 less 1,300 ms, and 10 s
#[test]
fn a_decode_time_at_the_latest_of_its_stream_counts() {
    let sound_again = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(500)),
        sound(ms(1150)),
    ];
    assert_written_as(&sound_again, &moved(&sound_again, 2, ms(10_000)));

    let decoded_again = vec![
        Part::Pack(ms(1000)),
        picture(ms(1200), Some(ms(1100))),
        Part::Pack(ms(500)),
        picture(ms(1300), Some(ms(1100))),
    ];
    assert_written_as(&decoded_again, &moved(&decoded_again, 2, ms(9900)));
}

/// A packet that states a DTS is held by its DTS. The picture after the
/// pack whose SCR steps back is shown more than a second before the latest
/// picture, and is decoded after the latest. That is no step
#[test]
fn a_pts_that_steps_back_beside_a_dts_that_does_not_is_no_step() {
    let parts = vec![
        Part::Pack(ms(1000)),
        picture(ms(3000), Some(ms(1200))),
        Part::Pack(ms(500)),
        picture(ms(1250), Some(ms(1240))),
    ];

    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// A picture's packet that states a PTS alone is no decode time where the
/// stream reorders its pictures. A picture shown 80 ms before the latest
/// one is no step, though the SCR steps back
#[test]
fn a_reordered_picture_that_states_a_pts_alone_is_no_step() {
    let alone = |pts: u64| picture(pts, None);
    let parts = vec![
        Part::Pack(ms(1000)),
        alone(ms(1000)),
        alone(ms(1120)),
        alone(ms(1040)),
        alone(ms(1080)),
        Part::Pack(ms(1040)),
        alone(ms(1240)),
        Part::Pack(ms(840)),
        alone(ms(1160)),
        alone(ms(1200)),
        alone(ms(1360)),
    ];

    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// A picture's packet that states a PTS alone steps back where it lies more
/// than a second below its stream's latest PTS: 6,040 less 1,000 ms, and 10
/// s, are added. It steps back too where it lies at that PTS: 1,000 less
/// 1,000 ms, and 10 s
#[test]
fn a_picture_that_states_a_pts_alone_steps_back_by_more_than_a_second_or_to_the_same_time() {
    let alone = |pts: u64| picture(pts, None);
    let five_seconds = vec![
        Part::Pack(ms(6000)),
        alone(ms(6000)),
        alone(ms(6040)),
        Part::Pack(ms(1000)),
        alone(ms(1000)),
        alone(ms(1040)),
    ];
    assert_written_as(&five_seconds, &moved(&five_seconds, 3, ms(15_040)));

    let same_time = vec![
        Part::Pack(ms(1000)),
        alone(ms(1000)),
        Part::Pack(ms(500)),
        alone(ms(1000)),
    ];
    assert_written_as(&same_time, &moved(&same_time, 2, ms(10_000)));
}

/// An SCR equal to the SCR of the pack before it is no step back, whatever
/// the times after it
#[test]
fn an_scr_equal_to_the_one_before_it_is_no_step() {
    let parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(1000)),
        sound(ms(600)),
    ];

    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// An SCR that steps back ahead of every time of sound and picture is no
/// step, and the walk holds nothing back there
#[test]
fn an_scr_that_steps_back_ahead_of_every_time_holds_nothing_back() {
    let parts = vec![
        Part::Pack(ms(1000)),
        Part::Pack(ms(500)),
        sound(ms(600)),
        Part::Pack(ms(700)),
    ];
    let bytes = stream(&parts);

    let mut walk = StepsWrittenAhead::new();
    walk.take(&bytes);

    assert!(walk.ready().len() + 3 >= bytes.len());
    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// A DVD's DTS and LPCM under the first private stream are sound, and the
/// streams of the extended ids are pictures, as VC-1 is. A step back of each
/// counts: 1,150 less 600 ms, and 10 s, or 1,200 less 650 ms, and 10 s
#[test]
fn dts_lpcm_and_a_stream_of_the_extended_ids_count() {
    for sub in [0x88, 0xA0] {
        let parts = vec![
            Part::Pack(ms(1000)),
            private(sub, ms(1150)),
            Part::Pack(ms(500)),
            private(sub, ms(600)),
        ];
        assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
    }

    let extended = |pts: u64, dts: u64| Part::Pes {
        id: 0xFD,
        sub: None,
        pts: Some(pts),
        dts: Some(dts),
        escr: None,
    };
    let parts = vec![
        Part::Pack(ms(1000)),
        extended(ms(1200), ms(1150)),
        Part::Pack(ms(500)),
        extended(ms(650), ms(600)),
    ];
    assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
}

/// A sound's times that run on across the clock's wrap do not step back,
/// though the SCR steps back beside them
#[test]
fn times_that_run_on_across_the_wrap_beside_an_scr_that_steps_back_are_no_step() {
    let parts = vec![
        Part::Pack(PERIOD - ms(1000)),
        sound(PERIOD - ms(100)),
        Part::Pack(PERIOD - ms(2000)),
        sound(ms(20)),
    ];

    assert_eq!(assert_written_as(&parts, &parts), []);
}

/// The 9-bit extension of an SCR and of an ESCR stays as it is where the
/// base is written on (ISO/IEC 13818-1, 2.5.3.4)
#[test]
fn the_extension_of_an_scr_and_of_an_escr_stays() {
    let parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::ExtendedPack {
            scr: ms(500),
            extension: 0x1FF,
        },
        Part::Escr {
            escr: ms(500),
            extension: 0x155,
        },
        sound(ms(600)),
    ];

    assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
}

/// The bytes of `part` with the bit at `bit` of byte `at` cleared
fn cleared(part: Part, at: usize, bit: u8) -> Part {
    let mut bytes = stream(&[part]);
    bytes[at] &= !(1 << bit);

    Part::Bytes(bytes)
}

/// After a step, a PES packet's PTS whose marker does not hold is written
/// on, as ffmpeg's reader reads it. An SCR of either form and an ESCR whose
/// last marker does not hold are no fields of the clock, and stay
#[test]
fn a_time_whose_markers_do_not_hold_is_moved_and_a_reference_is_not() {
    let parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(500)),
        sound(ms(600)),
        Part::Unmarked(ms(624)),
        // the last marker of an MPEG-2 SCR, of an MPEG-1 SCR and of an ESCR
        cleared(Part::Pack(ms(520)), 9, 0),
        cleared(Part::Mpeg1Pack(ms(530)), 8, 0),
        cleared(
            Part::Escr {
                escr: ms(540),
                extension: 0,
            },
            14,
            0,
        ),
    ];

    assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
}

/// A packet whose PTS_DTS_flags are '01', which the standard forbids,
/// states no time (ISO/IEC 13818-1, 2.4.3.7). ffmpeg's reader takes any
/// number of an MPEG-1 header's stuffing bytes, so a time behind 20 of them
/// is written on
#[test]
fn a_header_of_forbidden_flags_states_no_time_and_one_of_20_stuffing_bytes_does() {
    let mut forbidden = vec![0x81, 0x40, 5];
    forbidden.extend(time_field(0b0001, ms(610)));
    forbidden.extend(payload(40));
    let parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(500)),
        sound(ms(600)),
        Part::Bytes(packet(0xC0, &forbidden)),
        Part::Mpeg1Pes {
            id: 0xC0,
            stuffing: 20,
            std: false,
            pts: Some(ms(648)),
            dts: None,
        },
    ];

    assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
}

/// Where the walk loses its place it takes up again where ffmpeg's reader
/// does (`libavformat/mpeg.c`):
/// - behind a padding packet, by its length, so a PES header inside it
///   states no time;
/// - behind the start code of a PES packet of length 0. A PES packet that
///   starts at its length's bytes is read;
/// - behind the first header byte of no form. A PES header that starts at
///   the packet's length is not read
#[test]
fn the_walk_takes_up_again_where_ffmpegs_reader_does() {
    let hidden = |pts: u64| stream(&[sound(pts)]);
    let mut in_padding = vec![0xFF; 4];
    in_padding.extend(hidden(ms(612)));
    let mut no_form = vec![0, 0, 1, 0xC0, 0x05, 0x00, 0x00];
    no_form.extend(&hidden(ms(636))[2..]);
    let parts = vec![
        Part::Pack(ms(1000)),
        sound(ms(1150)),
        Part::Pack(ms(500)),
        sound(ms(600)),
        Part::Bytes(packet(0xBE, &in_padding)),
        // a PES packet of length 0, whose length's two bytes start the next
        // packet's start code
        Part::Bytes(vec![0, 0, 1, 0xE0]),
        sound(ms(624)),
        Part::Bytes(no_form),
        sound(ms(648)),
    ];

    assert_written_as(&parts, &moved(&parts, 2, ms(10_550)));
}

/// Parts of sound a second long whose clock goes 0 s, 40,000 s, 0 s and
/// so on, `parts` of them. Each return to 0 s is a step back of 40,000 s,
/// written 40,010 s ahead
fn back_and_forth(parts: usize) -> Vec<Part> {
    let at = |seconds: u64| {
        [
            Part::Pack(ms(seconds * 1000)),
            sound(ms(seconds * 1000 + 1000)),
        ]
    };

    (0..parts)
        .flat_map(|nth| at(40_000 * (nth as u64 % 2)))
        .collect()
}

/// The file's first time is 1 s, so libavformat's reference of its wrap
/// lies at 0. Four parts reach 80,011 s as written, within the clock's
/// period of 95,443.7 s, and are written. The sixth part lies at 120,021 s
/// as written, past the period. The feed stops ahead of it, and says why
#[test]
fn the_feed_stops_where_the_times_written_ahead_pass_the_clocks_period() {
    let within = stream(&back_and_forth(4));
    let written = Mutex::new(WrittenAhead::default());
    let mut fed = Vec::new();
    feed_with_steps_written_ahead(Cursor::new(&within), &mut fed, &written).unwrap();
    assert_eq!(fed.len(), within.len());

    let past = stream(&back_and_forth(6));
    let mut fed = Vec::new();
    let stopped = feed_with_steps_written_ahead(Cursor::new(&past), &mut fed, &written);

    let reason = stopped.unwrap_err();
    assert!(reason.contains("pass the clock's period"), "{reason}");
    assert!(fed.len() < stream(&back_and_forth(5)).len());
}

/// A reader that gives `bytes` and then fails
struct FailsAfter<'b>(&'b [u8]);

impl Read for FailsAfter<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Err(io::Error::other("the disk is gone"));
        }

        let count = self.0.len().min(out.len());
        out[..count].copy_from_slice(&self.0[..count]);
        self.0 = &self.0[count..];
        Ok(count)
    }
}

/// A writer that takes nothing, as a pipe whose reader has gone
struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The feed writes the stream written ahead, and records each step. A
/// source that fails to read fails the feed. A pipe whose reader has gone
/// ends it without a failure
#[test]
fn the_feed_writes_the_stream_ahead_and_fails_only_where_the_source_does() {
    let parts = two_parts();
    let bytes = stream(&parts);
    let written = Mutex::new(WrittenAhead::default());
    let mut fed = Vec::new();

    feed_with_steps_written_ahead(Cursor::new(&bytes), &mut fed, &written).unwrap();

    assert!(fed == stream(&moved(&parts, 6, ms(10_590))));
    assert_eq!(written.lock().unwrap().steps.len(), 1);
    let failed = feed_with_steps_written_ahead(FailsAfter(&bytes), Vec::new(), &written);
    assert!(failed.is_err());
    let closed = feed_with_steps_written_ahead(Cursor::new(&bytes), Closed, &written);
    assert!(closed.is_ok());
}
