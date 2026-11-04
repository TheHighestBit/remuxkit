use hevc_parser::hevc::{SeiMessage, USER_DATA_REGISTERED_ITU_T_35};
use hevc_parser::utils::{
    add_start_code_emulation_prevention_3_byte, clear_start_code_emulation_prevention_3_byte,
};

use super::{Nal, NalBuf, Payload, PayloadBuf};
use crate::probe::{Hdr10Info, MasteringPrimaries};
use crate::static_hdr10::{
    CHROMATICITY_STEPS_PER_UNIT, LUMINANCE_STEPS_PER_NIT, MasteringDisplay, StaticHdr10, in_steps,
};

/// What becomes of an SEI prefix NAL when messages are cut out of it
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Sei {
    /// It holds none of the messages to cut
    Kept,
    /// Its messages cannot be read, so it goes out as it is
    Unread,
    /// It held only messages to cut
    Dropped,
    /// The NAL with the messages cut out
    Trimmed(NalBuf),
}

/// The country code, provider code, provider oriented code, application
/// identifier and version of an HDR10+ ITU-T T.35 message
pub(super) const HDR10PLUS: [u8; 7] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01];

/// The payload type of SMPTE ST 2086's mastering display colour volume
const MASTERING_DISPLAY_COLOUR_VOLUME: u8 = 137;

/// The payload type of the content light level
const CONTENT_LIGHT_LEVEL: u8 = 144;

/// The header of an SEI prefix NAL of layer 0 and temporal id 0
const SEI_PREFIX_HEADER: [u8; 2] = [0x4E, 0x01];

/// dovi_tool's `--drop-hdr10plus` walk over one SEI prefix NAL, header
/// included
pub(crate) fn without_hdr10plus(nal: Nal) -> Sei {
    let mut payload = clear_start_code_emulation_prevention_3_byte(nal);
    if payload.len() < 4 {
        return Sei::Kept;
    }
    let Ok(messages) = SeiMessage::parse_sei_rbsp(&payload) else {
        return Sei::Unread;
    };
    let Some(found) = messages.iter().find(|m| is_hdr10plus(m, &payload)) else {
        return Sei::Kept;
    };
    if messages.len() == 1 {
        return Sei::Dropped;
    }

    payload.drain(found.msg_offset..found.payload_offset + found.payload_size);
    add_start_code_emulation_prevention_3_byte(&mut payload);
    Sei::Trimmed(payload)
}

/// The payload of the ST 2094-40 message in one SEI prefix NAL, header
/// included. It comes without prevention bytes and starts at the country
/// code, as `Hdr10PlusMetadata::parse` reads it. `None` without the message
pub(crate) fn hdr10plus_payload(nal: Nal) -> Option<PayloadBuf> {
    let payload = clear_start_code_emulation_prevention_3_byte(nal);
    if payload.len() < 4 {
        return None;
    }
    let messages = SeiMessage::parse_sei_rbsp(&payload).ok()?;
    let found = messages.iter().find(|m| is_hdr10plus(m, &payload))?;

    payload
        .get(found.payload_offset..found.payload_offset + found.payload_size)
        .map(<[u8]>::to_vec)
}

/// An SEI prefix NAL that holds the ST 2094-40 message of `nal` and no
/// other message. `nal` is an SEI prefix NAL, header included. `None`
/// without the message
pub(crate) fn hdr10plus_alone(nal: Nal) -> Option<NalBuf> {
    let payload = clear_start_code_emulation_prevention_3_byte(nal);
    if payload.len() < 4 {
        return None;
    }
    let messages = SeiMessage::parse_sei_rbsp(&payload).ok()?;
    let found = messages.iter().find(|m| is_hdr10plus(m, &payload))?;
    if messages.len() == 1 {
        return Some(nal.to_vec());
    }

    // the NAL header, the message, and the bit that ends the payload
    let message = payload.get(found.msg_offset..found.payload_offset + found.payload_size)?;
    let mut alone = [&payload[..2], message, &[0x80]].concat();
    add_start_code_emulation_prevention_3_byte(&mut alone);

    Some(alone)
}

/// An SEI prefix NAL that holds one ST 2094-40 message of `payload`.
/// `payload` starts at the country code, as `hdr10plus_payload` gives it
pub(crate) fn hdr10plus_nal(payload: Payload) -> NalBuf {
    sei_nal(USER_DATA_REGISTERED_ITU_T_35, payload)
}

