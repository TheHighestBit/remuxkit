/// The bytes of a transport stream packet (ISO/IEC 13818-1, 2.4.3.2)
const PACKET: usize = 188;

/// The bytes a packet holds after its header
const PAYLOAD: usize = PACKET - 4;

/// The PID of the program map table
const PMT_PID: u16 = 0x1000;

/// The PID that says a program has no clock reference of its own
const NO_PCR_PID: u16 = 0x1FFF;

/// The registration descriptor of a Blu-ray's program, whose format
/// identifier is `HDMV` (ISO/IEC 13818-1, 2.6.8)
const HDMV_REGISTRATION: [u8; 6] = [0x05, 4, b'H', b'D', b'M', b'V'];

/// `stream_type` of AC-3 audio (ATSC A/53, part 3)
pub const TS_AC3: u8 = 0x81;

/// `stream_type` of HEVC video (ISO/IEC 13818-1, table 2-34)
pub const TS_HEVC: u8 = 0x24;

/// `stream_type` of AAC in ADTS (ISO/IEC 13818-1, table 2-34)
pub const TS_ADTS_AAC: u8 = 0x0F;

/// `stream_id` of the first audio stream (ISO/IEC 13818-1, table 2-22)
pub const TS_AUDIO_STREAM: u8 = 0xC0;

/// `stream_type` of a Blu-ray's PGS subtitles. ffmpeg reads it as PGS only
/// in a program registered as `HDMV` [measured]
pub const TS_PGS: u8 = 0x90;

/// `stream_type` of VC-1 video (SMPTE RP 227)
pub const TS_VC1: u8 = 0xEA;

/// `stream_type` of a Blu-ray's LPCM. ffmpeg reads it as LPCM only in a
/// program registered as `HDMV` (`libavformat/mpegts.c`)
pub const TS_LPCM: u8 = 0x80;

/// `stream_id` of the first private stream, which carries AC-3 and PGS
pub const TS_PRIVATE_STREAM_1: u8 = 0xBD;

/// `stream_id` of the first video stream (ISO/IEC 13818-1, table 2-22)
pub const TS_VIDEO_STREAM: u8 = 0xE0;

/// The ticks of a second of a transport stream's times
pub const TS_TICKS_PER_SECOND: u64 = 90_000;

/// An elementary stream of an MPEG transport stream
pub struct TsStream {
    pub pid: u16,
    pub stream_type: u8,
    /// `stream_id` of each of its PES packets
    pub stream_id: u8,
    /// The code of ISO 639-2 that its language descriptor names
    pub language: Option<[u8; 3]>,
    /// Each of its access units, in the order they are decoded
    pub units: Vec<TsUnit>,
}

/// An access unit of an elementary stream, with the times its PES packet
/// states in ticks of 90 kHz. A time of 2^33 ticks or more is written as
/// the stream's clock holds it, which wraps at 2^33 (ISO/IEC 13818-1,
/// 2.4.3.7)
pub struct TsUnit {
    /// The time it is presented at. `None` for a PES packet that states no
    /// time
    pub pts: Option<u64>,
    /// The time it is decoded at, where the PES packet states one beside
    /// `pts`
    pub dts: Option<u64>,
    pub bytes: Vec<u8>,
}

impl TsUnit {
    /// `bytes`, presented and decoded at `pts`
    pub fn at(pts: u64, bytes: Vec<u8>) -> TsUnit {
        TsUnit {
            pts: Some(pts),
            dts: None,
            bytes,
        }
    }
}

/// The CRC of a section (ISO/IEC 13818-1, annex A)
fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            crc = match crc & 0x8000_0000 {
                0 => crc << 1,
                _ => (crc << 1) ^ 0x04C1_1DB7,
            };
        }
    }

    crc
}

/// A section of `table_id` whose table has the id `id`, version 0, as the
/// one packet that holds it on `pid`
fn section_packet(pid: u16, table_id: u8, id: u16, body: &[u8]) -> Vec<u8> {
    let length = 5 + body.len() + 4;
    let mut section = vec![table_id, 0xB0 | (length >> 8) as u8, length as u8];
    section.extend(id.to_be_bytes());
    section.extend([0xC1, 0, 0]);
    section.extend_from_slice(body);
    section.extend(crc32(&section).to_be_bytes());

    // the payload starts with the pointer to the section
    let mut packet = vec![0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0];
    packet.extend(section);
    packet.resize(PACKET, 0xFF);

    packet
}

