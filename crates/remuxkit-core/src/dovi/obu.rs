use std::borrow::Cow;
use std::io;

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;

use super::sei::HDR10PLUS;
use super::t35::DOLBY_VISION_RPU;
use super::{
    ConfigObus, Obu, ObuBuf, ObuMetadata, ObuMetadataBuf, T35, TemporalUnit, TemporalUnitBuf,
};
use crate::probe::{CodedLevel, Tier};
use crate::static_hdr10::{
    AV1_CHROMATICITY_STEPS_PER_UNIT, AV1_FLOOR_STEPS_PER_NIT, AV1_PEAK_STEPS_PER_NIT,
    ContentLightLevel, MasteringDisplay, StaticHdr10, in_steps,
};

// the OBU types this module tells apart (AV1 6.2.2)
pub(crate) const OBU_SEQUENCE_HEADER: u8 = 1;
pub(crate) const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub(crate) const OBU_FRAME_HEADER: u8 = 3;
pub(super) const OBU_TILE_GROUP: u8 = 4;
pub(crate) const OBU_METADATA: u8 = 5;
pub(crate) const OBU_FRAME: u8 = 6;
pub(crate) const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;

// the bits of an OBU header besides its type (AV1 5.3.2)
const FORBIDDEN_BIT: u8 = 0x80;
pub(super) const EXTENSION_FLAG: u8 = 0x04;
pub(super) const HAS_SIZE_FIELD: u8 = 0x02;

// the bits of a frame header's first byte that say it shows a picture
// (AV1 5.9.2)
pub(crate) const SHOW_EXISTING_FRAME: u8 = 0x80;
/// It follows `show_existing_frame` 0 and the two bits of `frame_type`
const SHOW_FRAME: u8 = 0x10;

/// The most bytes a leb128 takes (AV1 4.10.5)
const MOST_LEB128_BYTES: usize = 8;

// the `metadata_type` of each kind of metadata remuxkit reads (AV1 6.7.1)
pub(crate) const METADATA_TYPE_HDR_CLL: u32 = 1;
pub(crate) const METADATA_TYPE_HDR_MDCV: u32 = 2;
const METADATA_TYPE_ITUT_T35: u32 = 4;

/// The byte that ends a metadata OBU, after its payload
pub(super) const TRAILING_BYTE: u8 = 0x80;

/// A temporal delimiter with its size field, which is 0
pub(crate) const TEMPORAL_DELIMITER: [u8; 2] = [0x12, 0x00];

/// The first byte of an av1C: its marker bit, then version 1. Three more
/// bytes come before its config OBUs (AV1 ISOBMFF 2.3.3)
pub(crate) const AV1C_MARKER_AND_VERSION: u8 = 0x81;

/// The bits of an av1C's second byte that hold its `seq_level_idx_0`. The
/// three bits of `seq_profile` come before them
const AV1C_LEVEL: u8 = 0b1_1111;

/// The bit of an av1C's third byte that is its `seq_tier_0`
const AV1C_TIER: u8 = 0x80;

/// The bits of an av1C's third byte that hold its `chroma_sample_position`
const AV1C_CHROMA_SAMPLE_POSITION: u8 = 0b11;

/// The fields of an av1C (AV1 ISOBMFF 2.3.3)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Av1c<'a> {
    /// The level and the tier of the stream's first operating point
    pub(crate) level: CodedLevel,
    /// 0 for unknown, 1 for left and 2 for top-left (AV1 6.4.2)
    pub(crate) chroma_sample_position: u8,
    pub(crate) config_obus: ConfigObus<'a>,
}