/// The SEI prefix NALs that hold `hdr10`, one message in each. Each has
/// prevention bytes. The light level comes first, as discs and x265 write
/// it. Empty when `hdr10` holds nothing
pub(crate) fn static_hdr10_nals(hdr10: StaticHdr10) -> Vec<NalBuf> {
    let light_level = hdr10.light_level.map(|light| {
        let nits = |value: u32| u16::try_from(value).unwrap_or(u16::MAX).to_be_bytes();
        let payload = [nits(light.max_cll), nits(light.max_fall)].concat();
        (CONTENT_LIGHT_LEVEL, payload)
    });
    let mastering_display = hdr10.mastering_display.map(|display| {
        let payload = mastering_display_payload(display);
        (MASTERING_DISPLAY_COLOUR_VOLUME, payload)
    });

    (light_level.into_iter().chain(mastering_display))
        .map(|(payload_type, payload)| sei_nal(payload_type, &payload))
        .collect()
}

/// The static HDR10 values of the mastering display and the light level
/// messages of `nal`, an SEI prefix NAL with its header and prevention
/// bytes. A value the messages leave out is `None`. `None` without either
/// message, and for a NAL whose messages cannot be read
pub(crate) fn static_hdr10_of(nal: Nal) -> Option<Hdr10Info> {
    let payload = clear_start_code_emulation_prevention_3_byte(nal);
    if payload.len() < 4 {
        return None;
    }
    let messages = SeiMessage::parse_sei_rbsp(&payload).ok()?;

    let mut values = Hdr10Info::default();
    let mut found = false;
    for message in &messages {
        let start = message.payload_offset;
        let Some(body) = payload.get(start..start + message.payload_size) else {
            continue;
        };
        match message.payload_type {
            MASTERING_DISPLAY_COLOUR_VOLUME => {
                let Some(display) = mastering_display_of(body) else {
                    continue;
                };
                values.mastering_primaries = Some(display.primaries);
                values.max_luminance = Some(display.max_luminance);
                values.min_luminance = Some(display.min_luminance);
                found = true;
            }
            CONTENT_LIGHT_LEVEL => {
                let Some([max_cll, max_fall]) = big_endian::<2, 2>(body) else {
                    continue;
                };
                (values.max_cll, values.max_fall) = (Some(max_cll), Some(max_fall));
                found = true;
            }
            _ => {}
        }
    }

    found.then_some(values)
}

/// The mastering display of the SEI message payload `payload`, laid out
/// as `mastering_display_payload` writes it. ffmpeg reads the primaries as
/// green, blue and red too. `None` for a payload shorter than a display
fn mastering_display_of(payload: &[u8]) -> Option<MasteringDisplay> {
    let coordinates = big_endian::<2, 8>(payload)?;
    let [peak, floor] = big_endian::<4, 2>(payload.get(16..)?)?;
    let point = |at: usize| {
        let steps = |coordinate: u32| f64::from(coordinate) / CHROMATICITY_STEPS_PER_UNIT;
        (steps(coordinates[at]), steps(coordinates[at + 1]))
    };

    Some(MasteringDisplay {
        primaries: MasteringPrimaries {
            green: point(0),
            blue: point(2),
            red: point(4),
            white_point: point(6),
        },
        max_luminance: f64::from(peak) / LUMINANCE_STEPS_PER_NIT,
        min_luminance: f64::from(floor) / LUMINANCE_STEPS_PER_NIT,
    })
}

/// The first `N` big-endian numbers of `BYTES` bytes each in `data`.
/// `None` when `data` is shorter
fn big_endian<const BYTES: usize, const N: usize>(data: &[u8]) -> Option<[u32; N]> {
    let data = data.get(..BYTES * N)?;
    let number = |at: usize| {
        let bytes = &data[at * BYTES..][..BYTES];
        (bytes.iter()).fold(0, |number, &byte| (number << 8) | u32::from(byte))
    };

    Some(std::array::from_fn(number))
}

