use std::io::{self, Seek, SeekFrom, Write};

use bitstream_io::{BigEndian, BitRead, BitReader};

use super::DecodedFrame;

/// The bytes of ALAC's specific config, the CodecPrivate
const CONFIG_BYTES: usize = 24;

/// The bytes of a chunk's header: its type and its size
const CHUNK_HEADER_BYTES: u64 = 12;

/// The room kept ahead of the data for the packet table
const RESERVE_BYTES: u64 = 16 << 10;

/// The bytes of the audio description
const DESCRIPTION_BYTES: u64 = 32;

/// The bytes of a channel layout: its tag, a bitmap and a count of
/// channel descriptions
const CHANNEL_LAYOUT_BYTES: u64 = 12;

/// The bytes of the channel layout info the cookie holds after the config
const LAYOUT_INFO_BYTES: u32 = 24;

/// Core Audio's layout tags of ALAC's channel orders, for 3 to 8 channels
const MPEG_3_0_B: u32 = 114 << 16 | 3;
const MPEG_4_0_B: u32 = 116 << 16 | 4;
const MPEG_5_0_D: u32 = 120 << 16 | 5;
const MPEG_5_1_D: u32 = 124 << 16 | 6;
const AAC_6_1: u32 = 142 << 16 | 7;
const MPEG_7_1_B: u32 = 127 << 16 | 8;

/// What a CAF file takes from ALAC's specific config
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AlacConfig {
    /// The bytes as the CodecPrivate holds them
    bytes: [u8; CONFIG_BYTES],
    /// The samples a packet holds, but a shorter last one
    frame_length: u32,
    bit_depth: u8,
    channels: u8,
    sample_rate: u32,
}

impl AlacConfig {
    /// The config at the start of the decoded CodecPrivate `codec_private`.
    /// Fails naming why it cannot be read
    pub(super) fn parse(codec_private: &[u8]) -> Result<AlacConfig, String> {
        let bytes: [u8; CONFIG_BYTES] = (codec_private.get(..CONFIG_BYTES))
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| format!("has an ALAC config of {} bytes", codec_private.len()))?;
        let u32_at = |at: usize| {
            let field = bytes[at..at + 4]
                .try_into()
                .expect("four bytes of the config");
            u32::from_be_bytes(field)
        };
        let config = AlacConfig {
            bytes,
            frame_length: u32_at(0),
            bit_depth: bytes[5],
            channels: bytes[9],
            sample_rate: u32_at(20),
        };
        if config.frame_length == 0 || config.channels == 0 {
            return Err("has an ALAC config without frames or channels".to_owned());
        }

        Ok(config)
    }

    /// The format flags Apple's ALAC encoder writes for the source's bit
    /// depth
    fn format_flags(self) -> u32 {
        match self.bit_depth {
            16 => 1,
            20 => 2,
            24 => 3,
            32 => 4,
            _ => 0,
        }
    }

    /// The channel layout tag of a file of 3 to 8 channels, in ALAC's
    /// channel order
    fn layout_tag(self) -> Option<u32> {
        match self.channels {
            3 => Some(MPEG_3_0_B),
            4 => Some(MPEG_4_0_B),
            5 => Some(MPEG_5_0_D),
            6 => Some(MPEG_5_1_D),
            7 => Some(AAC_6_1),
            8 => Some(MPEG_7_1_B),
            _ => None,
        }
    }
}

/// Writes ALAC into a CAF file. The packet table goes into the room kept
/// ahead of the data when it fits there, else after the data
pub(super) struct CafWriter<W> {
    out: W,
    config: AlacConfig,
    /// Where the room kept ahead of the data starts
    reserve_at: u64,
    /// Where the data chunk starts
    data_at: u64,
    /// The bytes of the packets
    data_bytes: u64,
    /// Each packet's size, as a variable-length number
    packet_sizes: Vec<u8>,
    packets: u64,
    /// The samples the packets hold
    samples: u64,
}