impl<'a> Av1c<'a> {
    /// The fields of the av1C `av1c`. Fails on bytes that are no av1C of
    /// version 1
    pub(crate) fn read(av1c: &'a [u8]) -> Result<Av1c<'a>, String> {
        let [
            AV1C_MARKER_AND_VERSION,
            profile_and_level,
            fields,
            _,
            config_obus @ ..,
        ] = av1c
        else {
            return Err("the codec private data is no av1C".to_owned());
        };
        let tier = match fields & AV1C_TIER {
            0 => Tier::Main,
            _ => Tier::High,
        };

        Ok(Av1c {
            level: CodedLevel {
                code: profile_and_level & AV1C_LEVEL,
                tier,
            },
            chroma_sample_position: fields & AV1C_CHROMA_SAMPLE_POSITION,
            config_obus,
        })
    }

    /// Whether the config OBUs hold a Dolby Vision RPU or HDR10+ metadata.
    /// Fails when they cannot be read
    pub(crate) fn holds_dynamic_metadata(&self) -> Result<bool, String> {
        for obu in obus(self.config_obus)? {
            if obu.dynamic_metadata()?.is_some() {
                return Ok(true);
            }
        }

        Ok(false)
    }
}

/// `av1c` without the config OBUs that hold a Dolby Vision RPU or HDR10+
/// metadata. Its four bytes of fields and its other config OBUs stay as
/// they were. Fails on bytes that are no av1C, and on config OBUs that
/// cannot be read
pub(crate) fn av1c_without_dynamic_metadata(av1c: &[u8]) -> Result<Vec<u8>, String> {
    let config_obus = Av1c::read(av1c)?.config_obus;
    let mut out = av1c[..av1c.len() - config_obus.len()].to_vec();
    for obu in obus(config_obus)? {
        if obu.dynamic_metadata()?.is_none() {
            out.extend_from_slice(obu.bytes);
        }
    }

    Ok(out)
}

/// The av1C a Matroska copy gives track `number`, whose entry holds `av1c`,
/// where `Conversion::av1c_edit` asks for one: `av1c` without its dynamic
/// metadata. Fails with the message the copy fails with
pub(crate) fn copied_av1c(number: u64, av1c: &[u8]) -> Result<Vec<u8>, String> {
    av1c_without_dynamic_metadata(av1c)
        .map_err(|reason| format!("the av1C of track {number} cannot be read: {reason}"))
}

/// The metadata of a metadata OBU, by its type (AV1 5.8.1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TypedMetadata<'a> {
    pub(crate) metadata_type: u32,
    pub(crate) metadata: ObuMetadata<'a>,
}

/// One OBU of a temporal unit, as `obus` finds it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedObu<'a> {
    pub(crate) bytes: Obu<'a>,
    /// Where the payload starts in `bytes`, past the header and the size
    /// field
    payload_start: usize,
}

/// The dynamic HDR metadata of one metadata OBU, as its T.35 payload
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DynamicMetadata<'a> {
    /// A Dolby Vision RPU in its EMDF container
    Rpu(T35<'a>),
    /// ST 2094-40 metadata at application version 1. Version 0 is not
    /// told apart from other T.35 payloads
    Hdr10Plus(T35<'a>),
}

impl<'a> ParsedObu<'a> {
    pub(crate) fn obu_type(&self) -> u8 {
        obu_type(self.bytes[0])
    }

    pub(crate) fn has_extension(&self) -> bool {
        self.bytes[0] & EXTENSION_FLAG != 0
    }

    pub(crate) fn has_size_field(&self) -> bool {
        self.bytes[0] & HAS_SIZE_FIELD != 0
    }

    /// The OBU after its header and size field
    pub(crate) fn payload(&self) -> &'a [u8] {
        &self.bytes[self.payload_start..]
    }

    /// The metadata of a metadata OBU, by its type. `None` for any other
    /// OBU. Fails when the type cannot be read
    pub(crate) fn metadata(&self) -> Result<Option<TypedMetadata<'a>>, String> {
        if self.obu_type() != OBU_METADATA {
            return Ok(None);
        }

        let (metadata_type, type_len) = read_leb128(self.payload())?;
        Ok(Some(TypedMetadata {
            metadata_type,
            metadata: &self.payload()[type_len..],
        }))
    }

    /// The Dolby Vision RPU or HDR10+ metadata the OBU carries. `None` for
    /// any other OBU, another T.35 payload included. Fails when the payload
    /// of either does not end in the trailing byte
    pub(crate) fn dynamic_metadata(&self) -> Result<Option<DynamicMetadata<'a>>, String> {
        let Some(TypedMetadata {
            metadata_type: METADATA_TYPE_ITUT_T35,
            metadata: t35,
        }) = self.metadata()?
        else {
            return Ok(None);
        };

        let found = if t35.starts_with(&DOLBY_VISION_RPU) {
            DynamicMetadata::Rpu(before_trailing_byte(t35)?)
        } else if t35.starts_with(&HDR10PLUS) {
            DynamicMetadata::Hdr10Plus(before_trailing_byte(t35)?)
        } else {
            return Ok(None);
        };

        Ok(Some(found))
    }

    /// Whether the OBU is a metadata OBU of a light level or of a mastering
    /// display. Fails when a metadata OBU's type cannot be read
    pub(super) fn is_static_hdr10(&self) -> Result<bool, String> {
        let metadata_type = self.metadata()?.map(|typed| typed.metadata_type);

        Ok(matches!(
            metadata_type,
            Some(METADATA_TYPE_HDR_CLL | METADATA_TYPE_HDR_MDCV)
        ))
    }

    /// Whether the frame header or frame shows its picture, with `sequence`
    /// in force (AV1 5.9.2)
    fn shows_picture(&self, sequence: SequenceHeader) -> Result<bool, String> {
        if sequence.reduced_still_picture_header {
            return Ok(true);
        }

        let first = self.payload().first().ok_or("a frame header is empty")?;
        Ok(first & (SHOW_EXISTING_FRAME | SHOW_FRAME) != 0)
    }

    /// The OBU with a size field in the fewest bytes. Its header and
    /// extension byte stay as they are
    fn with_size_field(&self) -> ObuBuf {
        let mut obu = vec![self.bytes[0] | HAS_SIZE_FIELD];
        obu.extend_from_slice(&self.bytes[1..header_len(self.bytes[0])]);
        write_leb128(self.payload().len() as u64, &mut obu);
        obu.extend_from_slice(self.payload());

        obu
    }
}