/// `display` as the payload of its SEI message. The green, blue and red
/// primaries and the white point come first, each x then y. A coordinate
/// is 16 bits, in steps of 0.00002. The peak and the floor follow, each 32
/// bits in steps of 0.0001 cd/m². Each value is big-endian
fn mastering_display_payload(display: MasteringDisplay) -> PayloadBuf {
    let chromaticity = |value| {
        let steps = in_steps(value, CHROMATICITY_STEPS_PER_UNIT);
        u16::try_from(steps).unwrap_or(u16::MAX).to_be_bytes()
    };
    let luminance = |value| {
        let steps = in_steps(value, LUMINANCE_STEPS_PER_NIT);
        u32::try_from(steps).unwrap_or(u32::MAX).to_be_bytes()
    };
    let primaries = display.primaries;
    let points = [
        primaries.green,
        primaries.blue,
        primaries.red,
        primaries.white_point,
    ];

    let mut payload: PayloadBuf = (points.into_iter())
        .flat_map(|(x, y)| [chromaticity(x), chromaticity(y)])
        .flatten()
        .collect();
    payload.extend(luminance(display.max_luminance));
    payload.extend(luminance(display.min_luminance));

    payload
}

/// An SEI prefix NAL that holds one message of `payload_type` with
/// `payload`, and the bit that ends the payload. It has prevention bytes.
/// The payload's size takes a byte of 0xFF for each whole 255 bytes, then
/// a byte of the rest (HEVC 7.3.5)
fn sei_nal(payload_type: u8, payload: Payload) -> NalBuf {
    let mut nal = SEI_PREFIX_HEADER.to_vec();
    nal.push(payload_type);
    nal.extend(std::iter::repeat_n(0xFF, payload.len() / 255));
    nal.push((payload.len() % 255) as u8);
    nal.extend_from_slice(payload);
    nal.push(0x80);
    add_start_code_emulation_prevention_3_byte(&mut nal);

    nal
}

/// What becomes of `nal` once its mastering display and light level
/// messages are cut out. `nal` is an SEI prefix NAL, header included
pub(crate) fn without_static_hdr10(nal: Nal) -> Sei {
    let mut payload = clear_start_code_emulation_prevention_3_byte(nal);
    if payload.len() < 4 {
        return Sei::Kept;
    }

    let Ok(messages) = SeiMessage::parse_sei_rbsp(&payload) else {
        return Sei::Unread;
    };
    let is_static = |message: &&SeiMessage| {
        matches!(
            message.payload_type,
            MASTERING_DISPLAY_COLOUR_VOLUME | CONTENT_LIGHT_LEVEL
        )
    };
    let cut: Vec<&SeiMessage> = messages.iter().filter(is_static).collect();
    if cut.is_empty() {
        return Sei::Kept;
    }

    if cut.len() == messages.len() {
        return Sei::Dropped;
    }

    // from the last, so each range is still where it was found
    for message in cut.iter().rev() {
        payload.drain(message.msg_offset..message.payload_offset + message.payload_size);
    }
    add_start_code_emulation_prevention_3_byte(&mut payload);

    Sei::Trimmed(payload)
}

/// `unescaped` is the SEI NAL the message was parsed from, without
/// prevention bytes
fn is_hdr10plus(message: &SeiMessage, unescaped: Nal) -> bool {
    if message.payload_type != USER_DATA_REGISTERED_ITU_T_35 || message.payload_size < 7 {
        return false;
    }
    let start = message.payload_offset;
    unescaped
        .get(start..start + 7)
        .is_some_and(|head| head == HDR10PLUS)
}

#[cfg(test)]
mod tests {
    use hevc_parser::hevc::NAL_SEI_PREFIX;

    use super::*;
    use crate::static_hdr10::tests::{P3_1000_HDR10, P3_1000_PROBED};
    use crate::testing::{self, hevc_source, nals};

    /// An SEI prefix NAL of `messages`, each `(payload type, payload)`
    fn sei(messages: &[(u8, Payload)]) -> NalBuf {
        let mut nal = SEI_PREFIX_HEADER.to_vec();
        for (kind, payload) in messages {
            nal.push(*kind);
            nal.push(payload.len() as u8);
            nal.extend_from_slice(payload);
        }
        nal.push(0x80);
        nal
    }

    /// `nal` as the stream carries it: a 03 behind every 00 00 that a
    /// byte of three or less follows
    fn escaped(mut nal: NalBuf) -> NalBuf {
        add_start_code_emulation_prevention_3_byte(&mut nal);
        nal
    }

    #[test]
    fn the_static_values_read_back_from_the_sei_they_are_written_to() {
        let read: Vec<Hdr10Info> = (static_hdr10_nals(P3_1000_HDR10).iter())
            .filter_map(|nal| static_hdr10_of(nal))
            .collect();
        let [light_level, display] = read[..] else {
            panic!("a NAL each: {read:?}")
        };
        assert_eq!(display.filled_from(light_level), P3_1000_PROBED);

        let user_data = (5, &b"0123456789abcdef-user-data"[..]);
        assert_eq!(static_hdr10_of(&sei(&[user_data])), None);
        let cut_light_level = (CONTENT_LIGHT_LEVEL, &[0x03, 0xE8][..]);
        assert_eq!(static_hdr10_of(&sei(&[cut_light_level])), None);
    }

