use hevc_parser::hevc::{SeiMessage, USER_DATA_REGISTERED_ITU_T_35};
use hevc_parser::utils::{
    add_start_code_emulation_prevention_3_byte, clear_start_code_emulation_prevention_3_byte,
};

use super::{Nal, NalBuf, PayloadBuf};

/// What becomes of an SEI prefix NAL under `Hdr10Plus::Drop`
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Sei {
    /// No ST 2094-40 message in it
    Kept,
    /// Its messages cannot be read, so it goes out as it is
    Unread,
    /// The ST 2094-40 message was its only one
    Dropped,
    /// The NAL with the ST 2094-40 message cut out
    Trimmed(NalBuf),
}

/// The country code, provider code, provider oriented code, application
/// identifier and version of an HDR10+ ITU-T T.35 message
const HDR10PLUS: [u8; 7] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01];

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
    use super::super::Payload;
    use super::*;

    /// An SEI prefix NAL of `messages`, each `(payload type, payload)`
    fn sei(messages: &[(u8, Payload)]) -> NalBuf {
        let mut nal = vec![0x4E, 0x01];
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