/// The fields of a sequence header the passes use (AV1 5.5.1)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SequenceHeader {
    /// Every frame is a shown key frame. Its header leaves out the fields
    /// that would say so
    pub(crate) reduced_still_picture_header: bool,
    /// The stream signals a decoder model. The model counts metadata OBUs
    /// in a frame's size (AV1 E.2)
    pub(crate) decoder_model_info_present: bool,
}

impl SequenceHeader {
    /// The sequence header among the config OBUs of `av1c`, the av1C of an
    /// encode's track, or else the default. Fails on bytes that are no
    /// av1C. Fails too when its config OBUs hold an RPU or HDR10+. HDR10+
    /// AV1 keeps HDR10+ out of them (3.1), and the carry writes both into
    /// the frames alone. No encoder of remuxkit's writes either
    pub(crate) fn in_encoded_av1c(av1c: &[u8]) -> Result<SequenceHeader, String> {
        if Av1c::read(av1c)?.holds_dynamic_metadata()? {
            let held = "the encode's av1C holds a Dolby Vision RPU or HDR10+ metadata";
            return Err(held.to_owned());
        }

        SequenceHeader::in_source_av1c(av1c)
    }

    /// The sequence header among the config OBUs of `av1c`, the av1C of a
    /// source's track, or else the default. Fails on bytes that are no
    /// av1C. An RPU or HDR10+ among the config OBUs is passed over. mkvmerge
    /// copies the first unit's metadata OBUs there when it muxes an IVF
    /// file. The first unit keeps them too
    pub(crate) fn in_source_av1c(av1c: &[u8]) -> Result<SequenceHeader, String> {
        let config_obus = obus(Av1c::read(av1c)?.config_obus)?;

        SequenceHeader::default().in_force_after(&config_obus)
    }

    /// The sequence header in force after `obus`: the last one they hold,
    /// or else `self`
    pub(crate) fn in_force_after(self, obus: &[ParsedObu]) -> Result<SequenceHeader, String> {
        let Some(obu) = (obus.iter()).rfind(|obu| obu.obu_type() == OBU_SEQUENCE_HEADER) else {
            return Ok(self);
        };

        SequenceHeader::read(obu.payload())
            .map_err(|error| format!("a sequence header cannot be read: {error}"))
    }

    /// The fields of the sequence header OBU whose payload is `payload`
    fn read(payload: &[u8]) -> io::Result<SequenceHeader> {
        let mut read = BsIoSliceReader::from_slice(payload);
        // `seq_profile` and `still_picture`
        read.skip_n(4)?;
        if read.read_bit()? {
            return Ok(SequenceHeader {
                reduced_still_picture_header: true,
                decoder_model_info_present: false,
            });
        }

        let timing_info_present = read.read_bit()?;
        if !timing_info_present {
            return Ok(SequenceHeader::default());
        }

        // `num_units_in_display_tick` and `time_scale`
        read.skip_n(64)?;
        // `equal_picture_interval`, then `num_ticks_per_picture_minus_1`
        if read.read_bit()? {
            skip_uvlc(&mut read)?;
        }

        Ok(SequenceHeader {
            reduced_still_picture_header: false,
            decoder_model_info_present: read.read_bit()?,
        })
    }
}