    #[test]
    fn the_hdr10plus_message_goes_and_the_rest_stays() {
        let hdr10plus: PayloadBuf = HDR10PLUS.iter().copied().chain([1, 2, 3, 4, 5]).collect();
        let other = (5, &b"0123456789abcdef-user-data"[..]);

        assert_eq!(
            without_hdr10plus(&sei(&[(4, &hdr10plus)])),
            Sei::Dropped,
            "alone, the NAL goes"
        );
        assert_eq!(
            without_hdr10plus(&sei(&[other, (4, &hdr10plus)])),
            Sei::Trimmed(sei(&[other])),
            "beside another message, the message goes"
        );
        assert_eq!(
            without_hdr10plus(&sei(&[(4, &hdr10plus), other])),
            Sei::Trimmed(sei(&[other]))
        );
        assert_eq!(without_hdr10plus(&sei(&[other])), Sei::Kept);

        // another ITU-T T.35 message, a Dolby one
        let dolby = [0xB5, 0x00, 0x31, 0x00, 0x01, 0x00, 0x00, 9];
        assert_eq!(without_hdr10plus(&sei(&[(4, &dolby)])), Sei::Kept);
        assert_eq!(without_hdr10plus(&[0x4E, 0x01]), Sei::Kept);
    }

    #[test]
    fn prevention_bytes_come_out_for_the_walk_and_go_back_in() {
        let hdr10plus: PayloadBuf = HDR10PLUS
            .iter()
            .copied()
            .chain([0, 0, 1, 0, 0, 0, 7])
            .collect();
        let other = (5, &[9, 0, 0, 2, 0, 0, 3, 0, 0][..]);
        let plain = sei(&[(4, &hdr10plus), other]);
        let nal = escaped(plain.clone());
        assert!(nal.len() > plain.len(), "the NAL carries prevention bytes");

        assert_eq!(
            without_hdr10plus(&nal),
            Sei::Trimmed(escaped(sei(&[other])))
        );
        assert_eq!(
            without_hdr10plus(&escaped(sei(&[(4, &hdr10plus)]))),
            Sei::Dropped
        );
        assert_eq!(without_hdr10plus(&escaped(sei(&[other]))), Sei::Kept);
    }

    #[test]
    fn the_hdr10plus_message_comes_out_in_a_nal_of_its_own() {
        let hdr10plus: PayloadBuf = HDR10PLUS.iter().copied().chain([0, 0, 1, 7]).collect();
        let other = (5, &b"0123456789abcdef-user-data"[..]);
        let alone = escaped(sei(&[(4, &hdr10plus)]));

        assert_eq!(hdr10plus_alone(&alone), Some(alone.clone()));
        let beside = escaped(sei(&[other, (4, &hdr10plus)]));
        assert_eq!(hdr10plus_alone(&beside), Some(alone.clone()));
        let ahead = escaped(sei(&[(4, &hdr10plus), other]));
        assert_eq!(hdr10plus_alone(&ahead), Some(alone));

        assert_eq!(hdr10plus_alone(&sei(&[other])), None);
        assert_eq!(hdr10plus_alone(&[0x4E, 0x01, 0x05, 0x20, 0, 0]), None);
    }

    #[test]
    fn a_nal_the_walk_cannot_read_is_kept_as_it_is() {
        // a message longer than the NAL
        assert_eq!(
            without_hdr10plus(&[0x4E, 0x01, 0x05, 0x20, 0, 0]),
            Sei::Unread
        );
    }