impl<W: Write + Seek> CafWriter<W> {
    pub(super) fn new(mut out: W, config: AlacConfig) -> io::Result<CafWriter<W>> {
        out.write_all(b"caff")?;
        // version 1, no flags
        out.write_all(&[0, 1, 0, 0])?;

        chunk_header(&mut out, b"desc", DESCRIPTION_BYTES)?;
        out.write_all(&f64::from(config.sample_rate).to_be_bytes())?;
        out.write_all(b"alac")?;
        out.write_all(&config.format_flags().to_be_bytes())?;
        // packets of variable size
        out.write_all(&0u32.to_be_bytes())?;
        out.write_all(&config.frame_length.to_be_bytes())?;
        out.write_all(&u32::from(config.channels).to_be_bytes())?;
        // no fixed bits per channel
        out.write_all(&0u32.to_be_bytes())?;

        let layout = config.layout_tag();
        if let Some(tag) = layout {
            chunk_header(&mut out, b"chan", CHANNEL_LAYOUT_BYTES)?;
            // no bitmap and no channel descriptions
            out.write_all(&[tag.to_be_bytes(), [0; 4], [0; 4]].concat())?;
        }

        let info_bytes = if layout.is_some() {
            LAYOUT_INFO_BYTES
        } else {
            0
        };
        let cookie_bytes = CONFIG_BYTES as u64 + u64::from(info_bytes);
        chunk_header(&mut out, b"kuki", cookie_bytes)?;
        out.write_all(&config.bytes)?;
        if let Some(tag) = layout {
            // the channel layout info: its size, its type, version 0, the
            // tag, two reserved fields
            let info = [
                LAYOUT_INFO_BYTES.to_be_bytes(),
                *b"chan",
                [0; 4],
                tag.to_be_bytes(),
                [0; 4],
                [0; 4],
            ];
            out.write_all(&info.concat())?;
        }

        let reserve_at = out.stream_position()?;
        chunk_header(&mut out, b"free", RESERVE_BYTES - CHUNK_HEADER_BYTES)?;
        out.write_all(&vec![0; (RESERVE_BYTES - CHUNK_HEADER_BYTES) as usize])?;

        let data_at = out.stream_position()?;
        // the size, set at the end, and no edits
        chunk_header(&mut out, b"data", u64::MAX)?;
        out.write_all(&0u32.to_be_bytes())?;

        Ok(CafWriter {
            out,
            config,
            reserve_at,
            data_at,
            data_bytes: 0,
            packet_sizes: Vec::new(),
            packets: 0,
            samples: 0,
        })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        self.out.write_all(frame.data)?;
        self.data_bytes += frame.data.len() as u64;
        variable_length(&mut self.packet_sizes, frame.data.len() as u64);
        self.packets += 1;
        let samples = partial_samples(frame.data).unwrap_or(self.config.frame_length);
        self.samples += u64::from(samples.min(self.config.frame_length));

        Ok(())
    }

    /// Writes the packet table and the data's size. Returns the output
    pub(super) fn finish(mut self) -> io::Result<W> {
        let mut table = Vec::new();
        table.extend(self.packets.to_be_bytes());
        table.extend(self.samples.to_be_bytes());
        // The table names no priming frames and no remainder. A decoder cuts
        // the remainder from the last packet's samples. A short ALAC packet
        // already holds only its own
        table.extend([0; 8]);
        table.extend(&self.packet_sizes);

        let table_bytes = CHUNK_HEADER_BYTES + table.len() as u64;
        let room_left = RESERVE_BYTES.checked_sub(table_bytes);
        let in_reserve = room_left.is_some_and(|left| left == 0 || left >= CHUNK_HEADER_BYTES);
        if in_reserve {
            self.out.seek(SeekFrom::Start(self.reserve_at))?;
        }

        chunk_header(&mut self.out, b"pakt", table.len() as u64)?;
        self.out.write_all(&table)?;
        if let Some(left) = room_left.filter(|&left| in_reserve && left > 0) {
            chunk_header(&mut self.out, b"free", left - CHUNK_HEADER_BYTES)?;
        }

        // the data's size counts its edit count
        self.out.seek(SeekFrom::Start(self.data_at + 4))?;
        self.out.write_all(&(self.data_bytes + 4).to_be_bytes())?;
        self.out.seek(SeekFrom::End(0))?;

        Ok(self.out)
    }
}

fn chunk_header(out: &mut impl Write, kind: &[u8; 4], size: u64) -> io::Result<()> {
    out.write_all(kind)?;
    out.write_all(&size.to_be_bytes())
}

/// Appends `value` in 7-bit groups, most significant first, each but the
/// last with its top bit set
fn variable_length(out: &mut Vec<u8>, value: u64) {
    let groups = (1..10).rev().filter(|&group| value >> (7 * group) != 0);
    for group in groups {
        out.push(0x80 | (value >> (7 * group)) as u8 & 0x7F);
    }

    out.push(value as u8 & 0x7F);
}

