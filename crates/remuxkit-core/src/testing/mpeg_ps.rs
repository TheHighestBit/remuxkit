use super::mpeg_ts::{TsUnit, pes};

/// The start code of a pack (ISO/IEC 13818-1, 2.5.3.3)
const PACK_START_CODE: [u8; 4] = [0, 0, 1, 0xBA];

/// The end code of a program stream (ISO/IEC 13818-1, 2.5.3.2)
const PROGRAM_END_CODE: [u8; 4] = [0, 0, 1, 0xB9];

/// The ticks of 90 kHz by which a pack's clock reference lies ahead of the
/// time its PES packet is decoded at
const SCR_AHEAD_TICKS: u64 = 9000;

/// The rate a DVD's pack states, in units of 50 bytes a second
const DVD_MUX_RATE: u32 = 25_200;

/// `stream_id` of the first private stream, which carries a DVD's AC-3, DTS
/// and LPCM (ISO/IEC 13818-1, table 2-22)
pub const PS_PRIVATE_STREAM_1: u8 = 0xBD;

/// The sub-stream of the first private stream that a DVD gives its first
/// AC-3 track
pub const DVD_AC3: u8 = 0x80;

/// The sub-stream of the first private stream that a DVD gives its first
/// DTS track
pub const DVD_DTS: u8 = 0x88;

/// An elementary stream of an MPEG program stream
pub struct PsStream {
    /// `stream_id` of each of its PES packets
    pub stream_id: u8,
    /// The sub-stream of the first private stream that it is, as a DVD
    /// numbers it. `None` for a stream of another `stream_id`
    pub sub_stream: Option<u8>,
    /// What each of its PES packets holds, with the times the packet
    /// states, in the order they are decoded
    pub units: Vec<TsUnit>,
}

/// The pack header of a pack whose clock reference is `scr` ticks of 90
/// kHz (ISO/IEC 13818-1, 2.5.3.3). It states no stuffing
fn pack_header(scr: u64) -> Vec<u8> {
    let mut out = PACK_START_CODE.to_vec();
    // '01', the reference's bits 32 to 30, a marker, its bits 29 to 15, a
    // marker, its bits 14 to 0, a marker, an extension of 0 and a marker
    out.push(0x40 | (((scr >> 30) & 0x07) << 3) as u8 | 0x04 | ((scr >> 28) & 0x03) as u8);
    out.push((scr >> 20) as u8);
    out.push((((scr >> 15) & 0x1F) << 3) as u8 | 0x04 | ((scr >> 13) & 0x03) as u8);
    out.push((scr >> 5) as u8);
    out.push(((scr & 0x1F) << 3) as u8 | 0x04);
    out.push(0x01);
    // the rate in 22 bits, two markers, five reserved bits and no stuffing
    out.extend(((DVD_MUX_RATE << 2) | 0x03).to_be_bytes()[1..].iter());
    out.push(0xF8);

    out
}

/// An MPEG program stream that holds `streams`, each PES packet in a pack
/// of its own (ISO/IEC 13818-1, 2.5.3). Each stream's units keep their
/// order. Of the streams, the one whose next unit is decoded first goes
/// ahead. A unit without a time goes with the unit before it.
///
/// A PES packet of a stream of the first private stream starts with the
/// stream's sub-stream, a count of frames and a pointer to the first, as a
/// DVD's does. The count and the pointer are 0. ffmpeg passes over them
/// (`libavformat/mpeg.c`)
pub fn mpeg_ps(streams: &[PsStream]) -> Vec<u8> {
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
    let mut out = Vec::new();
    loop {
        let unwritten =
            (0..streams.len()).filter(|place| next[*place] < streams[*place].units.len());
        let Some(place) = unwritten.min_by_key(|place| (decoded_at[*place][next[*place]], *place))
        else {
            break;
        };
        let stream = &streams[place];
        let unit = &stream.units[next[place]];
        let bytes = match stream.sub_stream {
            Some(sub_stream) => [&[sub_stream, 0, 0, 0][..], &unit.bytes].concat(),
            None => unit.bytes.clone(),
        };
        let unit = TsUnit {
            pts: unit.pts,
            dts: unit.dts,
            bytes,
        };
        let decoded = decoded_at[place][next[place]];
        out.extend(pack_header(decoded.saturating_sub(SCR_AHEAD_TICKS)));
        out.extend(pes(stream.stream_id, &unit));
        next[place] += 1;
    }
    out.extend(PROGRAM_END_CODE);

    out
}
