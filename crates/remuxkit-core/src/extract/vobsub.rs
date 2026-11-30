use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use muxkit::SourceTrack;

use super::DecodedFrame;
use super::text::{Clock, find, strip, write_lines};
use crate::languages::{self, LanguageTag};

/// The bytes of an MPEG-2 program stream pack
const PACK_BYTES: usize = 2048;

/// The start codes of a pack, of private stream 1 and of a padding stream
const PACK_START: [u8; 4] = [0, 0, 1, 0xBA];
const PRIVATE_STREAM_1: [u8; 4] = [0, 0, 1, 0xBD];
const PADDING_STREAM: [u8; 4] = [0, 0, 1, 0xBE];

/// A pack's mux rate, in units of 50 bytes a second
const MUX_RATE: [u8; 3] = [0x01, 0x89, 0xC3];

/// A pack header's last byte: reserved bits, and no stuffing
const NO_PACK_STUFFING: u8 = 0xF8;

/// The bytes of a pack header: its start code, the 6 bytes of its system
/// clock, the mux rate, and its last byte
const PACK_HEADER_BYTES: usize = 14;

/// The PES packet's first flags byte: MPEG-2, and the payload original
const PES_FLAGS: u8 = 0x81;

/// The PES packet's second flags byte, with a presentation time or none
const PTS_PRESENT: u8 = 0x80;
const NO_PTS: u8 = 0x00;

/// The bytes of a presentation time
const PTS_BYTES: usize = 5;

/// The bytes of a PES packet's start code and its length
const PES_START_BYTES: usize = 6;

/// The bytes of the PES header of an SPU's first packet: its start code
/// and length, two bytes of flags, the header's length, the presentation
/// time, and the substream
const FIRST_PES_HEADER_BYTES: usize = PES_START_BYTES + 3 + PTS_BYTES + 1;

/// The bytes of the PES header of the packets after it, which hold no
/// presentation time
const NEXT_PES_HEADER_BYTES: usize = PES_START_BYTES + 3 + 1;

/// The most stuffing bytes a PES header takes. A pack with more room left
/// takes a padding packet
const MOST_STUFFING: usize = 5;

/// The private stream 1 substream of the first VobSub stream
const SUBSTREAM: u8 = 0x20;

/// The 90 kHz ticks a stop delay of 1 counts
const TICKS_PER_DELAY: i128 = 1024;

/// The line an index file starts with
const INDEX_HEADER: &[u8] = b"# VobSub index file, v7 (do not modify this line!)\n";

/// An SPU's time and place in the sub file
#[derive(Debug, Clone, Copy)]
struct Spu {
    /// Nanoseconds
    timestamp: i64,
    /// Bytes from the file's start
    position: u64,
}

/// What the index file takes from the track, and where it goes
#[derive(Debug, PartialEq, Eq)]
pub(super) struct VobSubIndex {
    /// The decoded CodecPrivate. Empty without one
    header: Vec<u8>,
    /// The language as the index names it: `en`, `pt`, `und`, `--`
    language: String,
    path: PathBuf,
}

impl VobSubIndex {
    /// The index of `track`, whose decoded CodecPrivate is `codec_private`,
    /// written to `path`
    pub(super) fn of(
        track: &SourceTrack,
        codec_private: Option<&[u8]>,
        path: PathBuf,
    ) -> VobSubIndex {
        VobSubIndex {
            header: codec_private.unwrap_or_default().to_vec(),
            language: index_language(track),
            path,
        }
    }

    pub(super) fn path(&self) -> &PathBuf {
        &self.path
    }

    /// The index file's text of `spus`. The CodecPrivate goes first, after
    /// the index header line unless it starts with one. A `langidx` line
    /// follows unless it holds one
    fn text(&self, spus: &[Spu]) -> Vec<u8> {
        let header = strip(&self.header);
        let starts_with_line = (header.get(..INDEX_HEADER.len()))
            .is_some_and(|start| start.eq_ignore_ascii_case(INDEX_HEADER));

        let mut out = Vec::new();
        if !starts_with_line {
            out.extend(INDEX_HEADER);
        }
        if !header.is_empty() {
            out.extend(header);
            out.push(b'\n');
        }
        if find(header, b"langidx:", 0).is_none() {
            out.extend(b"langidx: 0\n");
        }

        out.extend(format!("\nid: {}, index: 0\n", self.language).as_bytes());
        for spu in spus {
            let Clock {
                hours,
                minutes,
                seconds,
                millis,
            } = Clock::of_millis((spu.timestamp / 1_000_000).into());
            let time = format!("{:02}:{minutes:02}:{seconds:02}:{millis:03}", hours % 60);
            let (high, low) = (spu.position >> 32, spu.position & 0xFFFF_FFFF);
            out.extend(format!("timestamp: {time}, filepos: {high:x}{low:08x}\n").as_bytes());
        }

        out
    }
}

