use std::borrow::Cow;
use std::io::{self, Write};

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use muxkit::SourceTrack;

use super::{DecodedFrame, ExtractError};

/// The id_syn_ele of a program config element
const ID_PCE: u8 = 5;

/// The bytes of an ADTS header without a CRC
const HEADER_BYTES: usize = 7;

/// The longest frame an ADTS header holds the length of, its header
/// included
const MOST_FRAME_BYTES: usize = (1 << 13) - 1;

/// Channels by channelConfiguration, from ISO/IEC 14496-3 and ITU-R
/// BS.1196. 0 leaves them to a program config element
const CHANNELS_BY_CONFIGURATION: [u32; 16] = [0, 1, 2, 3, 4, 5, 6, 8, 0, 3, 4, 7, 8, 24, 8, 12];

/// The lowest rate in Hz that takes each sampling frequency index, from
/// ISO/IEC 14496-3's mapping of rates to indexes. A lower rate takes 11
const LOWEST_RATE_BY_INDEX: [u32; 11] = [
    92017, 75132, 55426, 46009, 37566, 27713, 23004, 18783, 13856, 11502, 9391,
];

/// The audio object types of SBR and of parametric stereo. The core
/// object type follows each in an AudioSpecificConfig
const SBR: u8 = 5;
const PS: u8 = 29;

/// What every ADTS header of a track holds
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Adts {
    mpeg2: bool,
    /// The core audio object type less 1
    profile: u8,
    sampling_index: u8,
    channel_configuration: u8,
    /// The program config element that goes in front of the first frame,
    /// with its id_syn_ele
    program_config: Option<Vec<u8>>,
}

impl Adts {
    /// The headers of the AAC track `track`, whose decoded CodecPrivate is
    /// `codec_private`. `A_AAC` takes its AudioSpecificConfig. The older
    /// ids name the MPEG version and the profile
    pub(super) fn of(track: &SourceTrack, codec_private: Option<&[u8]>) -> Result<Adts, String> {
        let sampling_index = sampling_index(track.sampling_frequency);
        if track.codec_id != "A_AAC" {
            let unknown = || format!("is {}, an AAC id remuxkit does not know", track.codec_id);
            let named = track
                .codec_id
                .strip_prefix("A_AAC/MPEG")
                .ok_or_else(unknown)?;
            let (version, profile) = named.split_once('/').ok_or_else(unknown)?;
            let mpeg2 = match version {
                "2" => true,
                "4" => false,
                _ => return Err(unknown()),
            };
            let profile = match profile {
                "MAIN" => 0,
                "LC" => 1,
                profile if profile.contains("SBR") => 1,
                "SSR" => 2,
                "LTP" => 3,
                _ => return Err(unknown()),
            };

            return Ok(Adts {
                mpeg2,
                profile,
                sampling_index,
                // the header has three bits for them
                channel_configuration: (track.channels & 7) as u8,
                program_config: None,
            });
        }

        let config = codec_private.ok_or("has no CodecPrivate, which A_AAC needs")?;
        let config = AudioConfig::parse(config)?;
        // a program config element names the channels in place of the
        // header's configuration
        let channels = CHANNELS_BY_CONFIGURATION[config.configuration];
        let channel_configuration = match channels {
            _ if config.program_config.is_some() => 0,
            7 | 9.. => {
                return Err(format!(
                    "is AAC of {channels} channels, which ADTS cannot carry"
                ));
            }
            8 => 7,
            channels => channels as u8,
        };

        Ok(Adts {
            mpeg2: false,
            profile: config.object_type - 1,
            sampling_index,
            channel_configuration,
            program_config: config.program_config,
        })
    }

    /// The header of a frame of `length` bytes, the header's included
    fn header(&self, length: usize) -> [u8; HEADER_BYTES] {
        let channels = self.channel_configuration;
        [
            0xFF,
            // MPEG version, layer 0, no CRC
            0xF0 | u8::from(self.mpeg2) << 3 | 1,
            self.profile << 6 | self.sampling_index << 2 | (channels & 4) >> 2,
            (channels & 3) << 6 | (length >> 11) as u8,
            (length >> 3) as u8,
            // the buffer fullness 0x7FF, then one raw data block
            ((length & 7) as u8) << 5 | 0x1F,
            0xFC,
        ]
    }
}

