mod ac3;
mod dts;
mod truehd;

use std::io::{self, Cursor};

use bitstream_io::{BigEndian, BitRead, BitReader};

use super::types::{ExtendedSurround, SpatialAudio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioFactsCodec {
    Ac3,
    Eac3,
    TrueHd,
    Dts,
}

impl AudioFactsCodec {
    /// `name` is ffprobe's codec name
    pub(crate) fn from_codec_name(name: &str) -> Option<AudioFactsCodec> {
        match name {
            "ac3" => Some(AudioFactsCodec::Ac3),
            "eac3" => Some(AudioFactsCodec::Eac3),
            "truehd" => Some(AudioFactsCodec::TrueHd),
            "dts" => Some(AudioFactsCodec::Dts),
            _ => None,
        }
    }

    /// ffprobe's name of the codec
    pub(crate) fn codec_name(self) -> &'static str {
        match self {
            AudioFactsCodec::Ac3 => "ac3",
            AudioFactsCodec::Eac3 => "eac3",
            AudioFactsCodec::TrueHd => "truehd",
            AudioFactsCodec::Dts => "dts",
        }
    }
}

/// What an audio track's first frames say beyond ffprobe
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AudioFacts {
    pub(crate) spatial: SpatialAudio,
    pub(crate) extended_surround: Option<ExtendedSurround>,
    /// dB, AC-3 and E-AC-3 only
    pub(crate) dialnorm: Option<i8>,
}

/// `frames` are the track's first frames, end to end, with no container.
/// A frame that cannot be read ends the reading. The facts read before it
/// stay
pub(crate) fn read_audio_facts(codec: AudioFactsCodec, frames: &[u8]) -> AudioFacts {
    match codec {
        AudioFactsCodec::Ac3 | AudioFactsCodec::Eac3 => ac3::read_ac3_facts(frames),
        AudioFactsCodec::TrueHd => truehd::read_truehd_facts(frames),
        AudioFactsCodec::Dts => dts::read_dts_facts(frames),
    }
}

/// The channels of an AC-3 or E-AC-3 access unit, with no container. An
/// E-AC-3 unit's dependent substreams add theirs. `None` when the unit does
/// not start with a syncframe whose header reads
pub(crate) fn ac3_channels(unit: &[u8]) -> Option<u32> {
    ac3::read_ac3_channels(unit)
}

type Bits<'a> = BitReader<Cursor<&'a [u8]>, BigEndian>;

fn bit_reader(bytes: &[u8]) -> Bits<'_> {
    BitReader::endian(Cursor::new(bytes), BigEndian)
}

fn invalid_data(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// `dsurexmod` and the TrueHD 8-channel modifier for Dolby Surround EX
const SURROUND_EX_MODE: u8 = 2;

/// The objects of an Atmos programme and the channels of its bed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObjectLayout {
    objects: u32,
    /// The bed's channels as a mask of `BED_CHANNEL_NAMES`
    bed: Option<u32>,
}

/// Without a layout, Atmos has no objects or bed
fn atmos_from_layout(layout: Option<ObjectLayout>) -> SpatialAudio {
    SpatialAudio::Atmos {
        objects: layout.map(|l| l.objects),
        bed: layout.and_then(|l| l.bed).and_then(bed_names),
    }
}

/// The names of the bed channels by their bit in
/// `nonstd_bed_channel_assignment_mask`
const BED_CHANNEL_NAMES: [&str; 17] = [
    "L", "R", "C", "LFE", "Ls", "Rs", "Lrs", "Rrs", "Lvh", "Rvh", "Lts", "Rts", "Lrh", "Rrh", "Lw",
    "Rw", "LFE2",
];

/// The wide pair is named before the heights
const BED_NAME_ORDER: [usize; 17] = [0, 1, 2, 3, 4, 5, 6, 7, 14, 15, 8, 9, 10, 11, 12, 13, 16];

const BED_LFE: u32 = 1 << 3;

