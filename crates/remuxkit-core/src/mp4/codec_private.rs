use bitstream_io::{BigEndian, BitRead, BitReader};

/// The tag of MPEG-4's ES_Descriptor, its DecoderConfigDescriptor and its
/// DecoderSpecificInfo (ISO/IEC 14496-1)
const ES_DESCRIPTOR: u8 = 3;
const DECODER_CONFIG_DESCRIPTOR: u8 = 4;
const DECODER_SPECIFIC_INFO: u8 = 5;

/// The bytes of ALAC's ALACSpecificConfig
pub(super) const ALAC_CONFIG_BYTES: usize = 24;

/// MPEG-4 audio's rates by sampling frequency index (ISO/IEC 14496-3).
/// Index 15 is followed by the rate in 24 bits
const MPEG4_AUDIO_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Where the STREAMINFO's rate starts in FLAC's CodecPrivate, after the
/// marker, a block header and the block and frame sizes. The rate takes
/// 20 bits. The channels less 1 take the next 3, and the bits a sample
/// less 1 the 5 after them
const FLAC_RATE_AT: usize = 18;

/// What an `esds` says of its stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ElementaryStream<'a> {
    /// The DecoderConfigDescriptor's objectTypeIndication
    pub(super) object_type: u8,
    /// The DecoderSpecificInfo's bytes
    pub(super) specific_info: Option<&'a [u8]>,
}

/// The stream the body of an `esds` describes: its ES_Descriptor, which
/// holds a DecoderConfigDescriptor. `None` when the body breaks the
/// descriptors' layout
pub(super) fn parse_esds(body: &[u8]) -> Option<ElementaryStream<'_>> {
    // the full box's version and flags
    let (tag, es) = descriptor(body.get(4..)?)?;
    if tag != ES_DESCRIPTOR {
        return None;
    }

    let flags = *es.get(2)?;
    // the ES_ID and the flags, then what the flags say follows
    let mut skipped = 3;
    if flags & 0x80 != 0 {
        skipped += 2;
    }

    if flags & 0x40 != 0 {
        skipped += 1 + usize::from(*es.get(skipped)?);
    }

    if flags & 0x20 != 0 {
        skipped += 2;
    }

    let (tag, config) = descriptor(es.get(skipped..)?)?;
    if tag != DECODER_CONFIG_DESCRIPTOR {
        return None;
    }

    let object_type = *config.first()?;
    // the stream type, the buffer size and two bit rates
    let specific_info = (config.get(13..))
        .and_then(descriptor)
        .filter(|(tag, _)| *tag == DECODER_SPECIFIC_INFO)
        .map(|(_, info)| info);

    Some(ElementaryStream {
        object_type,
        specific_info,
    })
}

/// The tag and the body of the descriptor at the start of `bytes`. Its
/// size takes up to four bytes of 7 bits each. `None` when it runs past
/// `bytes`
fn descriptor(bytes: &[u8]) -> Option<(u8, &[u8])> {
    let (&tag, rest) = bytes.split_first()?;
    let mut size = 0usize;
    let mut at = 0;
    loop {
        let byte = *rest.get(at)?;
        size = size << 7 | usize::from(byte & 0x7F);
        at += 1;
        if byte & 0x80 == 0 {
            break;
        }

        if at == 4 {
            return None;
        }
    }

    Some((tag, rest.get(at..at.checked_add(size)?)?))
}

/// The OpusHead of the body of a `dOps`: its fields in Ogg's little-endian
/// order, version 1 as RFC 7845 asks. `None` when the body is cut short
pub(super) fn opus_head(dops: &[u8]) -> Option<Vec<u8>> {
    let fields: [u8; 11] = dops.get(..11)?.try_into().ok()?;
    // the version, the channels, the pre-skip, the input rate, the output
    // gain and the mapping family
    let [_, channels, p0, p1, r0, r1, r2, r3, g0, g1, family] = fields;
    let mut head = b"OpusHead".to_vec();
    head.extend([1, channels]);
    head.extend([p1, p0]);
    head.extend([r3, r2, r1, r0]);
    head.extend([g1, g0]);
    head.push(family);
    if family != 0 {
        // the stream count, the coupled count and a channel each
        let mapping = dops.get(11..13 + usize::from(channels))?;
        head.extend_from_slice(mapping);
    }

    Some(head)
}