/// The samples of an ALAC packet that says it holds fewer than a frame.
/// `None` when it does not say. The packet's first element names the
/// count after its type, its instance tag, 12 unused bits and a flag
fn partial_samples(packet: &[u8]) -> Option<u32> {
    /// The element types that carry the count: a single channel, a pair,
    /// and LFE
    const AUDIO_ELEMENTS: [u8; 3] = [0, 1, 3];

    let mut bits = BitReader::endian(packet, BigEndian);
    let element: u8 = bits.read::<3, u8>().ok()?;
    if !AUDIO_ELEMENTS.contains(&element) {
        return None;
    }

    bits.skip(4 + 12).ok()?;
    let has_size = bits.read_bit().ok()?;
    // the shifted bytes and the uncompressed flag
    bits.skip(3).ok()?;

    match has_size {
        true => bits.read::<32, u32>().ok(),
        false => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn sizes_take_seven_bits_a_byte() {
        let mut out = Vec::new();
        for value in [0, 127, 128, 20000] {
            variable_length(&mut out, value);
        }
        assert_eq!(out, [0x00, 0x7F, 0x81, 0x00, 0x81, 0x9C, 0x20]);
    }

    #[test]
    fn a_short_packet_says_how_many_samples_it_holds() {
        // a pair with the size flag, then 1000 samples
        let short = [0x20, 0x00, 0x10, 0x00, 0x00, 0x07, 0xD0, 0x00];
        assert_eq!(partial_samples(&short), Some(1000));
        // a pair without it
        assert_eq!(partial_samples(&[0x20, 0x00, 0x00, 0x00]), None);
        // the end element
        assert_eq!(partial_samples(&[0xE0, 0x00, 0x10, 0x00]), None);
        assert_eq!(partial_samples(&[]), None);
    }

    /// A config of 4096 samples a packet at 16 bits and 44.1 kHz
    fn config_bytes(channels: u8) -> Vec<u8> {
        let mut config = vec![0, 0, 0x10, 0, 0, 16, 40, 10, 14, channels];
        config.extend([0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xAC, 0x44]);
        config
    }

    #[test]
    fn the_packet_table_takes_the_room_ahead_of_the_data() {
        let config = AlacConfig::parse(&config_bytes(2)).unwrap();
        let mut writer = CafWriter::new(Cursor::new(Vec::new()), config).unwrap();
        for packet in [
            &[0x20, 0, 0, 0][..],
            &[0x20, 0x00, 0x10, 0x00, 0x00, 0x07, 0xD0, 0x00],
        ] {
            let frame = DecodedFrame {
                data: packet,
                ..DecodedFrame::default()
            };
            writer.frame(frame).unwrap();
        }
        let file = writer.finish().unwrap().into_inner();

        let table_at = file.windows(4).position(|w| w == b"pakt").unwrap();
        let data_at = file.windows(4).position(|w| w == b"data").unwrap();
        assert!(table_at < data_at);
        let table = &file[table_at + 12..];
        // 2 packets, 4096 + 1000 samples, none primed or left over, the two
        // sizes
        assert_eq!(&table[..8], 2u64.to_be_bytes());
        assert_eq!(&table[8..16], 5096u64.to_be_bytes());
        assert_eq!(&table[16..24], [0; 8]);
        assert_eq!(&table[24..26], [4, 8]);
        assert_eq!(&file[table_at + 38..table_at + 42], b"free");
        assert_eq!(&file[data_at + 4..data_at + 12], 16u64.to_be_bytes());
        assert_eq!(file.len(), data_at + 12 + 4 + 12);
    }

    #[test]
    fn a_file_of_more_than_two_channels_names_its_layout() {
        let config = AlacConfig::parse(&config_bytes(6)).unwrap();
        let file = CafWriter::new(Cursor::new(Vec::new()), config).unwrap();
        let file = file.finish().unwrap().into_inner();

        let chan = file.windows(4).position(|w| w == b"chan").unwrap();
        assert_eq!(&file[chan + 12..chan + 16], MPEG_5_1_D.to_be_bytes());
        let kuki = file.windows(4).position(|w| w == b"kuki").unwrap();
        assert_eq!(&file[kuki + 4..kuki + 12], 48u64.to_be_bytes());
        assert!(AlacConfig::parse(&config_bytes(2)[..20]).is_err());
    }
}