/// The language an index file names. It is the first subtag of the
/// track's LanguageBCP47, else of its Language, else `en`, in its
/// canonical form. A tag that does not parse names `--`. So does a
/// grandfathered tag, and a private-use one
fn index_language(track: &SourceTrack) -> String {
    let tag = (track.language_bcp47.as_deref())
        .or(track.language.as_deref())
        .unwrap_or("eng");
    let valid = LanguageTag::parse(tag).is_ok() && !languages::is_grandfathered(tag);
    let first = tag.split('-').next().unwrap_or_default();

    match LanguageTag::parse(first) {
        Ok(language) if valid => language.to_string(),
        _ => "--".to_owned(),
    }
}

/// Writes each SPU into 2048-byte MPEG-2 packs of private stream 1, and an
/// index file of their times and places at the end. An SPU's stop delay
/// is set from its frame's duration
pub(super) struct VobSubWriter<W> {
    out: W,
    index: VobSubIndex,
    /// The bytes written so far
    written: u64,
    spus: Vec<Spu>,
}

impl<W: Write> VobSubWriter<W> {
    pub(super) fn new(out: W, index: VobSubIndex) -> VobSubWriter<W> {
        VobSubWriter {
            out,
            index,
            written: 0,
            spus: Vec::new(),
        }
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        if frame.data.len() < 4 {
            return Ok(());
        }

        let mut spu = frame.data.to_vec();
        if frame.duration > 0 {
            set_stop_delay(&mut spu, frame.duration);
        }

        self.spus.push(Spu {
            timestamp: frame.timestamp,
            position: self.written,
        });
        let packs = packs(&spu, frame.timestamp);
        self.out.write_all(&packs)?;
        self.written += packs.len() as u64;

        Ok(())
    }

    /// Writes the index file. Returns the sub file's output
    pub(super) fn finish(self) -> io::Result<W> {
        let mut index = BufWriter::new(File::create(&self.index.path)?);
        write_lines(&mut index, &self.index.text(&self.spus))?;
        index.flush()?;

        Ok(self.out)
    }
}

/// The packs of `spu`, an SPU of `timestamp` nanoseconds. The first pack's
/// PES header holds the time. The room the last pack has left goes to up
/// to `MOST_STUFFING` bytes in its PES header, or else to a padding packet
fn packs(spu: &[u8], timestamp: i64) -> Vec<u8> {
    let clock = ticks_of_nanos(timestamp.into()) as u64;
    let mut pack_header = PACK_START.to_vec();
    pack_header.extend(scr_bytes(clock));
    pack_header.extend(MUX_RATE);
    pack_header.push(NO_PACK_STUFFING);

    let mut out = Vec::with_capacity(spu.len() + PACK_BYTES);
    let mut rest = spu;
    let mut first_packet = true;
    loop {
        let pes_header = match first_packet {
            true => FIRST_PES_HEADER_BYTES,
            false => NEXT_PES_HEADER_BYTES,
        };
        let space = PACK_BYTES - PACK_HEADER_BYTES - pes_header;
        let taken = rest.len().min(space);
        let room = space - taken;
        let last = taken == rest.len();
        let stuffing = if last && room <= MOST_STUFFING {
            room
        } else {
            0
        };

        // the PES packet's length counts from after its length field
        let pes_length = pes_header - PES_START_BYTES + stuffing + taken;
        out.extend(&pack_header);
        out.extend(PRIVATE_STREAM_1);
        out.extend((pes_length as u16).to_be_bytes());
        match first_packet {
            true => {
                out.extend([PES_FLAGS, PTS_PRESENT, (PTS_BYTES + stuffing) as u8]);
                out.extend(pts_bytes(clock));
            }
            false => out.extend([PES_FLAGS, NO_PTS, stuffing as u8]),
        }

        out.resize(out.len() + stuffing, 0xFF);
        out.push(SUBSTREAM);
        out.extend(&rest[..taken]);
        rest = &rest[taken..];
        first_packet = false;
        if last {
            if room > MOST_STUFFING {
                out.extend(padding_packet(room));
            }

            return out;
        }
    }
}

/// The 6 bytes of a pack header's system clock reference at `clock`, a
/// time at 90 kHz, with its marker bits
fn scr_bytes(clock: u64) -> [u8; 6] {
    [
        0x40 | (clock >> 27) as u8 & 0x38 | 0x04 | (clock >> 28) as u8 & 0x03,
        (clock >> 20) as u8,
        (clock >> 12) as u8 & 0xF8 | 0x04 | (clock >> 13) as u8 & 0x03,
        (clock >> 5) as u8,
        (clock << 3) as u8 & 0xF8 | 0x04,
        0x01,
    ]
}

/// The 5 bytes of a PES header's presentation time at `clock`, a time at
/// 90 kHz, with its marker bits
fn pts_bytes(clock: u64) -> [u8; PTS_BYTES] {
    [
        0x20 | (clock >> 29) as u8 & 0x0E | 0x01,
        (clock >> 22) as u8,
        (clock >> 14) as u8 & 0xFE | 0x01,
        (clock >> 7) as u8,
        (clock << 1) as u8 | 0x01,
    ]
}

