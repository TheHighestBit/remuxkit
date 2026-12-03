use std::io;

use bitstream_io::BitRead;

use super::{
    AudioFacts, Bits, ExtendedSurround, ObjectLayout, SURROUND_EX_MODE, atmos_from_layout,
    bit_reader, read_program_assignment,
};

const TRUEHD_MAJOR_SYNC: [u8; 4] = [0xF8, 0x72, 0x6F, 0xBA];
const MLP_MAJOR_SYNC: [u8; 4] = [0xF8, 0x72, 0x6F, 0xBB];
const TRUEHD_SIGNATURE: u16 = 0xB752;

/// Where the major sync lies in an access unit that has one: after the
/// unit's length and its input timing
const MAJOR_SYNC_AT: usize = 4;

/// Whether `bytes` start with an access unit that has the major sync
/// `major_sync`. ffmpeg's parser passes over the bytes ahead of the first
/// such unit (`libavcodec/mlp_parser.c`)
pub(super) fn starts_with_a_major_sync(bytes: &[u8], major_sync: [u8; 4]) -> bool {
    bytes.get(MAJOR_SYNC_AT..MAJOR_SYNC_AT + 4) == Some(&major_sync)
}

/// The major sync of a bare file of ffprobe's format `format`, TrueHD or
/// MLP
pub(super) fn major_sync_of_format(format: &str) -> Option<[u8; 4]> {
    match format {
        "truehd" => Some(TRUEHD_MAJOR_SYNC),
        "mlp" => Some(MLP_MAJOR_SYNC),
        _ => None,
    }
}

/// The `substream_info` bit of a 16-channel presentation. Atmos is
/// carried in that presentation
const TRUEHD_16CH_PRESENTATION: u8 = 0x80;

/// The bit of the 8-channel presentation's assignment for Ls and Rs
const TRUEHD_LS_RS: u16 = 1 << 3;

/// The first major sync with the right signature gives the facts
pub(super) fn read_truehd_facts(frames: &[u8]) -> AudioFacts {
    let starts_with_a_frame = starts_with_a_major_sync(frames, TRUEHD_MAJOR_SYNC);
    let mut rest = frames;
    while let Some(at) = rest.windows(4).position(|w| w == TRUEHD_MAJOR_SYNC) {
        if let Some(facts) = read_major_sync(&rest[at..]) {
            return AudioFacts {
                starts_with_a_frame,
                ..facts
            };
        }

        rest = &rest[at + 1..];
    }

    AudioFacts {
        starts_with_a_frame,
        ..AudioFacts::default()
    }
}

/// `None` when the signature is wrong. A 16-channel presentation without
/// its extra channel meaning is Atmos without objects or a bed
fn read_major_sync(sync: &[u8]) -> Option<AudioFacts> {
    let mut r = bit_reader(sync);
    // the sync, then the format info up to the 8-channel modifier
    r.skip(32 + 4 + 1 + 1 + 2 + 2 + 2 + 5).ok()?;
    let modifier = r.read::<2, u8>().ok()?;
    let assignment = r.read::<13, u16>().ok()?;
    if r.read::<16, u16>().ok()? != TRUEHD_SIGNATURE {
        return None;
    }

    let surround_ex = modifier == SURROUND_EX_MODE && assignment & TRUEHD_LS_RS != 0;
    let mut facts = AudioFacts {
        extended_surround: surround_ex.then_some(ExtendedSurround::SurroundEx),
        ..AudioFacts::default()
    };
    // the fields up to substream_info
    let substream_info = (r.skip(16 + 16 + 16 + 4 + 2 + 2)).and_then(|()| r.read::<8, u8>());
    if substream_info.is_ok_and(|info| info & TRUEHD_16CH_PRESENTATION != 0) {
        facts.spatial = atmos_from_layout(read_16ch_channel_meaning(&mut r).ok().flatten());
    }

    Some(facts)
}

/// The extra channel meaning holds the objects and the bed. `None`
/// without it
fn read_16ch_channel_meaning(r: &mut Bits) -> io::Result<Option<ObjectLayout>> {
    // channel_meaning up to extra_channel_meaning_present
    r.skip(63)?;
    if !r.read_bit()? {
        return Ok(None);
    }

    // extra_channel_meaning_length, 16ch_dialogue_norm and 16ch_mix_level
    r.skip(4 + 5 + 6)?;
    let channels = r.read::<5, u32>()? + 1;

    read_program_assignment(r, channels).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::audio_facts::tests::{TRUEHD_ATMOS, atmos_with};

    /// The 8-channel modifier says Surround EX. It counts only with Ls and
    /// Rs
    #[test]
    fn reads_surround_ex_from_the_8_channel_modifier() {
        // The format info starts at byte 8. Its bits 17 and 18 hold the
        // modifier. Its bit 28 holds Ls and Rs
        let with = |modifier: u8, ls_rs: bool| {
            let mut unit = TRUEHD_ATMOS.to_vec();
            unit[10] = (unit[10] & !0x60) | (modifier << 5);
            unit[11] = if ls_rs {
                unit[11] | 0x08
            } else {
                unit[11] & !0x08
            };
            read_truehd_facts(&unit)
        };

        let surround_ex = with(SURROUND_EX_MODE, true);
        let expected = Some(ExtendedSurround::SurroundEx);
        assert_eq!(surround_ex.extended_surround, expected);
        assert_eq!(surround_ex.spatial, atmos_with(11, "LFE"));
        assert_eq!(with(SURROUND_EX_MODE, false).extended_surround, None);
        assert_eq!(with(1, true).extended_surround, None);
    }
}
