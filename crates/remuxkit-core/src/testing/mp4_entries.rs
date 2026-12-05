use super::mp4_boxes::{mp4_box, mp4_full_box, sample_entry};

/// The tag of an ES_Descriptor, a DecoderConfigDescriptor and a
/// DecoderSpecificInfo
const ES_DESCRIPTOR: u8 = 3;
const DECODER_CONFIG_DESCRIPTOR: u8 = 4;
const DECODER_SPECIFIC_INFO: u8 = 5;

/// A descriptor of `tag` around `body`, its size in one byte
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let size = u8::try_from(body.len()).expect("a descriptor of at most 255 bytes");
    [&[tag, size][..], body].concat()
}

/// An `esds` of a stream of `object_type`, with `specific_info` as its
/// DecoderSpecificInfo
pub fn esds(object_type: u8, specific_info: Option<&[u8]>) -> Vec<u8> {
    // the stream type, the buffer size and two bit rates
    let mut config = vec![object_type, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    if let Some(info) = specific_info {
        config.extend(descriptor(DECODER_SPECIFIC_INFO, info));
    }

    // the ES_ID and flags of no options
    let es = [
        &[0, 1, 0][..],
        &descriptor(DECODER_CONFIG_DESCRIPTOR, &config),
    ]
    .concat();

    mp4_full_box(b"esds", 0, 0, &descriptor(ES_DESCRIPTOR, &es))
}

/// A `colr` of type `nclx`
pub fn colr(primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Vec<u8> {
    let mut body = b"nclx".to_vec();
    for value in [primaries, transfer, matrix] {
        body.extend(value.to_be_bytes());
    }

    body.push(if full_range { 0x80 } else { 0 });
    mp4_box(b"colr", &body)
}

/// A `pasp` of a pixel `h_spacing` wide for each `v_spacing` high
pub fn pasp(h_spacing: u32, v_spacing: u32) -> Vec<u8> {
    let spacings = [h_spacing.to_be_bytes(), v_spacing.to_be_bytes()];

    mp4_box(b"pasp", &spacings.concat())
}

/// A Dolby Vision configuration record box of `kind`, `dvcC`, `dvvC` or
/// `dvwC`, version 1.0, with the RPU and the BL. `el` adds the EL flag
pub fn dolby_vision_box(
    kind: &[u8; 4],
    profile: u8,
    level: u8,
    el: bool,
    compatibility: u8,
) -> Vec<u8> {
    let flags = 0b101 | u16::from(el) << 1;
    let fields = u16::from(profile) << 9 | u16::from(level) << 3 | flags;
    let mut body = vec![0; 24];
    body[0] = 1;
    body[2..4].copy_from_slice(&fields.to_be_bytes());
    body[4] = compatibility << 4;
    mp4_box(kind, &body)
}

/// A `tx3g` sample entry with no font table
pub fn timed_text_entry() -> Vec<u8> {
    sample_entry(b"tx3g", &[0; 30], &[])
}

/// A `tx3g` sample of `text`, with a `styl` box of `italics` when there
/// are any. Each is a first character and the character after the last
pub fn timed_text_sample(text: &str, italics: &[(u16, u16)]) -> Vec<u8> {
    let mut sample = (text.len() as u16).to_be_bytes().to_vec();
    sample.extend_from_slice(text.as_bytes());
    if !italics.is_empty() {
        let mut styl = (italics.len() as u16).to_be_bytes().to_vec();
        for &(first, after_last) in italics {
            styl.extend(first.to_be_bytes());
            styl.extend(after_last.to_be_bytes());
            // the font, the italic face, the size and the colour
            styl.extend([0, 1, 2, 24, 0xFF, 0xFF, 0xFF, 0xFF]);
        }

        sample.extend(mp4_box(b"styl", &styl));
    }

    sample
}

/// A QuickTime `wave` box of `boxes`
pub fn wave(boxes: &[Vec<u8>]) -> Vec<u8> {
    mp4_box(b"wave", &boxes.concat())
}

/// An `enda` that says the samples are little-endian or not
pub fn enda(little_endian: bool) -> Vec<u8> {
    mp4_box(b"enda", &u16::from(little_endian).to_be_bytes())
}

/// A `pcmC` of samples of `bits`, little-endian or not
pub fn pcmc(little_endian: bool, bits: u8) -> Vec<u8> {
    mp4_full_box(b"pcmC", 0, 0, &[u8::from(little_endian), bits])
}

/// A `dOps` of `channels` at mapping family 0
pub fn dops(channels: u8, pre_skip: u16, input_rate: u32) -> Vec<u8> {
    let mut body = vec![0, channels];
    body.extend(pre_skip.to_be_bytes());
    body.extend(input_rate.to_be_bytes());
    // the output gain and the mapping family
    body.extend([0, 0, 0]);
    mp4_box(b"dOps", &body)
}

/// A `dfLa` of FLAC's metadata blocks
pub fn dfla(blocks: &[u8]) -> Vec<u8> {
    mp4_full_box(b"dfLa", 0, 0, blocks)
}

/// The `alac` box of an `alac` entry, around a 24-byte ALACSpecificConfig
pub fn alac_box(config: &[u8; 24]) -> Vec<u8> {
    mp4_full_box(b"alac", 0, 0, config)
}
