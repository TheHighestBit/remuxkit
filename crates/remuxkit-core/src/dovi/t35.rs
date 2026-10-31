use dolby_vision::av1::convert_regular_rpu_to_av1_payload;
use dolby_vision::rpu::dovi_rpu::DoviRpu;
use hevc_parser::utils::clear_start_code_emulation_prevention_3_byte;

use super::{Nal, NalBuf, RPU_NAL_HEADER, T35, T35Buf, sei};

/// The country code, provider code and provider oriented code of a Dolby
/// Vision RPU's T.35 payload. The first EMDF fields follow, which say the
/// container holds an RPU
pub(super) const DOLBY_VISION_RPU: [u8; 10] =
    [0xB5, 0x00, 0x3B, 0x00, 0x00, 0x08, 0x00, 0x37, 0xCD, 0x08];

/// The byte an RPU starts with, after its NAL header
const RPU_PREFIX: u8 = 0x19;

/// The country code of the United States, where both Dolby and HDR10+
/// payloads are registered
const COUNTRY_CODE_US: u8 = 0xB5;

/// The longest RPU ffmpeg's decoders read from AV1, in bytes. It is
/// counted without the prefix, prevention bytes and trailing zero bytes
const MOST_AV1_RPU_BYTES: usize = 512;

/// How long an RPU written into AV1 may be
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Av1RpuSize {
    /// At most 512 bytes. ffmpeg's AV1 decoders drop a longer RPU. A unit
    /// that a decoder reads takes this size
    Decodable,
    /// Any size. A unit that remuxkit alone reads back takes this size
    Any,
}

/// The T.35 payload that carries the RPU NAL `nal` in AV1. The RPU's own
/// bytes are wrapped as they are. Fails on an RPU longer than `size`
/// allows, and on bytes that are not an RPU
pub(crate) fn from_rpu_nal(nal: Nal, size: Av1RpuSize) -> Result<T35Buf, String> {
    let escaped = (nal.strip_prefix(&RPU_NAL_HEADER)).ok_or("the NAL is not an RPU")?;
    let rpu = clear_start_code_emulation_prevention_3_byte(escaped);
    if rpu.first() != Some(&RPU_PREFIX) {
        return Err("the RPU does not start with its prefix".to_owned());
    }

    let trailing_zeros = rpu.iter().rev().take_while(|&&byte| byte == 0).count();
    let bytes = rpu.len() - trailing_zeros - 1;
    if size == Av1RpuSize::Decodable && bytes > MOST_AV1_RPU_BYTES {
        return Err(format!(
            "the RPU is {bytes} bytes, past the {MOST_AV1_RPU_BYTES} that ffmpeg's AV1 decoders read"
        ));
    }

    // the crate drops the prefix and the trailing zeros, then wraps the
    // rest in its EMDF container
    let wrapped = convert_regular_rpu_to_av1_payload(&rpu).map_err(|e| e.to_string())?;

    Ok([&[COUNTRY_CODE_US][..], &wrapped].concat())
}

/// The RPU NAL that the T.35 payload `t35` carries in AV1. Fails on a
/// payload the crate cannot read
pub(crate) fn to_rpu_nal(t35: T35) -> Result<NalBuf, String> {
    let rpu = DoviRpu::parse_itu_t35_dovi_metadata_obu(t35).map_err(|e| e.to_string())?;

    rpu.write_hevc_unspec62_nalu().map_err(|e| e.to_string())
}

/// The AV1 T.35 payload of the HDR10+ metadata in the SEI prefix NAL
/// `nal`. It is the SEI message's payload, unchanged. `None` without
/// HDR10+
pub(crate) fn from_hdr10plus_sei(nal: Nal) -> Option<T35Buf> {
    sei::hdr10plus_payload(nal)
}

/// The SEI prefix NAL that carries the HDR10+ metadata of the AV1 T.35
/// payload `t35`. The payload is the SEI message's, unchanged
pub(crate) fn to_hdr10plus_sei(t35: T35) -> NalBuf {
    sei::hdr10plus_nal(t35)
}