/// The CodecPrivate of FLAC from the body of a `dfLa`: `fLaC`, then the
/// metadata blocks after the full box's version and flags
pub(super) fn flac_private(dfla: &[u8]) -> Option<Vec<u8>> {
    let blocks = dfla.get(4..).filter(|blocks| !blocks.is_empty())?;

    Some([&b"fLaC"[..], blocks].concat())
}

/// The ALACSpecificConfig in the body of an `alac` child box, after the
/// full box's version and flags
pub(super) fn alac_config(alac: &[u8]) -> Option<Vec<u8>> {
    Some(alac.get(4..4 + ALAC_CONFIG_BYTES)?.to_vec())
}

/// What an AudioSpecificConfig states of its stream (ISO/IEC 14496-3,
/// 1.6.2.1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AacConfig {
    /// The rate it states first. With SBR, it is the core's rate
    pub(super) rate: u32,
    /// The channels of its channel configuration. `None` for a
    /// configuration that names no count, as 0 does. The stream lays its
    /// channels out itself then
    pub(super) channels: Option<u32>,
    /// The rate the decoder puts out, where the config states SBR
    pub(super) output_rate: Option<u32>,
}

/// The audio object types of SBR and of parametric stereo. The rate SBR
/// puts out follows either
const AAC_SBR: u8 = 5;
const AAC_PARAMETRIC_STEREO: u8 = 29;

/// The audio object types of AAC Main, LC, SSR and LTP
const AAC_PLAIN_KINDS: std::ops::RangeInclusive<u8> = 1..=4;

/// What starts the statement of SBR at the end of a config. A decoder that
/// knows no SBR reads the config up to it
const AAC_SYNC_EXTENSION: u16 = 0x2B7;

/// The channels by channel configuration. 0 where the table names no count
const AAC_CHANNELS: [u32; 16] = [0, 1, 2, 3, 4, 5, 6, 8, 0, 0, 0, 7, 8, 24, 8, 0];

/// `config`, an AudioSpecificConfig, as mkvmerge reads one
/// (`src/common/aac.cpp:1225-1300`). mkvmerge also takes a rate of 22.05
/// to 24 kHz as SBR that the config does not state, which is not read
/// here. `None` for a config cut short, or a rate of 0 or of a reserved
/// index
pub(super) fn aac_config(config: &[u8]) -> Option<AacConfig> {
    let mut r = BitReader::endian(config, BigEndian);
    let object_type = aac_object_type(&mut r)?;
    let rate = aac_sampling_rate(&mut r)?;
    let configuration = r.read::<4, u8>().ok()?;
    let channels = Some(AAC_CHANNELS[usize::from(configuration)]).filter(|count| *count != 0);
    let output_rate = match object_type {
        AAC_SBR | AAC_PARAMETRIC_STEREO => aac_sampling_rate(&mut r),
        // a program config element lies ahead of the statement otherwise
        kind if AAC_PLAIN_KINDS.contains(&kind) && channels.is_some() => {
            aac_sync_extension_rate(&mut r)
        }
        _ => None,
    };

    Some(AacConfig {
        rate,
        channels,
        output_rate,
    })
}

/// An audio object type, which 31 extends by 6 bits
fn aac_object_type<R: BitRead>(r: &mut R) -> Option<u8> {
    match r.read::<5, u8>().ok()? {
        31 => Some(32 + r.read::<6, u8>().ok()?),
        kind => Some(kind),
    }
}

/// A rate by its index, or in the 24 bits that follow index 15. `None`
/// for a rate of 0 or of a reserved index
fn aac_sampling_rate<R: BitRead>(r: &mut R) -> Option<u32> {
    let rate = match r.read::<4, u8>().ok()? {
        15 => r.read::<24, u32>().ok()?,
        index => *MPEG4_AUDIO_RATES.get(usize::from(index))?,
    };

    (rate != 0).then_some(rate)
}