/// What a rewrite does to the OBUs of one kind of dynamic metadata
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetadataEdit<'a> {
    /// The OBUs of the kind stay where they are
    Keep,
    /// The OBUs of the kind are taken out
    Drop,
    /// The OBUs of the kind are taken out. One OBU with this payload goes
    /// before the shown frame
    Write(T35<'a>),
}

impl<'a> MetadataEdit<'a> {
    /// `Write` of `t35`, or `Drop` without it
    pub(crate) fn writing(t35: Option<T35<'a>>) -> MetadataEdit<'a> {
        t35.map_or(MetadataEdit::Drop, MetadataEdit::Write)
    }

    /// The metadata OBU the edit writes. It is empty unless the edit is
    /// `Write`
    fn written_obu(self) -> ObuBuf {
        match self {
            MetadataEdit::Write(t35) => metadata_obu(t35),
            MetadataEdit::Keep | MetadataEdit::Drop => ObuBuf::new(),
        }
    }
}

/// What a rewrite does to each kind of dynamic metadata
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnitEdits<'a> {
    pub(crate) rpu: MetadataEdit<'a>,
    pub(crate) hdr10plus: MetadataEdit<'a>,
}

impl<'a> UnitEdits<'a> {
    /// The edit of the OBUs that carry `found`. Any other OBU is kept
    fn edit_of(&self, found: Option<DynamicMetadata>) -> MetadataEdit<'a> {
        match found {
            Some(DynamicMetadata::Rpu(_)) => self.rpu,
            Some(DynamicMetadata::Hdr10Plus(_)) => self.hdr10plus,
            None => MetadataEdit::Keep,
        }
    }
}

