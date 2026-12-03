use std::fmt::Write as _;

/// The bytes of each pack of a VobSub's `.sub` file. DVD-Video stores its
/// program stream in packs of 2048 bytes
const PACK_BYTES: usize = 2048;

/// The header of an MPEG-2 pack whose system clock reference is 0, at a mux
/// rate of 25,200 units of 50 bytes a second, without stuffing (ISO/IEC
/// 13818-1, 2.5.3.3)
const PACK_HEADER: [u8; 14] = [
    0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01, 0x01, 0x89, 0xC3, 0xF8,
];

/// The start code of a PES packet of the first private stream, which holds
/// a DVD's subtitles
const PRIVATE_STREAM_1: [u8; 4] = [0x00, 0x00, 0x01, 0xBD];

/// The start code of a PES packet of padding
const PADDING_STREAM: [u8; 4] = [0x00, 0x00, 0x01, 0xBE];

/// The number of the first subtitle stream of the first private stream.
/// Stream n is this plus n (DVD-Video)
const FIRST_SUBTITLE_STREAM: u8 = 0x20;

/// The first line of a VobSub index, which readers look for
const INDEX_FIRST_LINE: &str = "# VobSub index file, v7 (do not modify this line!)";

/// A subtitle of a VobSub stream
pub struct VobSubCue {
    /// Its stream's index in the `.idx`
    pub stream: u8,
    /// When it is shown, in milliseconds
    pub millis: u64,
    /// How long it is shown, in steps of 1024 ticks of 90 kHz
    pub shown_steps: u16,
    /// The width of its picture in pixels, from 4 to 15. Its picture is two
    /// lines high and of one colour
    pub width: u8,
}

/// The sub-picture unit of `cue` (DVD-Video). Its picture is drawn as runs
/// of 2-bit pixels. Its first control sequence sets the colours, the
/// contrast, the area and where each field's lines start, and shows it. The
/// second stops the display `cue.shown_steps` steps later, and names its own
/// place as the last does
pub fn sub_picture_unit(cue: &VobSubCue) -> Vec<u8> {
    // one run of `width` pixels of colour 1 makes a line: 2 nibbles hold a
    // run of 4 to 15
    let line = [cue.width << 2 | 1];
    let first_sequence = 4 + 2 * line.len();
    let second_sequence = first_sequence + 4 + 3 + 3 + 7 + 5 + 1 + 1;
    let (left, top) = (10u16, 20u16);
    let right = left + u16::from(cue.width) - 1;
    let bottom = top + 1;

    let mut unit = vec![0, 0];
    unit.extend((first_sequence as u16).to_be_bytes());
    // the top field's line, then the bottom field's
    unit.extend(line);
    unit.extend(line);
    unit.extend([0, 0]);
    unit.extend((second_sequence as u16).to_be_bytes());
    // SET_COLOR and SET_CONTR
    unit.extend([0x03, 0x01, 0x23, 0x04, 0xFF, 0xF0]);
    // SET_DAREA: the first and last column, then the first and last line,
    // 12 bits each
    unit.extend([
        0x05,
        (left >> 4) as u8,
        ((left & 0xF) << 4 | right >> 8) as u8,
        right as u8,
        (top >> 4) as u8,
        ((top & 0xF) << 4 | bottom >> 8) as u8,
        bottom as u8,
    ]);
    // SET_DSPXA, STA_DSP and CMD_END
    unit.extend([0x06, 0x00, 0x04, 0x00, 0x05, 0x01, 0xFF]);
    assert_eq!(unit.len(), second_sequence);
    unit.extend(cue.shown_steps.to_be_bytes());
    unit.extend((second_sequence as u16).to_be_bytes());
    // STP_DSP and CMD_END
    unit.extend([0x02, 0xFF]);
    let length = unit.len() as u16;
    unit[..2].copy_from_slice(&length.to_be_bytes());

    unit
}

/// The PES packet of `cue`, which holds its sub-picture unit at its time in
/// ticks of 90 kHz (ISO/IEC 13818-1, 2.4.3.6 and 2.4.3.7)
fn pes_packet(cue: &VobSubCue) -> Vec<u8> {
    let pts = cue.millis * 90;
    let mut data = vec![0x81, 0x80, 0x05];
    data.extend([
        0x21 | ((pts >> 29) & 0x0E) as u8,
        (pts >> 22) as u8,
        ((pts >> 14) & 0xFE) as u8 | 1,
        (pts >> 7) as u8,
        ((pts << 1) & 0xFE) as u8 | 1,
    ]);
    data.push(FIRST_SUBTITLE_STREAM + cue.stream);
    data.extend(sub_picture_unit(cue));

    let mut packet = PRIVATE_STREAM_1.to_vec();
    packet.extend((data.len() as u16).to_be_bytes());
    packet.extend(data);

    packet
}

/// A VobSub pair: the text of its `.idx` and the bytes of its `.sub`.
///
/// The index has `header`'s lines after its first line, then a line `id:`
/// for each of `streams`, its language and its index. Each stream lists its
/// cues of `cues`, each with its time and the place of its pack. The `.sub`
/// has a pack for each cue, in the order of `cues`, padded to 2048 bytes
pub fn vobsub_pair(
    header: &[&str],
    streams: &[(u8, &str)],
    cues: &[VobSubCue],
) -> (String, Vec<u8>) {
    let mut sub = Vec::new();
    let mut places = Vec::new();
    for cue in cues {
        places.push(sub.len());
        let mut pack = PACK_HEADER.to_vec();
        pack.extend(pes_packet(cue));
        let padding = PACK_BYTES - pack.len() - 6;
        pack.extend(PADDING_STREAM);
        pack.extend((padding as u16).to_be_bytes());
        pack.resize(PACK_BYTES, 0xFF);
        sub.extend(pack);
    }

    let mut index = format!("{INDEX_FIRST_LINE}\n");
    for line in header {
        let _ = writeln!(index, "{line}");
    }
    for (stream, language) in streams {
        let _ = writeln!(index, "\nid: {language}, index: {stream}");
        let of_stream = cues
            .iter()
            .zip(&places)
            .filter(|(cue, _)| cue.stream == *stream);
        for (cue, place) in of_stream {
            let (hours, rest) = (cue.millis / 3_600_000, cue.millis % 3_600_000);
            let (minutes, rest) = (rest / 60_000, rest % 60_000);
            let (seconds, millis) = (rest / 1000, rest % 1000);
            let _ = writeln!(
                index,
                "timestamp: {hours:02}:{minutes:02}:{seconds:02}:{millis:03}, filepos: {place:09x}"
            );
        }
    }

    (index, sub)
}