/// A PES packet of `unit` (ISO/IEC 13818-1, 2.4.3.6)
pub(super) fn pes(stream_id: u8, unit: &TsUnit) -> Vec<u8> {
    // `PTS_DTS_flags`, and each time with the four bits ahead of it
    let (flags, times) = match (unit.pts, unit.dts) {
        (Some(pts), Some(dts)) => (0b11, vec![(0b0011, pts), (0b0001, dts)]),
        (Some(pts), None) => (0b10, vec![(0b0010, pts)]),
        (None, _) => (0b00, Vec::new()),
    };
    let header_length = 5 * times.len();
    let mut out = vec![0, 0, 1, stream_id];
    // 0 leaves the length open, as a video stream's packets do
    let length = u16::try_from(3 + header_length + unit.bytes.len()).unwrap_or(0);
    out.extend(length.to_be_bytes());
    out.extend([0x80, flags << 6, header_length as u8]);
    for (prefix, time) in times {
        out.push(prefix << 4 | ((time >> 29) & 0x0E) as u8 | 1);
        out.extend((((time >> 14) & 0xFFFE) as u16 | 1).to_be_bytes());
        out.extend((((time << 1) & 0xFFFE) as u16 | 1).to_be_bytes());
    }
    out.extend_from_slice(&unit.bytes);

    out
}

/// Adds the packets of `pid` that carry `payload`, a PES packet.
/// `counter` is the PID's continuity counter. The last packet is filled up
/// with an adaptation field
fn add_packets(out: &mut Vec<u8>, pid: u16, counter: &mut u8, payload: &[u8]) {
    for (place, part) in payload.chunks(PAYLOAD).enumerate() {
        let starts = if place == 0 { 0x40 } else { 0 };
        out.extend([0x47, starts | (pid >> 8) as u8, pid as u8]);
        match PAYLOAD - part.len() {
            0 => out.push(0x10 | *counter),
            stuffing => {
                out.push(0x30 | *counter);
                out.push((stuffing - 1) as u8);
                if stuffing > 1 {
                    out.push(0);
                    out.extend(std::iter::repeat_n(0xFF, stuffing - 2));
                }
            }
        }
        out.extend_from_slice(part);
        *counter = (*counter + 1) & 0x0F;
    }
}

/// An MPEG transport stream of one program that holds `streams`, each
/// access unit in a PES packet of its own. Each stream's units keep their
/// order. Of the streams, the one whose next unit is decoded first goes
/// ahead. A unit without a time goes with the unit before it
pub fn mpeg_ts(streams: &[TsStream]) -> Vec<u8> {
    transport_stream(streams, &[])
}

/// `mpeg_ts`, in a program registered as a Blu-ray's
pub fn hdmv_mpeg_ts(streams: &[TsStream]) -> Vec<u8> {
    transport_stream(streams, &HDMV_REGISTRATION)
}

/// `mpeg_ts`, whose program has `program_descriptors`
fn transport_stream(streams: &[TsStream], program_descriptors: &[u8]) -> Vec<u8> {
    let info_length = program_descriptors.len();
    let mut map = vec![
        0xE0 | (NO_PCR_PID >> 8) as u8,
        NO_PCR_PID as u8,
        0xF0 | (info_length >> 8) as u8,
        info_length as u8,
    ];
    map.extend_from_slice(program_descriptors);
    for stream in streams {
        let language = stream
            .language
            .map(|code| [&[0x0A, 4][..], &code, &[0]].concat());
        let descriptors = language.unwrap_or_default();
        map.extend([
            stream.stream_type,
            0xE0 | (stream.pid >> 8) as u8,
            stream.pid as u8,
            0xF0,
            descriptors.len() as u8,
        ]);
        map.extend(descriptors);
    }
    let programs = [0, 1, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8];
    let mut out = section_packet(0, 0, 1, &programs);
    out.extend(section_packet(PMT_PID, 2, 1, &map));

    // when each unit is decoded. A unit without a time takes the time of
    // the unit before it
    let decoded_at: Vec<Vec<u64>> = (streams.iter())
        .map(|stream| {
            let mut latest = 0;
            let times = stream.units.iter().map(|unit| {
                latest = unit.dts.or(unit.pts).unwrap_or(latest);
                latest
            });
            times.collect()
        })
        .collect();
    let mut next = vec![0usize; streams.len()];
    let mut counters = vec![0u8; streams.len()];
    loop {
        let unwritten =
            (0..streams.len()).filter(|place| next[*place] < streams[*place].units.len());
        let Some(place) = unwritten.min_by_key(|place| (decoded_at[*place][next[*place]], *place))
        else {
            break;
        };
        let stream = &streams[place];
        let packet = pes(stream.stream_id, &stream.units[next[place]]);
        add_packets(&mut out, stream.pid, &mut counters[place], &packet);
        next[place] += 1;
    }

    out
}
