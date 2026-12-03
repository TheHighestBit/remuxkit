mod ac3;
mod dts;
mod truehd;
mod wavpack;

use std::io::{self, Cursor};
use std::path::Path;

use bitstream_io::{BigEndian, BitRead, BitReader};

use super::types::{ExtendedSurround, FirstFrame, MediaInfo, SpatialAudio, Track};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioFactsCodec {
    Ac3,
    Eac3,
    TrueHd,
    Dts,
    WavPack,
}

impl AudioFactsCodec {
    /// `name` is ffprobe's codec name
    pub(crate) fn from_codec_name(name: &str) -> Option<AudioFactsCodec> {
        match name {
            "ac3" => Some(AudioFactsCodec::Ac3),
            "eac3" => Some(AudioFactsCodec::Eac3),
            "truehd" => Some(AudioFactsCodec::TrueHd),
            "dts" => Some(AudioFactsCodec::Dts),
            "wavpack" => Some(AudioFactsCodec::WavPack),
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
            AudioFactsCodec::WavPack => "wavpack",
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
    /// What the header of the first frame says of the frames. `None` for
    /// TrueHD, whose rate tells its frames, and for a DTS track without a
    /// core
    pub(crate) first_frame: Option<FirstFrame>,
    /// Whether the frames start with a whole frame of the codec. A TrueHD
    /// track starts with an access unit that has a major sync
    pub(crate) starts_with_a_frame: bool,
}

/// `frames` are the track's first frames, end to end, with no container.
/// A frame that cannot be read ends the reading. The facts read before it
/// stay
pub(crate) fn read_audio_facts(codec: AudioFactsCodec, frames: &[u8]) -> AudioFacts {
    match codec {
        AudioFactsCodec::Ac3 | AudioFactsCodec::Eac3 => ac3::read_ac3_facts(frames),
        AudioFactsCodec::TrueHd => truehd::read_truehd_facts(frames),
        AudioFactsCodec::Dts => dts::read_dts_facts(frames),
        AudioFactsCodec::WavPack => wavpack::read_wavpack_facts(frames),
    }
}

/// The channels of an AC-3 or E-AC-3 access unit, with no container. An
/// E-AC-3 unit's dependent substreams add theirs. `None` when the unit does
/// not start with a syncframe whose header reads
pub(crate) fn ac3_channels(unit: &[u8]) -> Option<u32> {
    ac3::read_ac3_channels(unit)
}

/// The bytes of the AC-3 or E-AC-3 syncframe that `bytes` starts with, as
/// its header states them (ATSC A/52). They may run past `bytes`. `None`
/// where `bytes` starts with no syncframe
pub(crate) fn ac3_syncframe_bytes(bytes: &[u8]) -> Option<usize> {
    ac3::syncframe_bytes(bytes)
}

/// The bytes of the DTS frame that `bytes` starts with, a core or an
/// extension substream, as its header states them. A core takes the bytes
/// up to an extension substream that follows it. They may run past
/// `bytes`. `None` where `bytes` starts with neither
pub(crate) fn dts_frame_bytes(bytes: &[u8]) -> Option<usize> {
    dts::frame_bytes(bytes)
}

/// Whether `bytes` start with an access unit that has a major sync, of
/// TrueHD or of MLP by ffprobe's name of the format, `truehd` or `mlp`
pub(crate) fn starts_with_a_major_sync(bytes: &[u8], format: &str) -> bool {
    let major_sync = truehd::major_sync_of_format(format);

    major_sync.is_some_and(|major_sync| truehd::starts_with_a_major_sync(bytes, major_sync))
}

/// The bytes of a bare TrueHD or MLP file's start that show whether it
/// starts with an access unit that has a major sync
const ACCESS_UNIT_START_BYTES: usize = 8;

/// Sets whether the bare TrueHD or MLP file `input` starts with an access
/// unit that has a major sync, on the file's sound track. `info` is the
/// file's probe. A file of another format, or one that cannot be read, is
/// left as it is.
///
/// ffmpeg's parser passes over the bytes ahead of the first such unit. The
/// first packet the probe reads shows none of them. A file of TrueHD with
/// its AC-3 frames between the units starts with an AC-3 frame. ffmpeg's
/// parser loses most of the units of such a file [measured].
///
/// Must be called from within a tokio runtime
pub(crate) async fn read_bare_truehd_start(info: &mut MediaInfo, input: &Path) {
    use tokio::io::AsyncReadExt as _;

    let format = info.container.format.as_deref().unwrap_or_default();
    if truehd::major_sync_of_format(format).is_none() {
        return;
    }
    let Ok(mut file) = tokio::fs::File::open(input).await else {
        return;
    };
    let mut start = [0; ACCESS_UNIT_START_BYTES];
    if file.read_exact(&mut start).await.is_err() {
        return;
    }

    let starts_with_a_frame = starts_with_a_major_sync(&start, format);
    for track in &mut info.tracks {
        if let Track::Audio(audio) = track {
            audio.starts_with_a_frame = Some(starts_with_a_frame);
        }
    }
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

    /// What the header of a first frame says of the frames, at 48 kHz
    pub(super) fn frames_of(samples: u32, source_bits: Option<u8>) -> Option<FirstFrame> {
        Some(FirstFrame {
            samples,
            rate: 48_000,
            source_bits,
        })
    }

    /// The first frames of real tracks give their dialnorm, Surround EX,
    /// DTS-ES, Atmos objects and bed, and how long their frames last. An
    /// AC-3 or E-AC-3 frame of six blocks holds 1536 samples, and a DTS
    /// core of 16 sample blocks holds 512. Each fixture's header codes 48
    /// kHz. A TrueHD frame's rate gives its samples, and its facts leave
    /// them out. Each fixture starts with a whole frame of its codec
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
                    first_frame: frames_of(1536, None),
                    starts_with_a_frame: true,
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
                    first_frame: frames_of(1536, None),
                    starts_with_a_frame: true,
                    ..AudioFacts::default()
                },
            ),
            (
                "eac3-5.1",
                AudioFactsCodec::Eac3,
                EAC3_5_1,
                AudioFacts {
                    dialnorm: Some(-29),
                    first_frame: frames_of(1536, None),
                    starts_with_a_frame: true,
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
                    first_frame: frames_of(1536, None),
                    starts_with_a_frame: true,
                    ..AudioFacts::default()
                },
            ),
            (
                "truehd-atmos",
                AudioFactsCodec::TrueHd,
                TRUEHD_ATMOS,
                AudioFacts {
                    spatial: atmos_with(11, "LFE"),
                    starts_with_a_frame: true,
                    ..AudioFacts::default()
                },
            ),
            (
                "dts-es",
                AudioFactsCodec::Dts,
                DTS_ES,
                AudioFacts {
                    extended_surround: Some(ExtendedSurround::DtsEs),
                    // a PCMR of 5: 24 bits, the surrounds mastered in DTS-ES
                    first_frame: frames_of(512, Some(24)),
                    starts_with_a_frame: true,
                    ..AudioFacts::default()
                },
            ),
            (
                "dts-hd-ma",
                AudioFactsCodec::Dts,
                DTS_HD_MA,
                // a PCMR of 6: 24 bits
                AudioFacts {
                    first_frame: frames_of(512, Some(24)),
                    starts_with_a_frame: true,
                    ..AudioFacts::default()
                },
            ),
        ];

        for (name, codec, frames, expected) in cases {
            assert_eq!(read_audio_facts(codec, frames), expected, "{name}");
        }
    }

    /// A track's first frames that do not start with a whole frame of its
    /// codec: behind bytes that are no frame, from a frame's second byte, or
    /// with the first frame cut short. A TrueHD track starts with an access
    /// unit that has a major sync
    #[test]
    fn says_whether_the_first_frames_start_with_a_whole_frame() {
        let ahead = b"no frame here, ".repeat(10);
        let cases = [
            (AudioFactsCodec::Ac3, AC3_STEREO),
            (AudioFactsCodec::Eac3, EAC3_5_1),
            (AudioFactsCodec::TrueHd, TRUEHD_ATMOS),
            (AudioFactsCodec::Dts, DTS_HD_MA),
        ];

        for (codec, frames) in cases {
            let starts = |bytes: &[u8]| read_audio_facts(codec, bytes).starts_with_a_frame;
            assert!(starts(frames), "{codec:?}");
            assert!(
                !starts(&[&ahead[..], frames].concat()),
                "{codec:?} behind bytes"
            );
            assert!(!starts(&frames[1..]), "{codec:?} from its second byte");
        }
        let cut = |codec, frames: &[u8]| read_audio_facts(codec, &frames[..100]);
        assert!(!cut(AudioFactsCodec::Ac3, AC3_STEREO).starts_with_a_frame);
        assert!(!cut(AudioFactsCodec::Dts, DTS_HD_MA).starts_with_a_frame);
    }

    /// The probe reads the first bytes of a bare TrueHD or MLP file, since
    /// ffmpeg's parser passes over what lies ahead of the first access unit
    /// with a major sync. A file that starts with an AC-3 frame does not
    /// start with such a unit. An MLP file starts with MLP's major sync. A
    /// file of another format is not read
    #[tokio::test]
    async fn reads_whether_a_bare_truehd_file_starts_with_a_unit_that_has_a_major_sync() {
        let dir = tempfile::tempdir().unwrap();
        let ac3_frame = &AC3_STEREO[..ac3::syncframe_bytes(AC3_STEREO).unwrap()];
        let cases = [
            ("truehd", TRUEHD_ATMOS.to_vec(), Some(true)),
            ("truehd", [ac3_frame, TRUEHD_ATMOS].concat(), Some(false)),
            ("mlp", TRUEHD_ATMOS.to_vec(), Some(false)),
            ("ac3", AC3_STEREO.to_vec(), None),
        ];

        for (n, (format, bytes, expected)) in cases.into_iter().enumerate() {
            let path = dir.path().join(format!("{n}.{format}"));
            std::fs::write(&path, bytes).unwrap();
            let mut info = crate::testing::info(vec![crate::testing::audio(0)]);
            info.container.format = Some(format.to_owned());

            read_bare_truehd_start(&mut info, &path).await;

            let Track::Audio(audio) = &info.tracks[0] else {
                unreachable!();
            };
            assert_eq!(audio.starts_with_a_frame, expected, "case {n}");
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