/// The OBUs of `unit`, in order. An OBU without a size field runs to the
/// end of the unit, so only the last may lack one. Fails on an OBU that
/// runs past the end, and on a set forbidden bit
pub(crate) fn obus(unit: TemporalUnit<'_>) -> Result<Vec<ParsedObu<'_>>, String> {
    let mut obus = Vec::new();
    let mut rest = unit;
    while let Some(&header) = rest.first() {
        if header & FORBIDDEN_BIT != 0 {
            return Err("an OBU has its forbidden bit set".to_owned());
        }

        let header_len = header_len(header);
        let after_header = (rest.get(header_len..)).ok_or("the unit ends inside an OBU header")?;
        let (payload_start, len) = if header & HAS_SIZE_FIELD != 0 {
            let (size, size_len) = read_leb128(after_header)?;
            let payload_start = header_len + size_len;
            (payload_start, payload_start + size as usize)
        } else {
            (header_len, rest.len())
        };
        let bytes = (rest.get(..len)).ok_or("an OBU runs past the end of its unit")?;
        obus.push(ParsedObu {
            bytes,
            payload_start,
        });
        rest = &rest[len..];
    }

    Ok(obus)
}

/// The index in `obus` of the frame header or frame that shows the unit's
/// picture. `sequence` is the sequence header in force. A redundant frame
/// header never counts. Fails unless exactly one shows a picture, and on a
/// frame of a scalable stream
pub(crate) fn shown_frame(obus: &[ParsedObu], sequence: SequenceHeader) -> Result<usize, String> {
    shown_frame_if_any(obus, sequence)?.ok_or_else(|| "the unit shows no frame".to_owned())
}

/// The index in `obus` of the frame header or frame that shows the unit's
/// picture, or `None` when none does. `sequence` is the sequence header in
/// force. A redundant frame header never counts. Fails when more than one
/// shows a picture, and on a frame of a scalable stream
pub(crate) fn shown_frame_if_any(
    obus: &[ParsedObu],
    sequence: SequenceHeader,
) -> Result<Option<usize>, String> {
    let mut shown = None;
    for (index, obu) in obus.iter().enumerate() {
        if is_scalable_frame_part(obu) {
            return Err("the unit belongs to a scalable stream".to_owned());
        }

        let is_frame = matches!(obu.obu_type(), OBU_FRAME_HEADER | OBU_FRAME);
        if !is_frame || !obu.shows_picture(sequence)? {
            continue;
        }

        if shown.replace(index).is_some() {
            return Err("the unit shows more than one frame".to_owned());
        }
    }

    Ok(shown)
}

/// Whether `obu` is a frame header, a tile group or a frame with an
/// extension header. A scalable stream has one on each of them. Each of its
/// layers shows a frame
fn is_scalable_frame_part(obu: &ParsedObu) -> bool {
    let frame_part = matches!(
        obu.obu_type(),
        OBU_FRAME_HEADER | OBU_TILE_GROUP | OBU_FRAME
    );

    frame_part && obu.has_extension()
}

/// Whether the AV1 temporal unit `unit` belongs to a scalable stream: an
/// extension header on a frame header, a tile group or a frame. False for a
/// unit that cannot be split into OBUs
pub(crate) fn is_scalable_unit(unit: TemporalUnit) -> bool {
    obus(unit).is_ok_and(|obus| obus.iter().any(is_scalable_frame_part))
}

/// `unit` with `edits` made. `sequence` is the sequence header in force
/// before the unit, and becomes the one in force after it. A written OBU
/// goes right before the shown frame. It goes after any hidden frames. It
/// goes before a frame header, never between it and its tile groups.
/// Written HDR10+ goes before the shown frame's RPU, written or kept. A
/// kept RPU before a hidden frame stays where it is. Every other byte stays
/// as it was
pub(crate) fn rewrite_metadata(
    unit: TemporalUnit,
    sequence: &mut SequenceHeader,
    edits: UnitEdits,
) -> Result<TemporalUnitBuf, String> {
    let obus = obus(unit)?;
    *sequence = sequence.in_force_after(&obus)?;
    let shown = shown_frame(&obus, *sequence)?;
    let metadata = (obus.iter())
        .map(ParsedObu::dynamic_metadata)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(edited_obus(&obus, &metadata, shown, edits))
}

/// The OBUs `obus` of one unit with `edits` made, as a unit again.
/// `metadata` holds the dynamic metadata of each OBU, and `shown` is the
/// index of the shown frame. A written OBU goes right before the shown
/// frame. It goes after any hidden frames. It goes before a frame header,
/// never between it and its tile groups. Written HDR10+ goes before the
/// shown frame's RPU, written or kept. A kept RPU before a hidden frame
/// stays where it is. Every other byte stays as it was
pub(crate) fn edited_obus(
    obus: &[ParsedObu],
    metadata: &[Option<DynamicMetadata>],
    shown: usize,
    edits: UnitEdits,
) -> TemporalUnitBuf {
    let hdr10plus_at = written_hdr10plus_index(obus, metadata, shown, edits.rpu);
    let hdr10plus = edits.hdr10plus.written_obu();
    let rpu = edits.rpu.written_obu();
    let unit_len: usize = obus.iter().map(|obu| obu.bytes.len()).sum();

    let mut out = TemporalUnitBuf::with_capacity(unit_len + hdr10plus.len() + rpu.len());
    for (index, (obu, &found)) in obus.iter().zip(metadata).enumerate() {
        // written OBUs go before the shown frame. So an OBU without a size
        // field stays last, or goes with its kind
        if index == hdr10plus_at {
            out.extend_from_slice(&hdr10plus);
        }

        if index == shown {
            out.extend_from_slice(&rpu);
        }

        if matches!(edits.edit_of(found), MetadataEdit::Keep) {
            out.extend_from_slice(obu.bytes);
        }
    }

    out
}

/// The index in `obus` that written HDR10+ goes before. It is a kept RPU
/// of the shown frame, or else the shown frame. A decoder that reads a
/// frame's first T.35 payload as HDR10+ then finds HDR10+. `metadata`
/// holds the metadata of each OBU
fn written_hdr10plus_index(
    obus: &[ParsedObu],
    metadata: &[Option<DynamicMetadata>],
    shown: usize,
    rpu_edit: MetadataEdit,
) -> usize {
    if !matches!(rpu_edit, MetadataEdit::Keep) {
        return shown;
    }

    (shown_frame_metadata_start(obus, shown)..shown)
        .find(|&index| matches!(metadata[index], Some(DynamicMetadata::Rpu(_))))
        .unwrap_or(shown)
}

/// The index in `obus` where the metadata of the frame at `shown` may
/// start. It follows the last sequence header before the frame. It also
/// follows the last OBU of the frames before (HDR10+ AV1 2.2.2)
pub(crate) fn shown_frame_metadata_start(obus: &[ParsedObu], shown: usize) -> usize {
    (obus[..shown].iter())
        .rposition(|obu| {
            matches!(
                obu.obu_type(),
                OBU_SEQUENCE_HEADER
                    | OBU_FRAME_HEADER
                    | OBU_TILE_GROUP
                    | OBU_FRAME
                    | OBU_REDUNDANT_FRAME_HEADER
            )
        })
        .map_or(0, |index| index + 1)
}

/// A metadata OBU that carries the T.35 payload `t35`, then the trailing
/// byte (AV1 5.8.1)
pub(crate) fn metadata_obu(t35: T35) -> ObuBuf {
    let metadata: ObuMetadataBuf = [t35, &[TRAILING_BYTE]].concat();

    typed_metadata_obu(METADATA_TYPE_ITUT_T35, &metadata)
}

/// A metadata OBU of `metadata_type` that carries `metadata`: its header
/// and its size in the fewest bytes, then `metadata_type` and `metadata`
/// (AV1 5.8.1)
pub(super) fn typed_metadata_obu(metadata_type: u32, metadata: ObuMetadata) -> ObuBuf {
    let mut obu = vec![(OBU_METADATA << 3) | HAS_SIZE_FIELD];
    // `metadata_type` takes one byte, as each type below 128 does
    write_leb128(metadata.len() as u64 + 1, &mut obu);
    write_leb128(u64::from(metadata_type), &mut obu);
    obu.extend_from_slice(metadata);

    obu
}

/// The metadata OBUs of `hdr10`: the light level, then the mastering
/// display, as SVT-AV1 writes them (AV1 5.8.3, 5.8.4). Empty when `hdr10`
/// holds neither
pub(crate) fn static_hdr10_obus(hdr10: StaticHdr10) -> Vec<ObuBuf> {
    let light_level = (hdr10.light_level)
        .map(|light| typed_metadata_obu(METADATA_TYPE_HDR_CLL, &light_level_metadata(light)));
    let mastering_display = hdr10.mastering_display.map(|display| {
        typed_metadata_obu(METADATA_TYPE_HDR_MDCV, &mastering_display_metadata(display))
    });

    light_level.into_iter().chain(mastering_display).collect()
}

/// The metadata of the OBU of `light`: MaxCLL, then MaxFALL, each 16 bits
/// big-endian in whole nits, then the trailing byte. A light level past
/// 65535 nits is written as 65535
fn light_level_metadata(light: ContentLightLevel) -> ObuMetadataBuf {
    let nits = |value: u32| u16::try_from(value).unwrap_or(u16::MAX).to_be_bytes();

    [
        &nits(light.max_cll)[..],
        &nits(light.max_fall),
        &[TRAILING_BYTE],
    ]
    .concat()
}

/// The metadata of the OBU of `display`. The red, green and blue primaries
/// and the white point come first, each x then y. A coordinate is 16 bits,
/// in steps of 1/65536. The peak follows, 32 bits in steps of 1/256 nits.
/// The floor is last, 32 bits in steps of 1/16384 nits. Each value is
/// big-endian, and takes its nearest step. The trailing byte ends the
/// metadata. A value past what its bits hold is written as their largest
fn mastering_display_metadata(display: MasteringDisplay) -> ObuMetadataBuf {
    let chromaticity = |value| {
        let steps = in_steps(value, AV1_CHROMATICITY_STEPS_PER_UNIT);
        u16::try_from(steps).unwrap_or(u16::MAX).to_be_bytes()
    };
    let luminance = |value, steps_per_nit| {
        let steps = in_steps(value, steps_per_nit);
        u32::try_from(steps).unwrap_or(u32::MAX).to_be_bytes()
    };
    let primaries = display.primaries;
    let points = [
        primaries.red,
        primaries.green,
        primaries.blue,
        primaries.white_point,
    ];

    let mut metadata: ObuMetadataBuf = (points.into_iter())
        .flat_map(|(x, y)| [chromaticity(x), chromaticity(y)])
        .flatten()
        .collect();
    metadata.extend(luminance(display.max_luminance, AV1_PEAK_STEPS_PER_NIT));
    metadata.extend(luminance(display.min_luminance, AV1_FLOOR_STEPS_PER_NIT));
    metadata.push(TRAILING_BYTE);

    metadata
}

/// `unit` with the metadata OBUs `written` in place of its own static
/// HDR10 metadata. Every metadata OBU of a light level or of a mastering
/// display is taken out, wherever it is. `written` goes right after the
/// unit's last sequence header, where SVT-AV1 writes its own. A unit
/// without a sequence header gets none. Every other byte stays as it was.
/// Fails on a unit whose OBUs or metadata types cannot be read
pub(crate) fn with_static_hdr10_obus(
    unit: TemporalUnit,
    written: &[ObuBuf],
) -> Result<TemporalUnitBuf, String> {
    let obus = obus(unit)?;
    let sequence_header = (obus.iter()).rposition(|obu| obu.obu_type() == OBU_SEQUENCE_HEADER);
    let written_len: usize = written.iter().map(Vec::len).sum();

    let mut out = TemporalUnitBuf::with_capacity(unit.len() + written_len);
    for (index, obu) in obus.iter().enumerate() {
        if obu.is_static_hdr10()? {
            continue;
        }

        if Some(index) != sequence_header {
            out.extend_from_slice(obu.bytes);
            continue;
        }

        // only a unit's last OBU may lack its size field, and the written
        // OBUs follow the sequence header
        match obu.has_size_field() {
            true => out.extend_from_slice(obu.bytes),
            false => out.extend_from_slice(&obu.with_size_field()),
        }

        out.extend(written.iter().flatten());
    }

    Ok(out)
}

/// `unit` with a size field on each OBU, as a bare stream needs them
/// (AV1 5.2). Only a unit's last OBU may lack one. It gains one in the
/// fewest bytes
pub(crate) fn with_size_fields(unit: TemporalUnit<'_>) -> Result<Cow<'_, [u8]>, String> {
    let obus = obus(unit)?;
    let Some(last) = obus.last().filter(|obu| !obu.has_size_field()) else {
        return Ok(Cow::Borrowed(unit));
    };

    let before_last = &unit[..unit.len() - last.bytes.len()];
    Ok(Cow::Owned([before_last, &last.with_size_field()].concat()))
}

/// Whether `unit` starts with a temporal delimiter, as each unit of a bare
/// stream does
pub(crate) fn starts_with_temporal_delimiter(unit: TemporalUnit) -> bool {
    (unit.first()).is_some_and(|&header| obu_type(header) == OBU_TEMPORAL_DELIMITER)
}

fn obu_type(header: u8) -> u8 {
    (header >> 3) & 0x0F
}

/// How many bytes an OBU header takes, its extension byte included.
/// `header` is its first byte
pub(crate) fn header_len(header: u8) -> usize {
    if header & EXTENSION_FLAG != 0 { 2 } else { 1 }
}

/// `metadata` up to its last byte that is not zero. That byte must be the
/// trailing byte, and is left out (AV1 5.8.2)
fn before_trailing_byte(metadata: ObuMetadata<'_>) -> Result<T35<'_>, String> {
    match metadata.iter().rposition(|&byte| byte != 0) {
        Some(end) if metadata[end] == TRAILING_BYTE => Ok(&metadata[..end]),
        _ => Err("a metadata OBU does not end in its trailing byte".to_owned()),
    }
}

/// Reads past a uvlc() code (AV1 4.10.3). A code of 32 leading zero bits
/// or more has no value bits
fn skip_uvlc(read: &mut BsIoSliceReader<'_>) -> io::Result<()> {
    let mut leading_zeros = 0u64;
    while !read.read_bit()? {
        leading_zeros += 1;
    }

    if leading_zeros < 32 {
        read.skip_n(leading_zeros as u32)?;
    }

    Ok(())
}

/// The leb128 at the start of `bytes`, and how many bytes it takes. It
/// takes at most 8 bytes, in any length, and its value is at most
/// 2^32 - 1 (AV1 4.10.5)
pub(super) fn read_leb128(bytes: &[u8]) -> Result<(u32, usize), String> {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().take(MOST_LEB128_BYTES).enumerate() {
        value |= u64::from(byte & 0x7F) << (7 * index);
        if byte & 0x80 == 0 {
            let value = u32::try_from(value)
                .map_err(|_| format!("a leb128 of {value} is past 2^32 - 1"))?;
            return Ok((value, index + 1));
        }
    }

    if bytes.len() < MOST_LEB128_BYTES {
        Err("a leb128 is cut short".to_owned())
    } else {
        Err("a leb128 runs past 8 bytes".to_owned())
    }
}

/// Appends `value` to `out` as a leb128 in the fewest bytes
pub(crate) fn write_leb128(mut value: u64, out: &mut ObuBuf) {
    loop {
        let low = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(low);
            return;
        }

        out.push(low | 0x80);
    }
}