/// The rate of SBR that the config of a plain kind of AAC states at its
/// end, behind its GASpecificConfig. `None` for a config that states none
fn aac_sync_extension_rate<R: BitRead>(r: &mut R) -> Option<u32> {
    // the frame length flag, then whether the stream depends on a core
    // coder, whose delay follows in 14 bits
    r.skip(1).ok()?;
    if r.read_bit().ok()? {
        r.skip(14).ok()?;
    }

    // the extension flag, and the one flag it brings a plain kind
    if r.read_bit().ok()? {
        r.skip(1).ok()?;
    }

    if r.read::<11, u16>().ok()? != AAC_SYNC_EXTENSION {
        return None;
    }

    let states_sbr = aac_object_type(r)? == AAC_SBR && r.read_bit().ok()?;
    if !states_sbr {
        return None;
    }

    aac_sampling_rate(r)
}

/// The rate and the bits a sample of FLAC's STREAMINFO, from the
/// CodecPrivate `flac_private` makes. `None` when its first block is no
/// STREAMINFO, or states a rate of 0
pub(super) fn flac_rate_and_bits(private: &[u8]) -> Option<(u32, u32)> {
    // the block header after the marker: the last flag, 7 bits of type and
    // 24 of length. A STREAMINFO is type 0, of 34 bytes
    let header = u32::from_be_bytes(*private.get(4..)?.first_chunk()?);
    let is_stream_info = header >> 24 & 0x7F == 0 && header & 0xFF_FFFF >= 34;
    let fields = u32::from_be_bytes(*private.get(FLAC_RATE_AT..)?.first_chunk()?);
    let rate = fields >> 12;

    (is_stream_info && rate != 0).then_some((rate, (fields >> 4 & 0x1F) + 1))
}

/// The rate and the bits a sample of an ALACSpecificConfig. `None` for a
/// config cut short, or a rate of 0
pub(super) fn alac_rate_and_bits(config: &[u8]) -> Option<(u32, u32)> {
    // the frame length, the version, then the bits a sample
    let bits = *config.get(5)?;
    let rate = u32::from_be_bytes(*config.get(20..)?.first_chunk()?);

    (rate != 0).then_some((rate, bits.into()))
}

/// The rate of TrueHD from the body of a `dmlp`. The top 4 bits of its
/// format_info code it as a TrueHD major sync does: 44.1 or 48 kHz by
/// the high bit, doubled as many times as the low three bits count.
/// `None` for a body cut short, or the code of no rate
pub(super) fn truehd_rate(dmlp: &[u8]) -> Option<u32> {
    let code = dmlp.first()? >> 4;
    let base: u32 = if code & 8 != 0 { 44_100 } else { 48_000 };

    (code != 0xF).then_some(base << (code & 7))
}

/// The rate of the body of an ISO sound entry's `srat`, after the full
/// box's version and flags. `None` for a body cut short, or a rate of 0
pub(super) fn srat_rate(srat: &[u8]) -> Option<u32> {
    let rate = u32::from_be_bytes(*srat.get(4..)?.first_chunk()?);

    (rate != 0).then_some(rate)
}

/// The start of a VobSub idx file from the DecoderSpecificInfo of an
/// `mp4s` track of `width` by `height` pixels. A DSI of 64 bytes is the
/// palette, 16 entries of `0, Y, Cr, Cb`, turned into RGB as mkvmerge
/// turns it (`r_qtmp4.cpp:2043-2049`). Any other DSI is an idx file's
/// text
pub(super) fn vobsub_index(specific_info: &[u8], width: u32, height: u32) -> Vec<u8> {
    if specific_info.len() != 64 {
        return specific_info.to_vec();
    }

    let colours: Vec<String> = (specific_info.as_chunks::<4>().0.iter())
        .map(|&[_, y, cr, cb]| {
            let y = i32::from(y) - 0x10;
            let cr = i32::from(cr) - 0x80;
            let cb = i32::from(cb) - 0x80;
            let r = (298 * y + 409 * cr + 128) >> 8;
            let g = (298 * y - 100 * cb - 208 * cr + 128) >> 8;
            let b = (298 * y + 516 * cb + 128) >> 8;
            let channel = |value: i32| value.clamp(0, 255);
            format!("{:02x}{:02x}{:02x}", channel(r), channel(g), channel(b))
        })
        .collect();

    format!("size: {width}x{height}\npalette: {}\n", colours.join(", ")).into_bytes()
}