/// The channels each bit of `bed_channel_assignment_mask` stands for
const STANDARD_BED_WIDTHS: [u32; 10] = [2, 1, 1, 2, 2, 2, 2, 2, 2, 1];

/// E-AC-3's object audio metadata and TrueHD's 16-channel presentation
/// both hold a `program_assignment()`. `channels` is the object count
/// they give. A programme of objects alone counts its LFE among them
fn read_program_assignment(r: &mut Bits, channels: u32) -> io::Result<ObjectLayout> {
    let dynamic_objects_only = r.read_bit()?;
    if dynamic_objects_only {
        let lfe = r.read_bit()?;
        return Ok(ObjectLayout {
            objects: channels.saturating_sub(u32::from(lfe)),
            bed: lfe.then_some(BED_LFE),
        });
    }

    let content = r.read::<4, u8>()?;
    let mut bed = None;
    if content & 1 != 0 {
        r.skip(1)?; // b_bed_object_chan_distribute
        let instances = if r.read_bit()? {
            r.read::<3, u32>()? + 2
        } else {
            1
        };
        for _ in 0..instances {
            let lfe_only = r.read_bit()?;
            let mask = if lfe_only {
                BED_LFE
            } else if r.read_bit()? {
                standard_bed_mask(r.read::<10, u16>()?)
            } else {
                r.read::<17, u32>()?
            };
            bed = Some(bed.unwrap_or(0) | mask);
        }
    }

    if content & 2 != 0 {
        r.skip(3)?; // intermediate_spatial_format_idx
    }

    let mut objects = 0;
    if content & 4 != 0 {
        objects = r.read::<5, u32>()?;
        if objects == 31 {
            objects += r.read::<7, u32>()?;
        }

        objects += 1;
    }

    Ok(ObjectLayout { objects, bed })
}

/// A `bed_channel_assignment_mask` as a `nonstd_bed_channel_assignment_mask`.
/// Its bits stand for one channel or a pair each
fn standard_bed_mask(standard: u16) -> u32 {
    let mut mask = 0;
    let mut channel = 0;
    for (bit, width) in STANDARD_BED_WIDTHS.into_iter().enumerate() {
        if standard & (1 << bit) != 0 {
            mask |= ((1 << width) - 1) << channel;
        }

        channel += width;
    }

    mask
}

/// The names are joined by spaces. `None` for an empty bed
fn bed_names(mask: u32) -> Option<String> {
    let names: Vec<&str> = (BED_NAME_ORDER.into_iter())
        .filter(|&bit| mask & (1 << bit) != 0)
        .map(|bit| BED_CHANNEL_NAMES[bit])
        .collect();

    (!names.is_empty()).then(|| names.join(" "))
}

#[cfg(test)]
mod tests {
    use bitstream_io::{BitWrite, BitWriter};

    use super::*;

    pub(super) const AC3_SURROUND_EX: &[u8] =
        include_bytes!("../../../tests/fixtures/green-mile/audio-1.bin");
    pub(super) const AC3_STEREO: &[u8] =
        include_bytes!("../../../tests/fixtures/audio-facts/ac3-stereo.bin");
    pub(super) const EAC3_5_1: &[u8] =
        include_bytes!("../../../tests/fixtures/audio-facts/eac3-5.1.bin");
    pub(super) const EAC3_JOC: &[u8] =
        include_bytes!("../../../tests/fixtures/audio-facts/eac3-joc.bin");
    pub(super) const TRUEHD_ATMOS: &[u8] =
        include_bytes!("../../../tests/fixtures/green-mile/audio-0.bin");
    pub(super) const DTS_ES: &[u8] =
        include_bytes!("../../../tests/fixtures/audio-facts/dts-es.bin");
    pub(super) const DTS_HD_MA: &[u8] =
        include_bytes!("../../../tests/fixtures/pianist/audio-0.bin");