/// The sampling frequency index of `rate` Hz, its fraction dropped
fn sampling_index(rate: f64) -> u8 {
    let rate = rate as u32;
    let index = LOWEST_RATE_BY_INDEX
        .iter()
        .position(|&lowest| rate >= lowest);

    index.unwrap_or(LOWEST_RATE_BY_INDEX.len()) as u8
}

/// What ADTS takes from an AudioSpecificConfig
struct AudioConfig {
    /// The core object type, after SBR or parametric stereo
    object_type: u8,
    /// channelConfiguration
    configuration: usize,
    /// The program config element of a config whose channelConfiguration
    /// leaves the channels to one, with its id_syn_ele
    program_config: Option<Vec<u8>>,
}

impl AudioConfig {
    fn parse(config: &[u8]) -> Result<AudioConfig, String> {
        let cut_short = |_: io::Error| "has an AudioSpecificConfig that is cut short".to_owned();
        let mut r = BsIoSliceReader::from_slice(config);
        let mut object_type = read_object_type(&mut r).map_err(cut_short)?;
        skip_sampling_frequency(&mut r).map_err(cut_short)?;
        let configuration: usize = r.read::<4, u8>().map_err(cut_short)?.into();
        if matches!(object_type, SBR | PS) {
            skip_sampling_frequency(&mut r).map_err(cut_short)?;
            object_type = read_object_type(&mut r).map_err(cut_short)?;
        }

        if !(1..=4).contains(&object_type) {
            return Err(format!(
                "is AAC of object type {object_type}, which ADTS cannot carry"
            ));
        }

        let mut program_config = None;
        if CHANNELS_BY_CONFIGURATION[configuration] == 0 {
            // GASpecificConfig: frameLengthFlag, dependsOnCoreCoder with its
            // coreCoderDelay, extensionFlag, then the element
            r.skip_n(1).map_err(cut_short)?;
            if r.read_bit().map_err(cut_short)? {
                r.skip_n(14).map_err(cut_short)?;
            }

            r.skip_n(1).map_err(cut_short)?;
            program_config = Some(copy_program_config(&mut r).map_err(cut_short)?);
        }

        Ok(AudioConfig {
            object_type,
            configuration,
            program_config,
        })
    }
}

fn read_object_type(r: &mut BsIoSliceReader) -> io::Result<u8> {
    match r.read::<5, u8>()? {
        31 => Ok(32 + r.read::<6, u8>()?),
        object_type => Ok(object_type),
    }
}

/// Reads past a sampling frequency index, and the rate an escape index
/// gives in full
fn skip_sampling_frequency(r: &mut BsIoSliceReader) -> io::Result<()> {
    if r.read::<4, u8>()? == 15 {
        r.skip_n(24)?;
    }

    Ok(())
}

/// A copy of the program config element `r` is at, with an id_syn_ele in
/// front. The element's byte alignment counts from the start of `r`'s
/// data. The copy's counts from the copy's start
fn copy_program_config(r: &mut BsIoSliceReader) -> io::Result<Vec<u8>> {
    let mut w = BitstreamIoWriter::with_capacity(32);
    w.write::<3, u8>(ID_PCE)?;
    let mut copy = |r: &mut BsIoSliceReader, bits| copy_bits(r, &mut w, bits);

    // element_instance_tag, object_type, sampling_frequency_index
    copy(r, 4 + 2 + 4)?;
    let front = copy(r, 4)?;
    let side = copy(r, 4)?;
    let back = copy(r, 4)?;
    let lfe = copy(r, 2)?;
    let assoc_data = copy(r, 3)?;
    let valid_cc = copy(r, 4)?;
    // the mono, stereo and matrix mixdowns
    for present_bits in [4, 4, 3] {
        if copy(r, 1)? == 1 {
            copy(r, present_bits)?;
        }
    }

    // each element's is_cpe and tag, then the LFE, data and coupling
    // elements' tags
    for (count, bits) in [
        (front + side + back, 5),
        (lfe, 4),
        (assoc_data, 4),
        (valid_cc, 5),
    ] {
        for _ in 0..count {
            copy(r, bits)?;
        }
    }

    let at = r.position_in_bits()?;
    r.skip_n(((8 - at % 8) % 8) as u32)?;
    w.byte_align()?;
    let comment_bytes = r.read::<8, u8>()?;
    w.write::<8, u8>(comment_bytes)?;
    for _ in 0..comment_bytes {
        w.write::<8, u8>(r.read::<8, u8>()?)?;
    }

    Ok(w.into_inner())
}