/// The bytes of a BITMAPINFOHEADER
const BITMAP_INFO_HEADER_BYTES: u32 = 40;

/// A BITMAPINFOHEADER of pictures of `width` by `height` pixels of `depth`
/// bits, compressed as `compression` names. A depth of 0 is taken as 24.
/// The image size is the bytes of the picture uncompressed. The planes are
/// 1, and every later field is 0. ffmpeg writes the header so
/// (`riffenc.c`, `ff_put_bmp_header`)
pub(super) fn bitmap_info_header(
    width: u16,
    height: u16,
    depth: u16,
    compression: [u8; 4],
) -> Vec<u8> {
    let depth = if depth == 0 { 24 } else { depth };
    let image_bits = u64::from(width) * u64::from(height) * u64::from(depth);
    let image_bytes = image_bits.div_ceil(8);
    let mut header = Vec::with_capacity(BITMAP_INFO_HEADER_BYTES as usize);
    header.extend(BITMAP_INFO_HEADER_BYTES.to_le_bytes());
    header.extend(u32::from(width).to_le_bytes());
    header.extend(u32::from(height).to_le_bytes());
    header.extend(1u16.to_le_bytes());
    header.extend(depth.to_le_bytes());
    header.extend(compression);
    // at most 65,535 by 65,535 pixels of 65,535 bits, which can pass 32 bits
    header.extend((image_bytes as u32).to_le_bytes());
    header.resize(BITMAP_INFO_HEADER_BYTES as usize, 0);

    header
}

/// What a WAVEFORMATEX states of a sound
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WaveFormat {
    pub(super) tag: u16,
    pub(super) channels: u16,
    pub(super) rate: u32,
    pub(super) bytes_a_second: u32,
    pub(super) bits: u16,
}

impl WaveFormat {
    /// The WAVEFORMATEX, each field little-endian. Its block holds one
    /// sample of each channel. It has no extra bytes
    pub(super) fn wave_format_ex(self) -> Vec<u8> {
        let block = u32::from(self.bits) * u32::from(self.channels) / 8;
        let mut header = Vec::with_capacity(18);
        header.extend(self.tag.to_le_bytes());
        header.extend(self.channels.to_le_bytes());
        header.extend(self.rate.to_le_bytes());
        header.extend(self.bytes_a_second.to_le_bytes());
        header.extend((block.min(u16::MAX.into()) as u16).to_le_bytes());
        header.extend(self.bits.to_le_bytes());
        header.extend(0u16.to_le_bytes());

        header
    }
}

/// The start codes of MPEG-4's video object layers, less their last 4
/// bits, which number the layer (ISO/IEC 14496-2, 6.2.3)
const VIDEO_OBJECT_LAYER_STARTS: u32 = 0x0000_0120 >> 4;

/// The pixel aspect ratio of each `aspect_ratio_info` of a video object
/// layer, as a width and a height. 0 is forbidden. 15 is followed by the
/// ratio in two bytes (ISO/IEC 14496-2, table 6-12)
const PIXEL_ASPECT_RATIOS: [(u8, u8); 6] = [(0, 0), (1, 1), (12, 11), (10, 11), (16, 11), (40, 33)];