    pub(super) fn atmos_with(objects: u32, bed: &str) -> SpatialAudio {
        SpatialAudio::Atmos {
            objects: Some(objects),
            bed: Some(bed.to_owned()),
        }
    }

    /// The first frames of real tracks give their dialnorm, Surround EX,
    /// DTS-ES, and Atmos objects and bed
    #[test]
    fn reads_the_facts_of_real_tracks() {
        let cases = [
            (
                "ac3-surround-ex",
                AudioFactsCodec::Ac3,
                AC3_SURROUND_EX,
                AudioFacts {
                    extended_surround: Some(ExtendedSurround::SurroundEx),
                    dialnorm: Some(-31),
                    ..AudioFacts::default()
                },
            ),
            // Dolby Surround in stereo is no Surround EX
            (
                "ac3-stereo",
                AudioFactsCodec::Ac3,
                AC3_STEREO,
                AudioFacts {
                    dialnorm: Some(-27),
                    ..AudioFacts::default()
                },
            ),
            (
                "eac3-5.1",
                AudioFactsCodec::Eac3,
                EAC3_5_1,
                AudioFacts {
                    dialnorm: Some(-29),
                    ..AudioFacts::default()
                },
            ),
            (
                "eac3-joc",
                AudioFactsCodec::Eac3,
                EAC3_JOC,
                AudioFacts {
                    spatial: atmos_with(15, "LFE"),
                    dialnorm: Some(-22),
                    ..AudioFacts::default()
                },
            ),
            (
                "truehd-atmos",
                AudioFactsCodec::TrueHd,
                TRUEHD_ATMOS,
                AudioFacts {
                    spatial: atmos_with(11, "LFE"),
                    ..AudioFacts::default()
                },
            ),
            (
                "dts-es",
                AudioFactsCodec::Dts,
                DTS_ES,
                AudioFacts {
                    extended_surround: Some(ExtendedSurround::DtsEs),
                    ..AudioFacts::default()
                },
            ),
            (
                "dts-hd-ma",
                AudioFactsCodec::Dts,
                DTS_HD_MA,
                AudioFacts::default(),
            ),
        ];

        for (name, codec, frames, expected) in cases {
            assert_eq!(read_audio_facts(codec, frames), expected, "{name}");
        }
    }

    /// A programme of a bed and objects, as an Atmos stream with a 5.1 bed
    /// writes it
    #[test]
    fn reads_a_bed_and_objects_from_a_program_assignment() {
        let mut writer = BitWriter::endian(Vec::new(), BigEndian);
        writer.write_bit(false).unwrap(); // not objects alone
        writer.write::<4, u8>(0b0101).unwrap(); // a bed and objects
        writer.write::<2, u8>(0).unwrap(); // one bed, not distributed
        writer.write::<2, u8>(0b01).unwrap(); // not LFE alone, standard
        writer.write::<10, u16>(0b00_0000_1111).unwrap(); // L R C LFE Ls Rs
        writer.write::<5, u8>(9).unwrap(); // 10 objects
        writer.byte_align().unwrap();
        let bytes = writer.into_writer();

        let layout = read_program_assignment(&mut bit_reader(&bytes), 0).unwrap();
        assert_eq!(layout.objects, 10);
        let bed = layout.bed.and_then(bed_names);
        assert_eq!(bed.as_deref(), Some("L R C LFE Ls Rs"));
    }

    /// The wide pair is named before the heights
    #[test]
    fn names_the_wide_pair_before_the_heights() {
        // L R, C, LFE, Ls Rs, Lrs Rrs, the front heights and the wide pair
        let standard = 0b01_0011_1111;
        let names = bed_names(standard_bed_mask(standard));
        let expected = "L R C LFE Ls Rs Lrs Rrs Lw Rw Lvh Rvh";
        assert_eq!(names.as_deref(), Some(expected));
        assert_eq!(bed_names(BED_LFE).as_deref(), Some("LFE"));
        assert_eq!(bed_names(0), None);
    }
}