/// The next `bits` of `r`, written to `w` too
fn copy_bits(r: &mut BsIoSliceReader, w: &mut BitstreamIoWriter, bits: u32) -> io::Result<u32> {
    let value = r.read_var(bits)?;
    w.write_var(bits, value)?;

    Ok(value)
}

pub(super) struct AdtsWriter<W> {
    pub(super) out: W,
    adts: Adts,
    /// The track as messages name it
    label: String,
}

impl<W: Write> AdtsWriter<W> {
    pub(super) fn new(out: W, adts: Adts, label: &str) -> AdtsWriter<W> {
        let label = label.to_owned();
        AdtsWriter { out, adts, label }
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> Result<(), ExtractError> {
        // the first frame with data takes the element, unless it starts
        // with one
        let mut data = Cow::Borrowed(frame.data);
        if let Some(&first) = frame.data.first()
            && let Some(element) = self.adts.program_config.take()
            && first >> 5 != ID_PCE
        {
            data = Cow::Owned([element.as_slice(), frame.data].concat());
        }

        let length = data.len() + HEADER_BYTES;
        if length > MOST_FRAME_BYTES {
            return Err(ExtractError::Track {
                track: self.label.clone(),
                reason: format!(
                    "has an AAC frame of {} bytes, more than ADTS holds",
                    data.len()
                ),
            });
        }

        self.out.write_all(&self.adts.header(length))?;
        self.out.write_all(&data)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(codec_id: &str, rate: f64, channels: u64) -> SourceTrack {
        SourceTrack {
            codec_id: codec_id.to_owned(),
            sampling_frequency: rate,
            channels,
            ..SourceTrack::default()
        }
    }

    #[test]
    fn the_rate_takes_the_index_of_the_nearest_standard_rate() {
        for (rate, index) in [
            (96000.0, 0),
            (48000.0, 3),
            (44100.0, 4),
            (46008.9, 4),
            (24000.0, 6),
            (8000.0, 11),
            (7350.0, 11),
        ] {
            assert_eq!(sampling_index(rate), index, "{rate}");
        }
    }

    #[test]
    fn an_lc_config_gives_its_profile_and_channels() {
        // LC, 48 kHz, 5.1
        let adts = Adts::of(&track("A_AAC", 48000.0, 6), Some(&[0x11, 0xB0])).unwrap();
        assert_eq!((adts.profile, adts.sampling_index), (1, 3));
        assert_eq!(adts.channel_configuration, 6);
        assert_eq!(
            adts.header(7 + 0x123),
            [0xFF, 0xF1, 0x4D, 0x80, 0x25, 0x5F, 0xFC]
        );
    }

    #[test]
    fn explicit_sbr_takes_the_core_object_type() {
        // SBR, 24 kHz, stereo, extension 48 kHz, then LC
        let adts = Adts::of(&track("A_AAC", 24000.0, 2), Some(&[0x2B, 0x11, 0x88, 0x00])).unwrap();
        assert_eq!((adts.profile, adts.channel_configuration), (1, 2));
    }

    #[test]
    fn eight_channels_are_configuration_7_and_seven_are_refused() {
        // LC, 48 kHz, configuration 7
        let adts = Adts::of(&track("A_AAC", 48000.0, 8), Some(&[0x11, 0xB8])).unwrap();
        assert_eq!(adts.channel_configuration, 7);
        // configuration 11 is 6.1
        assert!(Adts::of(&track("A_AAC", 48000.0, 7), Some(&[0x11, 0xD8])).is_err());
        // object type 23, Low Delay
        assert!(Adts::of(&track("A_AAC", 48000.0, 2), Some(&[0xB9, 0x90])).is_err());
    }

    /// LC at 48 kHz with channelConfiguration 0, then an element of 5.1:
    /// front C and L R, back Ls Rs, one LFE
    fn config_with_program_element() -> Vec<u8> {
        let mut w = BitstreamIoWriter::with_capacity(16);
        let mut put = |bits: u32, value: u32| w.write_var(bits, value).unwrap();
        // the object type, the sampling frequency index, the configuration,
        // then frameLengthFlag, dependsOnCoreCoder and extensionFlag
        for (bits, value) in [(5, 2), (4, 3), (4, 0), (3, 0)] {
            put(bits, value);
        }
        // the tag, the object type, the index, then 2 front, 0 side, 1
        // back and 1 LFE element, no data or coupling element, no mixdown
        let counts = [(4, 2), (4, 0), (4, 1), (2, 1), (3, 0), (4, 0), (3, 0)];
        for (bits, value) in [(4, 0), (2, 1), (4, 3)].into_iter().chain(counts) {
            put(bits, value);
        }
        // each element's pair flag and tag: C, L R, Ls Rs, LFE
        for (bits, value) in [(5, 0), (5, 0b10000), (5, 0b10001), (4, 0)] {
            put(bits, value);
        }

        w.byte_align().unwrap();
        // no comment
        w.write::<8, u8>(0).unwrap();
        w.into_inner()
    }

    fn frame(data: &[u8]) -> DecodedFrame<'_> {
        DecodedFrame {
            data,
            keyframe: true,
            ..DecodedFrame::default()
        }
    }

    #[test]
    fn a_program_element_goes_in_front_of_the_first_frame_with_data() {
        let config = config_with_program_element();
        let adts = Adts::of(&track("A_AAC", 48000.0, 6), Some(&config)).unwrap();
        assert_eq!(adts.channel_configuration, 0);
        let element = adts.program_config.clone().unwrap();
        assert_eq!(element, [0xA0, 0x99, 0x00, 0xA0, 0x00, 0x21, 0x10, 0x00]);

        let mut writer = AdtsWriter::new(Vec::new(), adts.clone(), "1");
        for data in [&[][..], &[0x21, 0x10], &[0x21, 0x11]] {
            writer.frame(frame(data)).unwrap();
        }

        let expected = [
            &adts.header(7)[..],
            &adts.header(7 + 10),
            &element,
            &[0x21, 0x10],
            &adts.header(7 + 2),
            &[0x21, 0x11],
        ];
        assert_eq!(writer.out, expected.concat());

        // a frame that opens with an element of its own
        let mut writer = AdtsWriter::new(Vec::new(), adts.clone(), "1");
        writer.frame(frame(&[0xA0, 0x01])).unwrap();
        assert_eq!(
            writer.out,
            [&adts.header(7 + 2)[..], &[0xA0, 0x01]].concat()
        );
    }

    #[test]
    fn the_older_ids_name_the_version_and_the_profile() {
        let adts = Adts::of(&track("A_AAC/MPEG2/LC/SBR", 22050.0, 2), None).unwrap();
        assert!(adts.mpeg2);
        assert_eq!((adts.profile, adts.sampling_index), (1, 7));
        let adts = Adts::of(&track("A_AAC/MPEG4/MAIN", 44100.0, 1), None).unwrap();
        assert!(!adts.mpeg2);
        assert_eq!(adts.profile, 0);
        assert!(Adts::of(&track("A_AAC/MPEG4/HE", 44100.0, 1), None).is_err());
        assert!(Adts::of(&track("A_AAC/MPEG3/LC", 44100.0, 1), None).is_err());
    }
}
