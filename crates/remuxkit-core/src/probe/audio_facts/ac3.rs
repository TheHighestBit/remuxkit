use std::io::{self, SeekFrom};

use bitstream_io::BitRead;

use super::{
    AudioFacts, Bits, ExtendedSurround, FirstFrame, ObjectLayout, SURROUND_EX_MODE,
    atmos_from_layout, bit_reader, invalid_data, read_program_assignment,
};

const AC3_SYNC_WORD: [u8; 2] = [0x0B, 0x77];

/// A syncframe holds at least the sync info and the start of the bit
/// stream information
const AC3_HEADER_BYTES: usize = 7;

const AC3_LAST_BSID: u8 = 10;
const EAC3_LAST_BSID: u8 = 16;

/// The `bsid` of AC-3's alternate bit stream syntax (ETSI TS 102 366
/// Annex D)
const AC3_ALTERNATE_BSID: u8 = 6;

/// AC-3 bit rates in kbit/s by `frmsizecod / 2`
const AC3_BIT_RATES: [usize; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// `acmod` 6 is 2/2. It is the first with two surround channels
const ACMOD_TWO_SURROUNDS: u8 = 6;

/// The E-AC-3 `strmtyp` of a dependent substream
const EAC3_DEPENDENT: u8 = 1;

/// Atmos needs JOC in at least one access unit out of this many
const JOC_ONE_IN: usize = 8;

const EMDF_SYNC_WORD: u16 = 0x5838;

/// The EMDF payload ids of object audio metadata and joint object coding
/// (ETSI TS 103 420)
const EMDF_PAYLOAD_OAMD: u32 = 11;
const EMDF_PAYLOAD_JOC: u32 = 14;

/// The samples of each channel in an audio block (ATSC A/52)
const BLOCK_SAMPLES: u32 = 256;

/// The audio blocks of an AC-3 syncframe, and of an E-AC-3 syncframe at a
/// reduced rate (ATSC A/52)
const AC3_BLOCKS: u32 = 6;

/// The sample rates of `fscod` (ATSC A/52)
const RATES: [u32; 3] = [48_000, 44_100, 32_000];

/// The sample rates of E-AC-3's `fscod2`, which an `fscod` of 3 calls for
/// (ATSC A/52, Annex E)
const HALF_RATES: [u32; 3] = [24_000, 22_050, 16_000];

/// Dialnorm and Surround EX come from the first access unit. Objects and
/// the bed come from the first object audio metadata. Bytes ahead of the
/// first syncframe are passed over (`first_syncframe_at`)
pub(super) fn read_ac3_facts(frames: &[u8]) -> AudioFacts {
    let mut facts = AudioFacts {
        starts_with_a_frame: syncframe_bytes(frames).is_some_and(|bytes| bytes <= frames.len()),
        ..AudioFacts::default()
    };
    let mut units = 0;
    let mut units_with_joc = 0;
    let mut joc_in_unit = false;
    let mut layout = None;

    let mut rest = &frames[first_syncframe_at(frames)..];
    while let Some((frame, after)) = split_syncframe(rest) {
        rest = after;
        let Ok(header) = read_syncframe_header(frame) else {
            break;
        };

        if header.starts_unit {
            if units == 0 {
                facts.dialnorm = Some(dialnorm_db(header.dialnorm));
                facts.extended_surround =
                    header.surround_ex.then_some(ExtendedSurround::SurroundEx);
                facts.first_frame = header.rate.map(|rate| FirstFrame {
                    samples: header.blocks * BLOCK_SAMPLES,
                    rate,
                    source_bits: None,
                });
            }

            units += 1;
            joc_in_unit = false;
        }

        let payloads = read_emdf_payloads(frame);
        if payloads.joc && !joc_in_unit && units > 0 {
            joc_in_unit = true;
            units_with_joc += 1;
        }

        layout = layout.or(payloads.oamd);
    }

    if units_with_joc > 0 && units_with_joc * JOC_ONE_IN >= units {
        facts.spatial = atmos_from_layout(layout);
    }

    facts
}

/// Where the first syncframe of `frames` starts that a second syncframe
/// follows end to end, or that ends `frames`. A sync word in bytes that are
/// no frame seldom has a syncframe at the length its header states. 0
/// where no syncframe follows another
fn first_syncframe_at(frames: &[u8]) -> usize {
    let followed = |at: usize| {
        let bytes = syncframe_bytes(&frames[at..])?;
        let next = frames.get(at + bytes..)?;

        Some(next.is_empty() || next.starts_with(&AC3_SYNC_WORD))
    };

    (0..frames.len())
        .find(|at| followed(*at) == Some(true))
        .unwrap_or(0)
}

/// The channels an access unit carries: those of its first syncframe, and
/// those each E-AC-3 dependent substream after it adds. `None` when `unit`
/// does not start with a syncframe whose header reads
pub(super) fn read_ac3_channels(unit: &[u8]) -> Option<u32> {
    let (first, mut rest) = split_syncframe(unit)?;
    let mut channels = read_syncframe_header(first).ok()?.channels;
    while let Some((frame, after)) = split_syncframe(rest) {
        rest = after;
        match read_syncframe_header(frame) {
            Ok(header) if header.dependent => channels |= header.channels,
            _ => break,
        }
    }

    let pairs = channels & CHANMAP_PAIRS;

    Some(channels.count_ones() + pairs.count_ones())
}

/// The `chanmap` bits of the left, centre and right channels, the left and
/// right surrounds, the centre surround and the LFE (ETSI TS 102 366
/// Annex E). The first channel is the high bit
const CHANMAP_L: u16 = 1 << 15;
const CHANMAP_C: u16 = 1 << 14;
const CHANMAP_R: u16 = 1 << 13;
const CHANMAP_LS: u16 = 1 << 12;
const CHANMAP_RS: u16 = 1 << 11;
const CHANMAP_CS: u16 = 1 << 8;
const CHANMAP_LFE: u16 = 1;

/// The `chanmap` bits that each stand for a pair of channels
const CHANMAP_PAIRS: u16 = 1 << 10 | 1 << 9 | 1 << 6 | 1 << 5 | 1 << 4 | 1 << 2;

/// The channels of each `acmod`, as `chanmap` bits. `acmod` 0 is two mono
/// programmes
const ACMOD_CHANNELS: [u16; 8] = [
    CHANMAP_L | CHANMAP_R,
    CHANMAP_C,
    CHANMAP_L | CHANMAP_R,
    CHANMAP_L | CHANMAP_C | CHANMAP_R,
    CHANMAP_L | CHANMAP_R | CHANMAP_CS,
    CHANMAP_L | CHANMAP_C | CHANMAP_R | CHANMAP_CS,
    CHANMAP_L | CHANMAP_R | CHANMAP_LS | CHANMAP_RS,
    CHANMAP_L | CHANMAP_C | CHANMAP_R | CHANMAP_LS | CHANMAP_RS,
];

/// The channels of `acmod` and of the LFE when `lfeon`, as `chanmap` bits
fn coded_channels(acmod: u8, lfeon: bool) -> u16 {
    ACMOD_CHANNELS[usize::from(acmod)] | if lfeon { CHANMAP_LFE } else { 0 }
}

/// A frame cut short takes all the bytes left. A frame whose stated size
/// is below a header's ends the walk
fn split_syncframe(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let size = syncframe_bytes(bytes)?;

    Some(bytes.split_at(size.min(bytes.len())))
}

/// The bytes of the AC-3 or E-AC-3 syncframe that `bytes` starts with, as
/// its header states them. They may run past `bytes`. `None` where `bytes`
/// starts with no syncframe header, or with one whose stated size is below
/// a header's
pub(super) fn syncframe_bytes(bytes: &[u8]) -> Option<usize> {
    let [s0, s1, b2, b3, b4, b5, ..] = *bytes else {
        return None;
    };

    if [s0, s1] != AC3_SYNC_WORD {
        return None;
    }

    let bsid = b5 >> 3;
    let words = if bsid <= AC3_LAST_BSID {
        ac3_frame_words(b4 >> 6, b4 & 0x3F)?
    } else if bsid <= EAC3_LAST_BSID {
        // frmsiz
        ((usize::from(b2 & 0x07) << 8) | usize::from(b3)) + 1
    } else {
        return None;
    };

    let size = words * 2;

    (size >= AC3_HEADER_BYTES).then_some(size)
}

fn ac3_frame_words(fscod: u8, frmsizecod: u8) -> Option<usize> {
    let kbps = *AC3_BIT_RATES.get(usize::from(frmsizecod / 2))?;
    match fscod {
        // 48 kHz and 32 kHz
        0 => Some(kbps * 2),
        2 => Some(kbps * 3),
        // 44.1 kHz rounds down. An odd code takes one word more
        1 => Some(kbps * 1000 * 1536 / 44_100 / 16 + usize::from(frmsizecod & 1)),
        _ => None,
    }
}

struct SyncframeHeader {
    /// An AC-3 frame starts an access unit. So does E-AC-3's independent
    /// substream 0
    starts_unit: bool,
    /// The frame is an E-AC-3 dependent substream
    dependent: bool,
    /// The frame's channels, as `chanmap` bits. A dependent substream's
    /// `chanmap` gives them when it has one
    channels: u16,
    dialnorm: u8,
    surround_ex: bool,
    /// The audio blocks of the frame
    blocks: u32,
    /// The sample rate in Hz. `None` for a reserved code
    rate: Option<u32>,
}

fn read_syncframe_header(frame: &[u8]) -> io::Result<SyncframeHeader> {
    let Some(&bsid_byte) = frame.get(5) else {
        return Err(invalid_data("syncframe cut short"));
    };

    let mut r = bit_reader(frame);
    if bsid_byte >> 3 <= AC3_LAST_BSID {
        read_ac3_bsi(&mut r)
    } else {
        read_eac3_bsi(&mut r)
    }
}

fn read_ac3_bsi(r: &mut Bits) -> io::Result<SyncframeHeader> {
    // syncword and crc1
    r.skip(16 + 16)?;
    let fscod = r.read::<2, u8>()?;
    r.skip(6)?; // frmsizecod
    let bsid = r.read::<5, u8>()?;
    r.skip(3)?; // bsmod
    let acmod = r.read::<3, u8>()?;
    skip_ac3_mix_levels(r, acmod)?;
    let lfeon = r.read_bit()?;
    let dialnorm = r.read::<5, u8>()?;
    skip_ac3_programme_info(r)?;
    if acmod == 0 {
        // dialnorm2 and the second programme of dual mono
        r.skip(5)?;
        skip_ac3_programme_info(r)?;
    }

    r.skip(2)?; // copyrightb and origbs
    let mut dsurexmod = 0;
    if bsid == AC3_ALTERNATE_BSID {
        if r.read_bit()? {
            // xbsi1: dmixmod and four mix levels
            r.skip(2 + 3 * 4)?;
        }

        if r.read_bit()? {
            dsurexmod = r.read::<2, u8>()?;
        }
    }

    Ok(SyncframeHeader {
        starts_unit: true,
        dependent: false,
        channels: coded_channels(acmod, lfeon),
        dialnorm,
        surround_ex: is_surround_ex(acmod, dsurexmod),
        blocks: AC3_BLOCKS,
        rate: RATES.get(usize::from(fscod)).copied(),
    })
}

/// `acmod` says which of `cmixlev`, `surmixlev` and `dsurmod` are there
fn skip_ac3_mix_levels(r: &mut Bits, acmod: u8) -> io::Result<()> {
    if acmod & 1 != 0 && acmod != 1 {
        r.skip(2)?;
    }

    if acmod & 4 != 0 {
        r.skip(2)?;
    }

    if acmod == 2 {
        r.skip(2)?;
    }

    Ok(())
}

/// A flag comes before each of `compr`, `langcod` and `audprodi`
fn skip_ac3_programme_info(r: &mut Bits) -> io::Result<()> {
    for field_bits in [8, 8, 7] {
        if r.read_bit()? {
            r.skip(field_bits)?;
        }
    }

    Ok(())
}

/// Reads up to `dsurexmod` (ETSI TS 102 366 Annex E)
fn read_eac3_bsi(r: &mut Bits) -> io::Result<SyncframeHeader> {
    r.skip(16)?;
    let strmtyp = r.read::<2, u8>()?;
    let substreamid = r.read::<3, u8>()?;
    r.skip(11)?;
    let fscod = r.read::<2, u8>()?;
    let (blocks, rate) = if fscod == 3 {
        let fscod2 = r.read::<2, u8>()?;
        (AC3_BLOCKS, HALF_RATES.get(usize::from(fscod2)).copied())
    } else {
        let numblkscod = r.read::<2, u8>()?;
        (
            [1, 2, 3, 6][usize::from(numblkscod)],
            Some(RATES[usize::from(fscod)]),
        )
    };
    let acmod = r.read::<3, u8>()?;
    let lfeon = r.read_bit()?;
    r.skip(5)?;
    let dialnorm = r.read::<5, u8>()?;
    if r.read_bit()? {
        r.skip(8)?; // compr
    }

    if acmod == 0 {
        r.skip(5)?; // dialnorm2
        if r.read_bit()? {
            r.skip(8)?; // compr2
        }
    }

    let dependent = strmtyp == EAC3_DEPENDENT;
    let mut channels = coded_channels(acmod, lfeon);
    if dependent && r.read_bit()? {
        channels = r.read::<16, u16>()?; // chanmap
    }

    if r.read_bit()? {
        skip_eac3_mixing_metadata(r, strmtyp, acmod, lfeon, blocks)?;
    }

    let mut dsurexmod = 0;
    if r.read_bit()? {
        // bsmod, copyrightb and origbs
        r.skip(3 + 2)?;
        if acmod == 2 {
            r.skip(2 + 2)?; // dsurmod and dheadphonmod
        }

        if acmod >= ACMOD_TWO_SURROUNDS {
            dsurexmod = r.read::<2, u8>()?;
        }
    }

    Ok(SyncframeHeader {
        starts_unit: !dependent && substreamid == 0,
        dependent,
        channels,
        dialnorm,
        surround_ex: is_surround_ex(acmod, dsurexmod),
        blocks,
        rate,
    })
}

/// The fields behind `mixmdate`
fn skip_eac3_mixing_metadata(
    r: &mut Bits,
    strmtyp: u8,
    acmod: u8,
    lfeon: bool,
    blocks: u32,
) -> io::Result<()> {
    if acmod > 2 {
        r.skip(2)?; // dmixmod
    }

    if acmod & 1 != 0 && acmod > 2 {
        r.skip(3 + 3)?; // ltrtcmixlev and lorocmixlev
    }

    if acmod & 4 != 0 {
        r.skip(3 + 3)?; // ltrtsurmixlev and lorosurmixlev
    }

    if lfeon && r.read_bit()? {
        r.skip(5)?; // lfemixlevcod
    }

    if strmtyp != 0 {
        return Ok(());
    }

    let programmes = if acmod == 0 { 2 } else { 1 };
    // pgmscl of each programme and extpgmscl
    for _ in 0..programmes + 1 {
        if r.read_bit()? {
            r.skip(6)?;
        }
    }

    match r.read::<2, u8>()? {
        1 => r.skip(5)?,
        2 => r.skip(12)?,
        3 => {
            let mixdeflen = r.read::<5, u32>()?;
            r.skip((mixdeflen + 2) * 8)?;
        }
        _ => {}
    }

    if acmod < 2 {
        // panmean and paninfo of each programme
        for _ in 0..programmes {
            if r.read_bit()? {
                r.skip(8 + 6)?;
            }
        }
    }

    if r.read_bit()? {
        // several blocks have a flag before each blkmixcfginfo
        if blocks == 1 {
            r.skip(5)?;
        } else {
            for _ in 0..blocks {
                if r.read_bit()? {
                    r.skip(5)?;
                }
            }
        }
    }

    Ok(())
}

/// Surround EX needs two surround channels to matrix the back into
fn is_surround_ex(acmod: u8, dsurexmod: u8) -> bool {
    acmod >= ACMOD_TWO_SURROUNDS && dsurexmod == SURROUND_EX_MODE
}

/// A dialnorm code of 1 to 31 is that many dB below full scale. Code 0 is
/// reserved. It reads as 31
fn dialnorm_db(code: u8) -> i8 {
    if code == 0 { -31 } else { -(code as i8) }
}

#[derive(Debug, Default)]
struct EmdfPayloads {
    joc: bool,
    oamd: Option<ObjectLayout>,
}

/// An EMDF container may start at any bit of `frame`. So each bit is
/// tried. A container's fields must fill its length to the byte
fn read_emdf_payloads(frame: &[u8]) -> EmdfPayloads {
    let mut found = EmdfPayloads::default();
    let mut bit = 0;
    while bit + 32 <= frame.len() * 8 {
        if bits16_at(frame, bit) == EMDF_SYNC_WORD
            && let Ok((payloads, end)) = read_emdf_container(frame, bit)
        {
            found.joc |= payloads.joc;
            found.oamd = found.oamd.or(payloads.oamd);
            bit = end;
            continue;
        }

        bit += 1;
    }

    found
}

/// Bits past the end of `bytes` read as zeros
fn bits16_at(bytes: &[u8], bit: usize) -> u16 {
    let byte = |i: usize| u32::from(bytes.get(bit / 8 + i).copied().unwrap_or(0));
    let window = (byte(0) << 16) | (byte(1) << 8) | byte(2);

    (window >> (8 - bit % 8)) as u16
}

/// The container's sync word starts at bit `bit` of `frame`. The bit after
/// the container comes back with its payloads
fn read_emdf_container(frame: &[u8], bit: usize) -> io::Result<(EmdfPayloads, usize)> {
    let mut r = bit_reader(&frame[bit / 8..]);
    r.skip((bit % 8) as u32 + 16)?;
    // emdf_container_length counts bytes
    let length = u64::from(r.read::<16, u16>()?);
    let end = r.position_in_bits()? + length * 8;
    if end > (frame.len() - bit / 8) as u64 * 8 {
        return Err(invalid_data("EMDF container longer than its frame"));
    }

    // a version of 3 or more is unknown
    if r.read::<2, u32>()? != 0 {
        return Err(invalid_data("EMDF version"));
    }

    if r.read::<3, u32>()? == 7 {
        read_variable_bits(&mut r, 3)?; // key_id
    }

    let mut payloads = EmdfPayloads::default();
    loop {
        let id = r.read::<5, u32>()?;
        if id == 0 {
            break;
        }

        if id == 0x1F {
            // the id goes on past 31, beyond the ids read here
            read_variable_bits(&mut r, 5)?;
        }

        skip_emdf_payload_config(&mut r)?;
        let size = u64::from(read_variable_bits(&mut r, 8)?);
        let payload_end = r.position_in_bits()? + size * 8;
        if payload_end > end {
            return Err(invalid_data("EMDF payload longer than its container"));
        }

        match id {
            EMDF_PAYLOAD_OAMD => payloads.oamd = read_oamd(&mut r).ok(),
            EMDF_PAYLOAD_JOC => payloads.joc = true,
            _ => {}
        }

        r.seek_bits(SeekFrom::Start(payload_end))?;
    }

    let primary = r.read::<2, u8>()?;
    let secondary = r.read::<2, u8>()?;
    // a primary length of 0 is reserved
    if primary == 0 {
        return Err(invalid_data("EMDF protection length"));
    }

    let protection_bits = |length: u8| [0u32, 8, 32, 128][usize::from(length)];
    r.skip(protection_bits(primary) + protection_bits(secondary))?;
    let fields_end = r.position_in_bits()?;
    if fields_end > end || end - fields_end >= 8 {
        return Err(invalid_data("EMDF container fields do not fill its length"));
    }

    Ok((payloads, bit - bit % 8 + end as usize))
}

/// EMDF's `variable_bits(n)`. A 1 bit after a group of `n` bits says
/// another group follows. A value past 32 bits is refused
fn read_variable_bits(r: &mut Bits, n: u32) -> io::Result<u32> {
    let mut value = 0u64;
    loop {
        value += r.read_var::<u64>(n)?;
        let Ok(fitting) = u32::try_from(value) else {
            return Err(invalid_data("EMDF variable bits past 32 bits"));
        };

        if !r.read_bit()? {
            return Ok(fitting);
        }

        value = (value << n) + (1 << n);
    }
}

fn skip_emdf_payload_config(r: &mut Bits) -> io::Result<()> {
    let sample_offset = r.read_bit()?;
    if sample_offset {
        r.skip(11 + 1)?; // smploffst and a reserved bit
    }

    if r.read_bit()? {
        read_variable_bits(r, 11)?; // duration
    }

    if r.read_bit()? {
        read_variable_bits(r, 2)?; // groupid
    }

    // codecdatae must be 0
    if r.read_bit()? {
        return Err(invalid_data("EMDF codec data"));
    }

    let discard_unknown_payload = r.read_bit()?;
    if !discard_unknown_payload {
        let mut frame_aligned = false;
        if !sample_offset {
            frame_aligned = r.read_bit()?;
            if frame_aligned {
                r.skip(2)?; // create_duplicate and remove_duplicate
            }
        }

        if sample_offset || frame_aligned {
            r.skip(5 + 2)?; // priority and proc_allowed
        }
    }

    Ok(())
}

/// Reads an object audio metadata payload up to its program assignment
fn read_oamd(r: &mut Bits) -> io::Result<ObjectLayout> {
    if r.read::<2, u8>()? == 3 {
        r.skip(3)?; // oa_md_version_bits_ext
    }

    let mut objects = r.read::<5, u32>()? + 1;
    if objects == 32 {
        objects += r.read::<7, u32>()?;
    }

    read_program_assignment(r, objects)
}

#[cfg(test)]
mod tests {
    use bitstream_io::{BigEndian, BitWrite, BitWriter};

    use super::*;
    use crate::probe::SpatialAudio;
    use crate::probe::audio_facts::tests::{EAC3_5_1, EAC3_JOC, atmos_with};
    use crate::probe::audio_facts::{AudioFactsCodec, read_audio_facts};
    use crate::testing;

    /// One second of a tone in `layout` at `rate`. The linked ffmpeg
    /// encodes it to `codec` with `options`
    fn encoded(codec: &str, layout: &str, rate: u32, options: &[&str]) -> Vec<u8> {
        let tone = format!("sine=frequency=440:duration=1:sample_rate={rate}");
        let output = (testing::ffmpeg().blocking_command())
            .args(["-v", "error", "-f", "lavfi", "-i", &tone])
            .args(["-ch_layout", layout, "-c:a", codec])
            .args(options)
            .args(["-f", codec, "pipe:1"])
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{printed}");

        output.stdout
    }

    /// The encoders write dialnorm and the Surround EX mode. Some streams
    /// carry the metadata that comes before them
    #[test]
    fn reads_dialnorm_and_surround_ex_from_encoded_streams() {
        let mixing = ["-dmix_mode", "ltrt", "-ltrt_cmixlev", "0.707"];
        let mixing = [&mixing[..], &["-loro_surmixlev", "0.5"]].concat();
        let production = ["-mixing_level", "100", "-room_type", "large"];
        let ex_on = ["-dsurex_mode", "on"];
        let dolby_surround = ["-dsur_mode", "on", "-dialnorm", "-12"];
        // six blocks of 256 samples at 48 kHz, as each encoder writes them
        let facts = |surround_ex: bool, dialnorm: i8| AudioFacts {
            spatial: SpatialAudio::None,
            extended_surround: surround_ex.then_some(ExtendedSurround::SurroundEx),
            dialnorm: Some(dialnorm),
            first_frame: Some(FirstFrame {
                samples: 1536,
                rate: 48_000,
                source_bits: None,
            }),
            starts_with_a_frame: true,
        };
        let cases = [
            (
                "ac3",
                "5.1(side)",
                [&ex_on[..], &mixing, &["-dialnorm", "-20"]].concat(),
                facts(true, -20),
            ),
            (
                "ac3",
                "5.1(side)",
                vec!["-dsurex_mode", "dpliiz"],
                facts(false, -31),
            ),
            ("ac3", "stereo", dolby_surround.to_vec(), facts(false, -12)),
            (
                "eac3",
                "5.1(side)",
                [&ex_on[..], &mixing, &production, &["-dialnorm", "-24"]].concat(),
                facts(true, -24),
            ),
            (
                "eac3",
                "5.1(side)",
                vec!["-dsurex_mode", "off"],
                facts(false, -31),
            ),
            ("eac3", "stereo", dolby_surround.to_vec(), facts(false, -12)),
        ];

        for (codec, layout, options, expected) in cases {
            let frames = encoded(codec, layout, 48_000, &options);
            let codec_of = AudioFactsCodec::from_codec_name(codec).unwrap();
            let read = read_audio_facts(codec_of, &frames);
            assert_eq!(read, expected, "{codec} {layout} {options:?}");
        }
    }

    /// An access unit's channels come from its first syncframe. The E-AC-3
    /// dependent substream after it adds its own
    #[test]
    fn reads_the_channels_of_an_access_unit() {
        for (codec, layout, channels) in [
            ("ac3", "mono", 1),
            ("ac3", "stereo", 2),
            ("ac3", "5.1(side)", 6),
            ("ac3", "4.0", 4),
            ("eac3", "5.1(side)", 6),
            ("eac3", "2.1", 3),
        ] {
            let frames = encoded(codec, layout, 48_000, &[]);
            assert_eq!(
                read_ac3_channels(&frames),
                Some(channels),
                "{codec} {layout}"
            );
        }

        // 7.1: a 5.1 independent substream, and a dependent one whose
        // chanmap holds the back pair
        let (independent, _) = split_syncframe(EAC3_5_1).unwrap();
        let back_pair = 1 << 9;
        let unit = [independent, &dependent_syncframe(back_pair)].concat();
        assert_eq!(read_ac3_channels(independent), Some(6));
        assert_eq!(read_ac3_channels(&unit), Some(8));
        assert_eq!(read_ac3_channels(&[0; 8]), None);
    }

    /// An E-AC-3 dependent syncframe of 16 bytes whose chanmap is `chanmap`,
    /// with no audio
    fn dependent_syncframe(chanmap: u16) -> Vec<u8> {
        let mut writer = BitWriter::endian(Vec::new(), BigEndian);
        writer.write::<16, u16>(0x0B77).unwrap();
        writer.write::<2, u8>(EAC3_DEPENDENT).unwrap();
        writer.write::<3, u8>(0).unwrap(); // substreamid
        writer.write::<11, u16>(7).unwrap(); // frmsiz: 8 words
        writer.write::<2, u8>(0).unwrap(); // 48 kHz
        writer.write::<2, u8>(3).unwrap(); // six blocks
        writer.write::<3, u8>(2).unwrap(); // acmod 2/0
        writer.write_bit(false).unwrap(); // lfeon
        writer.write::<5, u8>(16).unwrap(); // bsid
        writer.write::<5, u8>(31).unwrap(); // dialnorm
        writer.write_bit(false).unwrap(); // compre
        writer.write_bit(true).unwrap(); // chanmape
        writer.write::<16, u16>(chanmap).unwrap();
        writer.byte_align().unwrap();
        let mut frame = writer.into_writer();
        frame.resize(16, 0);

        frame
    }

    /// An E-AC-3 independent syncframe of 16 bytes at `fscod`, whose next
    /// two bits are `numblkscod`, or `fscod2` where `fscod` is 3. It holds
    /// no audio
    fn independent_syncframe(fscod: u8, code: u8) -> Vec<u8> {
        let mut writer = BitWriter::endian(Vec::new(), BigEndian);
        writer.write::<16, u16>(0x0B77).unwrap();
        writer.write::<2, u8>(0).unwrap(); // strmtyp
        writer.write::<3, u8>(0).unwrap(); // substreamid
        writer.write::<11, u16>(7).unwrap(); // frmsiz: 8 words
        writer.write::<2, u8>(fscod).unwrap();
        writer.write::<2, u8>(code).unwrap();
        writer.write::<3, u8>(2).unwrap(); // acmod 2/0
        writer.write_bit(false).unwrap(); // lfeon
        writer.write::<5, u8>(16).unwrap(); // bsid
        writer.write::<5, u8>(31).unwrap(); // dialnorm
        writer.byte_align().unwrap();
        let mut frame = writer.into_writer();
        frame.resize(16, 0);

        frame
    }

    /// An AC-3 syncframe holds six blocks of 256 samples. An E-AC-3
    /// syncframe holds the blocks `numblkscod` names: one, two, three or
    /// six. At a reduced rate, which `fscod2` names, it holds six (ATSC
    /// A/52, Annex E)
    #[test]
    fn the_first_frame_gives_its_samples_and_its_rate() {
        let first = |frames: &[u8], codec: AudioFactsCodec| {
            let frame = read_audio_facts(codec, frames).first_frame.unwrap();
            (frame.samples, frame.rate)
        };
        for rate in [48_000, 44_100, 32_000] {
            let stream = encoded("ac3", "stereo", rate, &[]);
            assert_eq!(first(&stream, AudioFactsCodec::Ac3), (1536, rate));
        }

        let eac3 = |fscod, code| first(&independent_syncframe(fscod, code), AudioFactsCodec::Eac3);
        assert_eq!(eac3(0, 0), (256, 48_000));
        assert_eq!(eac3(0, 1), (512, 48_000));
        assert_eq!(eac3(1, 2), (768, 44_100));
        assert_eq!(eac3(2, 3), (1536, 32_000));
        assert_eq!(eac3(3, 0), (1536, 24_000));
        assert_eq!(eac3(3, 1), (1536, 22_050));
        assert_eq!(eac3(3, 2), (1536, 16_000));
        // a reserved `fscod2` names no rate
        let reserved = read_audio_facts(AudioFactsCodec::Eac3, &independent_syncframe(3, 3));
        assert_eq!(reserved.first_frame, None);
    }

    /// Every AC-3 syncframe is found at each sample rate. At 44.1 kHz an
    /// odd frame size code takes one word more
    #[test]
    fn splits_ac3_syncframes_at_each_sample_rate() {
        for rate in [48_000, 44_100, 32_000] {
            let stream = encoded("ac3", "stereo", rate, &[]);
            let mut sizes = Vec::new();
            let mut rest = &stream[..];
            while let Some((frame, after)) = split_syncframe(rest) {
                assert_eq!(frame[..2], AC3_SYNC_WORD, "{rate}");
                sizes.push(frame.len());
                rest = after;
            }

            assert!(rest.is_empty() && sizes.len() > 1, "{rate}: {sizes:?}");
            sizes.dedup();
            assert_eq!(sizes.len() > 1, rate == 44_100, "{rate}: {sizes:?}");
        }
    }

    /// A dependent substream's JOC counts for its access unit. Atmos needs
    /// JOC in an eighth of the access units
    #[test]
    fn atmos_needs_joc_in_an_eighth_of_the_access_units() {
        // the frame marked as a dependent substream by its `strmtyp`
        let mut dependent_joc = EAC3_JOC.to_vec();
        dependent_joc[2] = (dependent_joc[2] & 0x3F) | (EAC3_DEPENDENT << 6);
        let stream = |first_unit: &[&[u8]], plain_units: usize| {
            let mut frames = first_unit.concat();
            frames.extend(EAC3_5_1.repeat(plain_units));
            read_ac3_facts(&frames)
        };

        let with_dependent_joc = stream(&[EAC3_5_1, &dependent_joc], 7);
        assert_eq!(with_dependent_joc.spatial, atmos_with(15, "LFE"));
        assert_eq!(with_dependent_joc.dialnorm, Some(-29));
        assert_eq!(stream(&[EAC3_JOC], 7).spatial, atmos_with(15, "LFE"));
        let too_few = stream(&[EAC3_5_1, &dependent_joc], 8);
        assert_eq!(too_few.spatial, SpatialAudio::None);
    }

    /// An E-AC-3 header that states a frame of one word ends the walk. The
    /// frames before it keep their facts
    #[test]
    fn stops_at_a_frame_shorter_than_its_header() {
        // `frmsiz` 0 and `bsid` 16
        let one_word = [0x0B, 0x77, 0x00, 0x00, 0x00, 0x80];
        assert_eq!(read_ac3_facts(&one_word), AudioFacts::default());
        let after_a_frame = read_ac3_facts(&[EAC3_5_1, &one_word].concat());
        assert_eq!(after_a_frame.dialnorm, Some(-29));
    }
}