    #[test]
    fn the_static_values_go_in_one_nal_each_the_light_level_first() {
        let written = static_hdr10_nals(P3_1000_HDR10);

        let light_level = sei(&[(CONTENT_LIGHT_LEVEL, &[0x03, 0xE8, 0x01, 0x90])]);
        #[rustfmt::skip]
        let display = [
            0x33, 0xC2, 0x86, 0xC4, // green 0.265, 0.69
            0x1D, 0x4C, 0x0B, 0xB8, // blue 0.15, 0.06
            0x84, 0xD0, 0x3E, 0x80, // red 0.68, 0.32
            0x3D, 0x13, 0x40, 0x42, // white 0.3127, 0.329
            0x00, 0x98, 0x96, 0x80, // 1000 cd/m²
            0x00, 0x00, 0x00, 0x32, // 0.005 cd/m²
        ];
        let mastering_display = sei(&[(MASTERING_DISPLAY_COLOUR_VOLUME, &display)]);
        assert_eq!(written, [light_level, escaped(mastering_display)]);

        // the floor's 00 00 00 takes a prevention byte. The parser reads past
        // it
        let unescaped = clear_start_code_emulation_prevention_3_byte(&written[1]);
        let messages = SeiMessage::parse_sei_rbsp(&unescaped).unwrap();
        assert_eq!(
            (messages[0].payload_type, messages[0].payload_size),
            (MASTERING_DISPLAY_COLOUR_VOLUME, 24)
        );

        let unlit = StaticHdr10 {
            light_level: None,
            ..P3_1000_HDR10
        };
        assert_eq!(static_hdr10_nals(unlit).len(), 1);
        assert!(static_hdr10_nals(StaticHdr10::default()).is_empty());
    }

    /// x265 writes the same NALs for the same values
    #[test]
    fn the_static_values_are_written_as_x265_writes_them() {
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("x265.hevc");
        let params = "master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)\
                      L(10000000,50):max-cll=1000,400";
        hevc_source(
            &ffmpeg,
            &[],
            &["-x265-params", params, "-f", "hevc"],
            &stream,
        );
        let stream = std::fs::read(&stream).unwrap();
        // x265 writes them in each of its keyframes, one message in each
        let first_unit: Vec<Nal> = (nals(&stream).into_iter())
            .filter(|nal| nal[0] >> 1 == NAL_SEI_PREFIX)
            .filter(|nal| without_static_hdr10(nal) == Sei::Dropped)
            .take(2)
            .collect();
        assert_eq!(first_unit, static_hdr10_nals(P3_1000_HDR10));
    }

    #[test]
    fn the_static_values_an_encoder_wrote_go_and_the_rest_stays() {
        let light_level = (CONTENT_LIGHT_LEVEL, &[0x03, 0xE8, 0x01, 0x90][..]);
        // a floor of 0, whose zeros take prevention bytes
        let display = (MASTERING_DISPLAY_COLOUR_VOLUME, &[0; 24][..]);
        let other = (5, &[9, 0, 0, 2, 0, 0, 3][..]);

        assert_eq!(
            without_static_hdr10(&escaped(sei(&[light_level, display]))),
            Sei::Dropped
        );
        assert_eq!(
            without_static_hdr10(&escaped(sei(&[light_level, other, display]))),
            Sei::Trimmed(escaped(sei(&[other])))
        );
        assert_eq!(without_static_hdr10(&escaped(sei(&[other]))), Sei::Kept);
        assert_eq!(
            without_static_hdr10(&[0x4E, 0x01, 0x05, 0x20, 0, 0]),
            Sei::Unread
        );
    }

    #[test]
    fn a_size_of_255_or_more_takes_a_byte_of_0xff_for_each_whole_255() {
        // zeros that take prevention bytes, which the size does not count
        let payload = |len: usize| -> PayloadBuf {
            let filler = (HDR10PLUS.len()..len).map(|i| [0, 0, 1][i % 3]);
            HDR10PLUS.iter().copied().chain(filler).collect()
        };
        for (len, size) in [
            (254, &[254][..]),
            (255, &[0xFF, 0]),
            (600, &[0xFF, 0xFF, 90]),
        ] {
            let nal = hdr10plus_nal(&payload(len));
            assert_eq!(nal[2], USER_DATA_REGISTERED_ITU_T_35, "{len}");
            assert_eq!(&nal[3..3 + size.len()], size, "{len}");
            assert_eq!(hdr10plus_payload(&nal), Some(payload(len)), "{len}");
        }
    }

    #[test]
    fn the_hdr10plus_payload_comes_out_without_prevention_bytes() {
        let hdr10plus: PayloadBuf = HDR10PLUS.iter().copied().chain([0, 0, 1, 7]).collect();
        let other = (5, &b"0123456789abcdef-user-data"[..]);

        assert_eq!(
            hdr10plus_payload(&escaped(sei(&[other, (4, &hdr10plus)]))),
            Some(hdr10plus)
        );
        assert_eq!(hdr10plus_payload(&sei(&[other])), None);
        assert_eq!(hdr10plus_payload(&[0x4E, 0x01, 0x05, 0x20, 0, 0]), None);
    }
}