/// The AV1 T.35 payloads of a frame's RPU NAL `rpu` and of its HDR10+ SEI
/// prefix NAL `hdr10plus`. Fails on an RPU longer than `rpu_size` allows,
/// on an RPU that cannot go into AV1, and on an SEI without HDR10+
pub(crate) fn from_rpu_and_hdr10plus_sei(
    rpu: Option<Nal>,
    hdr10plus: Option<Nal>,
    rpu_size: Av1RpuSize,
) -> Result<(Option<T35Buf>, Option<T35Buf>), String> {
    let rpu = (rpu.map(|rpu| from_rpu_nal(rpu, rpu_size))).transpose()?;
    let hdr10plus = (hdr10plus.map(from_hdr10plus_sei))
        .map(|t35| t35.ok_or("its HDR10+ metadata cannot be read"))
        .transpose()?;

    Ok((rpu, hdr10plus))
}

#[cfg(test)]
mod tests {
    use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
    use dolby_vision::rpu::extension_metadata::blocks::{ExtMetadataBlock, ExtMetadataBlockLevel8};
    use hdr10plus::metadata::{Hdr10PlusMetadata, Hdr10PlusMetadataEncOpts};
    use hevc_parser::utils::add_start_code_emulation_prevention_3_byte;

    use super::*;
    use crate::testing::av1::rpu_of_more_than_512_bytes;
    use crate::testing::{hdr10plus_sei, rpu_nal};

    /// How many bytes an RPU's EMDF container holds: the RPU without its
    /// prefix and trailing zero bytes
    fn rpu_size(nal: Nal) -> usize {
        let rpu = DoviRpu::parse_unspec62_nalu(nal)
            .unwrap()
            .write_rpu()
            .unwrap();
        let trailing_zeros = rpu.iter().rev().take_while(|&&byte| byte == 0).count();
        rpu.len() - trailing_zeros - 1
    }

    /// An RPU NAL of `body` between the prefix and the last byte, with
    /// prevention bytes. Its bytes are no RPU the crate could read
    fn rpu_shaped(body: &[u8]) -> NalBuf {
        let mut nal = [&RPU_NAL_HEADER[..], &[RPU_PREFIX], body, &[0x80]].concat();
        add_start_code_emulation_prevention_3_byte(&mut nal);
        nal
    }

    #[test]
    fn real_rpus_go_into_av1_and_come_back_byte_for_byte() {
        for name in ["green-mile", "pianist", "transformers"] {
            let nal = rpu_nal(name);
            let unescaped = clear_start_code_emulation_prevention_3_byte(&nal);
            assert!(unescaped.len() < nal.len(), "{name} has prevention bytes");

            let t35 = from_rpu_nal(&nal, Av1RpuSize::Decodable).unwrap();
            let rpu = DoviRpu::parse_unspec62_nalu(&nal).unwrap();
            assert_eq!(
                t35,
                rpu.write_av1_rpu_metadata_obu_t35_complete().unwrap(),
                "{name}"
            );
            assert_eq!(to_rpu_nal(&t35).unwrap(), nal, "{name}");

            // trailing zero bytes stay out of the payload
            let padded = [&nal[..], &[0, 0, 0]].concat();
            let from_padded = from_rpu_nal(&padded, Av1RpuSize::Decodable).unwrap();
            assert_eq!(from_padded, t35, "{name}");
        }
    }

    /// The EMDF container states the size in 8 bits, and 256 takes a second
    /// group. dolby_vision 3.4.0 fails to write it, and the pinned commit
    /// writes it
    #[test]
    fn an_rpu_of_256_bytes_goes_into_av1_and_comes_back() {
        let mut rpu = DoviRpu::parse_unspec62_nalu(&rpu_nal("pianist")).unwrap();
        let dm = rpu.vdr_dm_data.as_mut().unwrap();
        for target_display_index in 10..14 {
            let trims = ExtMetadataBlockLevel8 {
                length: 12,
                target_display_index,
                ..Default::default()
            };
            dm.add_metadata_block(ExtMetadataBlock::Level8(trims))
                .unwrap();
        }

        rpu.modified = true;
        let nal = rpu.write_hevc_unspec62_nalu().unwrap();
        assert_eq!(rpu_size(&nal), 256);

        let t35 = from_rpu_nal(&nal, Av1RpuSize::Decodable).unwrap();
        assert_eq!(to_rpu_nal(&t35).unwrap(), nal);
    }