/// A padding packet that fills `room` bytes, its header included
fn padding_packet(room: usize) -> Vec<u8> {
    let length = room - PES_START_BYTES;
    let mut packet = PADDING_STREAM.to_vec();
    packet.extend((length as u16).to_be_bytes());
    packet.resize(room, 0xFF);

    packet
}

/// Sets the stop delay of the SPU `spu` to `duration` nanoseconds, unless
/// it differs by less than a millisecond. An SPU without a stop command is
/// left as it is
pub(crate) fn set_stop_delay(spu: &mut [u8], duration: u64) {
    let Some(at) = stop_command_sequence(spu) else {
        return;
    };
    let Some(delay) = spu.get(at..at + 2) else {
        return;
    };

    let delay = i128::from(u16::from_be_bytes([delay[0], delay[1]]));
    let current = nanos_of_ticks(delay * TICKS_PER_DELAY);
    let duration = i128::from(duration);
    if (current - duration).abs() >= 1_000_000 {
        let delay = (ticks_of_nanos(duration) / TICKS_PER_DELAY) as u16;
        spu[at..at + 2].copy_from_slice(&delay.to_be_bytes());
    }
}

/// The 90 kHz ticks of `nanos`, cut toward zero
fn ticks_of_nanos(nanos: i128) -> i128 {
    nanos * 9 / 100_000
}

/// The nanoseconds of `ticks` at 90 kHz, cut toward zero
fn nanos_of_ticks(ticks: i128) -> i128 {
    ticks * 100_000 / 9
}

/// Where the control sequence that stops the display starts in `spu`. A
/// sequence starts with its delay and the place of the next one. The last
/// sequence names itself as the next
fn stop_command_sequence(spu: &[u8]) -> Option<usize> {
    let read_u16 = |at: usize| -> Option<usize> {
        let bytes = spu.get(at..at + 2)?;
        Some(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
    };

    let (mut start, mut next) = (0, read_u16(2)?);
    while start != next && next < spu.len() {
        start = next;
        next = read_u16(start + 2)?;
        if next < start {
            return None;
        }

        let mut at = start + 4;
        loop {
            let command = *spu.get(at)?;
            at += 1;
            let arguments = match command {
                0x00 | 0x01 => 0,
                0x02 => return Some(start),
                0x03 | 0x04 => 2,
                0x05 => 6,
                0x06 => 4,
                // the end of the sequence, or a command not known
                _ => break,
            };
            at += arguments;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_names_a_valid_tag_by_its_first_subtag_and_any_other_by_dashes() {
        let cases = [
            ("ger", "de"),
            ("pt-BR", "pt"),
            ("EN-us", "en"),
            ("und", "und"),
            ("haw", "haw"),
            ("qaa", "qaa"),
            ("zh-Hant", "zh"),
            ("zh-yue", "zh"),
            ("zh-cmn-Hans", "zh"),
            ("en-US-x-foo", "en"),
            ("iw", "he"),
            ("mol", "ro"),
            ("scc", "sr"),
            ("scr", "hr"),
            ("nob", "nb"),
            ("", "--"),
            ("-en", "--"),
            ("en-", "--"),
            ("en_US", "--"),
            ("english", "--"),
            ("xxx", "--"),
            ("zzz", "--"),
            ("e", "--"),
            ("abcd", "--"),
            ("in", "--"),
            ("jw", "--"),
            ("mo", "--"),
            ("ji", "--"),
            ("x-foo", "--"),
            ("i-klingon", "--"),
            ("i-default", "--"),
            ("zh-min-nan", "--"),
            ("en-GB-oed", "--"),
            ("art-lojban", "--"),
        ];
        for (tag, expected) in cases {
            let as_language = SourceTrack {
                language: Some(tag.to_owned()),
                ..SourceTrack::default()
            };
            let as_bcp47 = SourceTrack {
                language_bcp47: Some(tag.to_owned()),
                ..SourceTrack::default()
            };
            assert_eq!(index_language(&as_language), expected, "{tag:?}");
            assert_eq!(index_language(&as_bcp47), expected, "{tag:?}");
        }
    }

    #[test]
    fn a_language_bcp47_names_the_language_even_when_it_does_not_parse() {
        let track = |language: &str, bcp47: &str| SourceTrack {
            language: Some(language.to_owned()),
            language_bcp47: Some(bcp47.to_owned()),
            ..SourceTrack::default()
        };
        assert_eq!(index_language(&track("ger", "")), "--");
        assert_eq!(index_language(&track("ger", "xxx")), "--");
        assert_eq!(index_language(&track("xxx", "de")), "de");
        assert_eq!(index_language(&SourceTrack::default()), "en");
    }
}