/// The pixel aspect ratio that the first video object layer of `info`, an
/// MPEG-4 visual DecoderSpecificInfo, states. `None` without a layer, and
/// for a ratio that is forbidden, reserved or of a 0
pub(super) fn mpeg4_visual_pixel_aspect(info: &[u8]) -> Option<(u8, u8)> {
    let start_code = |code: &[u8]| {
        let code = u32::from_be_bytes(code.try_into().unwrap_or_default());
        code >> 4 == VIDEO_OBJECT_LAYER_STARTS
    };
    let start = info.windows(4).position(start_code)?;
    let mut r = BitReader::endian(info.get(start + 4..)?, BigEndian);
    // random_accessible_vol and video_object_type_indication
    r.skip(9).ok()?;
    // the layer's verid and priority follow its identifier flag
    if r.read_bit().ok()? {
        r.skip(7).ok()?;
    }

    let (width, height) = match r.read::<4, u8>().ok()? {
        15 => (r.read::<8, u8>().ok()?, r.read::<8, u8>().ok()?),
        info => *PIXEL_ASPECT_RATIOS.get(usize::from(info))?,
    };

    (width != 0 && height != 0).then_some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_esds_gives_its_object_type_and_its_specific_info() {
        // an ES_Descriptor with a URL, around a DecoderConfigDescriptor
        // whose DecoderSpecificInfo takes a size of two bytes
        let config = [
            &[0x40, 0x15, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1][..],
            &[5, 0x80, 2, 0x12, 0x10],
        ]
        .concat();
        let mut es = vec![0, 1, 0x40, 3, b'a', b'b', b'c'];
        es.extend([4, config.len() as u8]);
        es.extend(&config);
        let body = [&[0, 0, 0, 0, 3, es.len() as u8][..], &es].concat();
        let stream = parse_esds(&body).unwrap();
        assert_eq!(stream.object_type, 0x40);
        assert_eq!(stream.specific_info, Some(&[0x12, 0x10][..]));

        // a DecoderConfigDescriptor without a specific info
        let bare = [&[0, 1, 0, 4, 13][..], &config[..13]].concat();
        let body = [&[0, 0, 0, 0, 3, bare.len() as u8][..], &bare].concat();
        let stream = parse_esds(&body).unwrap();
        assert_eq!((stream.object_type, stream.specific_info), (0x40, None));
        assert_eq!(
            parse_esds(&[&[0, 0, 0, 0, 4, 13][..], &config[..13]].concat()),
            None
        );

        let whole = [&[0, 0, 0, 0, 3, es.len() as u8][..], &es].concat();
        assert_eq!(parse_esds(&whole[..whole.len() - 1]), None, "cut short");
        assert_eq!(
            parse_esds(&[0, 0, 0, 0, 3, 0x80, 0x80, 0x80, 0x80, 1]),
            None
        );
    }

    #[test]
    fn an_opus_head_turns_the_fields_little_endian_at_version_1() {
        let dops = [0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0xFF, 0xFE, 0];
        let head = opus_head(&dops).unwrap();
        let expected = [
            &b"OpusHead"[..],
            &[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0xFE, 0xFF, 0],
        ]
        .concat();
        assert_eq!(head, expected);

        // family 1 adds the stream counts and the mapping of six channels
        let mut six = dops;
        six[1] = 6;
        six[10] = 1;
        let mapped = [&six[..], &[4, 2, 0, 4, 1, 2, 3, 5]].concat();
        assert_eq!(opus_head(&mapped).unwrap()[19..], [4, 2, 0, 4, 1, 2, 3, 5]);
        assert_eq!(opus_head(&mapped[..17]), None);
    }

    #[test]
    fn a_vobsub_palette_becomes_an_index_header() {
        let mut palette = vec![0; 64];
        // white, then black
        palette[..4].copy_from_slice(&[0, 235, 128, 128]);
        palette[4..8].copy_from_slice(&[0, 16, 128, 128]);
        let index = String::from_utf8(vobsub_index(&palette, 720, 480)).unwrap();
        assert!(
            index.starts_with("size: 720x480\npalette: ffffff, 000000, "),
            "{index}"
        );
        assert_eq!(index.matches(", ").count(), 15);

        let text = b"size: 720x576\npalette: 000000\n";
        assert_eq!(vobsub_index(text, 1, 1), text);
    }
}