    #[test]
    fn an_rpu_of_more_than_512_bytes_is_refused_where_a_decoder_reads_it() {
        // zeros that take prevention bytes, which do not count
        let body = |len: usize| (0..len).map(|i| [0, 0, 1][i % 3]).collect::<Vec<u8>>();
        let at_most = rpu_shaped(&body(511));
        assert!(
            at_most.len() > 2 + 1 + 512,
            "the NAL carries prevention bytes"
        );
        assert!(from_rpu_nal(&at_most, Av1RpuSize::Decodable).is_ok());
        let padded = [&at_most[..], &[0, 0]].concat();
        assert!(from_rpu_nal(&padded, Av1RpuSize::Decodable).is_ok());
        let past = rpu_shaped(&body(512));
        assert!(from_rpu_nal(&past, Av1RpuSize::Decodable).is_err());
        assert!(from_rpu_nal(&past, Av1RpuSize::Any).is_ok());
    }

    /// A real RPU grown past 512 bytes goes into AV1 where remuxkit alone
    /// reads it back, and comes back byte for byte
    #[test]
    fn an_rpu_of_more_than_512_bytes_comes_back_out_of_av1_byte_for_byte() {
        let nal = rpu_of_more_than_512_bytes(0);
        assert!(rpu_size(&nal) > 512, "{}", rpu_size(&nal));

        assert!(from_rpu_nal(&nal, Av1RpuSize::Decodable).is_err());
        let t35 = from_rpu_nal(&nal, Av1RpuSize::Any).unwrap();
        assert_eq!(to_rpu_nal(&t35).unwrap(), nal);
    }

    #[test]
    fn bytes_that_are_no_rpu_fail_without_a_panic() {
        for size in [Av1RpuSize::Decodable, Av1RpuSize::Any] {
            assert!(from_rpu_nal(&[0x7C, 0x01], size).is_err());
            assert!(from_rpu_nal(&[0x7C, 0x01, 0x00, 0x00], size).is_err());
            assert!(from_rpu_nal(&hdr10plus_sei(400), size).is_err());
            // the last byte of an RPU is 0x80
            let mut cut = rpu_shaped(&[1, 2, 3]);
            cut.pop();
            assert!(from_rpu_nal(&cut, size).is_err());
        }

        assert!(to_rpu_nal(&[0xB5, 0x00, 0x3B]).is_err());
    }

    #[test]
    fn a_payload_that_states_more_bytes_than_it_holds_fails_without_a_panic() {
        // the size field's groups, each with the bit that says another follows
        let stating = |groups: &[(u8, bool)]| {
            let mut bits = BitstreamIoWriter::with_capacity(64);
            bits.write_bytes(&DOLBY_VISION_RPU).unwrap();
            // `groupide`, `codecdatae` and `discard_unknown_payload`
            bits.write::<3, u8>(0b001).unwrap();
            for &(group, more) in groups {
                bits.write::<8, u8>(group).unwrap();
                bits.write_bit(more).unwrap();
            }

            bits.byte_align().unwrap();
            let mut t35: T35Buf = bits.into_inner();
            t35.resize(55, 0x80);
            t35
        };

        // a size past 32 bits
        let overflowing = stating(&[(0xFE, true), (0xFE, true), (0xFF, true), (0x00, false)]);
        assert!(to_rpu_nal(&overflowing).is_err());
        // a size of nearly 4 GiB
        let huge = stating(&[(0xFE, true), (0xFE, true), (0xFE, true), (0xFE, false)]);
        assert!(to_rpu_nal(&huge).is_err());
    }

    #[test]
    fn the_hdr10plus_payload_is_the_one_the_crate_writes_for_av1() {
        let t35 = from_hdr10plus_sei(&hdr10plus_sei(400)).unwrap();
        let metadata = Hdr10PlusMetadata::parse(&t35).unwrap();
        let options = Hdr10PlusMetadataEncOpts {
            validate: true,
            with_country_code: true,
        };
        assert_eq!(metadata.encode_with_opts(&options).unwrap(), t35);

        assert_eq!(from_hdr10plus_sei(&rpu_nal("pianist")), None);
    }

    /// The SEI of an AV1 payload is the one the crate writes for the same
    /// frame
    #[test]
    fn hdr10plus_comes_back_out_of_av1_into_the_sei_it_came_from() {
        let sei = hdr10plus_sei(400);
        let t35 = from_hdr10plus_sei(&sei).unwrap();
        assert_eq!(to_hdr10plus_sei(&t35), sei);
    }
}
