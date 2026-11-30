use std::io::{Read, Seek, SeekFrom};

use muxkit::BlockAdditionMapping;

use super::Mp4Error;
use super::boxes::{ChildBox, FourCc, checked_children};
use super::clock::{NANOS_PER_SECOND, Packing, rescaled_to_nearest};
use super::codec_private::{
    ElementaryStream, aac_config, alac_config, alac_rate_and_bits, flac_private,
    flac_rate_and_bits, opus_head, parse_esds, srat_rate, truehd_rate, vobsub_index,
};
use super::movie::{Movie, Track};
use super::payload::PayloadChange;
use super::sample_entry::{EntryFields, SampleEntry, SoundExtension, SoundFields};
use crate::probe::{DoviInfo, ProjectionPose, ac3_channels};

/// The most of a track's first sample read for the facts its frame header
/// gives. An E-AC-3 access unit of eight substreams fits
const MOST_FIRST_SAMPLE_BYTES: u64 = 64 << 10;

/// The object types of an `esds` the table reads (ISO/IEC 14496-1).
/// MPEG-2 video and MPEG-2 AAC take a range each, by their profiles
mod object_type {
    pub(super) const MPEG4_AUDIO: u8 = 0x40;
    pub(super) const MPEG2_VIDEO_FIRST: u8 = 0x60;
    pub(super) const MPEG2_VIDEO_LAST: u8 = 0x65;
    pub(super) const MPEG2_AAC_FIRST: u8 = 0x66;
    pub(super) const MPEG2_AAC_LAST: u8 = 0x68;
    pub(super) const MPEG2_AUDIO: u8 = 0x69;
    pub(super) const MPEG1_AUDIO: u8 = 0x6B;
    pub(super) const DTS: u8 = 0xA9;
    pub(super) const VOBSUB: u8 = 0xE0;
}

/// A `colr` value that leaves a colour field unspecified. mkvmerge leaves
/// such a field out (`r_qtmp4.cpp:2981-2991`)
const UNSPECIFIED_COLOUR: u16 = 2;

/// The Matroska TrackType of each kind of track
const VIDEO_TRACK_TYPE: u64 = 1;
const AUDIO_TRACK_TYPE: u64 = 2;
const SUBTITLE_TRACK_TYPE: u64 = 0x11;

/// An MP4 track as the Matroska track entry the consumers take
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MatroskaEntry {
    /// The `tkhd` track_ID, the track's key
    pub(crate) track_id: u32,
    /// The Matroska CodecID of the sample entry's type
    pub(crate) codec_id: &'static str,
    /// The entry's configuration as Matroska holds it: the `hvcC`, `avcC`
    /// or `av1C` of video, AAC's AudioSpecificConfig, an OpusHead, FLAC's
    /// metadata blocks, the ALACSpecificConfig, or a VobSub idx header
    pub(crate) codec_private: Option<Vec<u8>>,
    pub(crate) media: MediaFacts,
    /// The ISO 639-2 code `mdhd` packs. `None` for a Macintosh language
    /// code, which `mdhd` holds below 0x400
    pub(crate) language: Option<String>,
    pub(crate) dolby_vision: Option<DolbyVisionRecord>,
    /// The body of `hvcE`: the enhancement layer's HEVC configuration
    /// record
    pub(crate) enhancement_layer: Option<Vec<u8>>,
    /// How each sample's bytes become a frame
    pub(crate) payload: PayloadChange,
    /// How the samples become blocks
    pub(crate) packing: Packing,
}

/// What a track's entry says of its kind of media
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MediaFacts {
    Video(VideoFacts),
    Audio(AudioFacts),
    Subtitles,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VideoFacts {
    /// In pixels, from the sample entry
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// From `colr`
    pub(crate) colour: Option<Colour>,
    pub(crate) pose: Option<ProjectionPose>,
    /// From `tkhd` (`display_size`)
    pub(crate) display_size: Option<(u32, u32)>,
    /// The duration of the most common `stts` delta, in nanoseconds. The
    /// IVF writer and the feed take it as the frame rate
    pub(crate) frame_duration: Option<u64>,
}

/// The values of a `colr` of type `nclx` or `nclc`, as ITU-T H.273 numbers
/// them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Colour {
    pub(crate) primaries: u16,
    pub(crate) transfer: u16,
    pub(crate) matrix: u16,
    /// From `nclx`. QuickTime's `nclc` does not say
    pub(crate) full_range: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AudioFacts {
    /// From the codec's own configuration where it states the rate. The
    /// entry's field holds no rate above 65,535 Hz
    pub(crate) sampling_frequency: f64,
    /// AC-3's and E-AC-3's come from the first frame. An entry may say 2
    /// where the stream holds 5.1
    pub(crate) channels: u32,
    /// For PCM, FLAC and ALAC. `None` for a lossy codec. `None` for TrueHD
    /// too: ffmpeg writes a sample size of 16 into every TrueHD entry
    pub(crate) bit_depth: Option<u32>,
    /// The rate AAC's decoder puts out, where its config states SBR
    pub(crate) output_sampling_frequency: Option<f64>,
}

/// A track's Dolby Vision configuration record
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DolbyVisionRecord {
    /// `dvcC`, `dvvC` or `dvwC`
    pub(crate) kind: FourCc,
    pub(crate) body: Vec<u8>,
    pub(crate) record: DoviInfo,
}

impl DolbyVisionRecord {
    /// The block addition mapping mkvmerge writes the record in. `None`
    /// for a `dvwC`, which mkvmerge does not copy (`r_qtmp4.cpp:3404`)
    pub(crate) fn mapping(&self) -> Option<BlockAdditionMapping> {
        (&self.kind.0 != b"dvwC").then(|| BlockAdditionMapping {
            id_value: None,
            name: None,
            id_type: u32::from_be_bytes(self.kind.0).into(),
            extra_data: self.body.clone(),
        })
    }
}

/// Why a track has no Matroska entry
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EntryRefusal {
    #[error("the track's sample entry is {0}, which remuxkit does not read")]
    UnknownEntry(FourCc),
    #[error(
        "the track's {entry} entry holds object type {object_type:#04x}, which remuxkit does not read"
    )]
    UnknownObjectType { entry: FourCc, object_type: u8 },
    /// mkvmerge does not read a QuickTime `text` entry as subtitles
    #[error("the track is QuickTime text")]
    QuickTimeText,
    #[error("the track is WebVTT")]
    WebVtt,
    #[error("the track is TTML")]
    Ttml,
    #[error("the track's {entry} entry has no {config} box")]
    MissingBox { entry: FourCc, config: FourCc },
    #[error("the track's {0} box is cut short")]
    ShortBox(FourCc),
    #[error("the track's esds names no decoder-specific info")]
    NoSpecificInfo,
    /// Matroska's 8-bit PCM is unsigned, and its wider PCM signed
    #[error("the track holds {bits}-bit PCM of a sign Matroska has no ID for")]
    UnmappedPcm { bits: u32 },
    #[error("the track holds {bits}-bit floating-point PCM")]
    UnmappedFloat { bits: u32 },
    #[error("the track's first frame has no {0} header")]
    NoFrameHeader(&'static str),
    /// QuickTime's sound entry of version 1 can count compressed audio in
    /// samples of one byte. mkvmerge reads such a track by chunks
    /// (`r_qtmp4.cpp:2823-2854`)
    #[error("the track's samples are of one byte each, which remuxkit does not read as frames")]
    OneByteSamples,
}

/// Why a track's Matroska entry was not made
#[derive(Debug, thiserror::Error)]
pub(crate) enum EntryError {
    #[error(transparent)]
    Read(#[from] Mp4Error),
    #[error(transparent)]
    Refused(#[from] EntryRefusal),
}

/// The codec half of an entry: what the sample entry's type and boxes say
struct Codec {
    codec_id: &'static str,
    codec_private: Option<Vec<u8>>,
    payload: PayloadChange,
    pcm: Option<PcmLayout>,
}

impl Codec {
    fn new(codec_id: &'static str, codec_private: Option<Vec<u8>>) -> Codec {
        Codec {
            codec_id,
            codec_private,
            payload: PayloadChange::Same,
            pcm: None,
        }
    }
}

impl MatroskaEntry {
    /// The entry of `track`, a track of `movie`, a file `input` reads. The
    /// channels of AC-3 and E-AC-3 and the layer of MPEG audio come from
    /// the track's first sample, which is read from `input`. A sample entry
    /// that has no row in the table is refused by name
    pub(crate) fn read<R: Read + Seek>(
        movie: &Movie,
        track: &Track,
        input: &mut R,
    ) -> Result<MatroskaEntry, EntryError> {
        let entry = &track.entry;
        let (codec, media) = match &entry.fields {
            EntryFields::Visual(visual) => {
                let codec = video_codec(entry)?;
                let timescale = track.media.timescale;
                let frame_duration = (track.tables.most_common_duration())
                    .map(|delta| rescaled_to_nearest(delta.into(), NANOS_PER_SECOND, timescale));
                let facts = VideoFacts {
                    width: visual.width,
                    height: visual.height,
                    colour: colr_colour(entry),
                    pose: projection_pose(&track.header.matrix, &movie.matrix),
                    display_size: display_size(track),
                    frame_duration: frame_duration.map(|nanos| nanos as u64),
                };
                (codec, MediaFacts::Video(facts))
            }
            EntryFields::Sound(sound) => {
                let has_frame_facts =
                    matches!(&entry.fourcc.0, b"mp4a" | b".mp3" | b"ac-3" | b"ec-3");
                let first = if has_frame_facts {
                    first_sample(track, movie.file_length, input)?
                } else {
                    None
                };
                let codec = audio_codec(entry, sound, first.as_deref())?;
                let facts = audio_facts(track, sound, &codec, first.as_deref());
                (codec, MediaFacts::Audio(facts))
            }
            EntryFields::Other(_) => (subtitle_codec(track)?, MediaFacts::Subtitles),
        };

        let packing = match (codec.pcm, track.tables.constant_size()) {
            (Some(pcm), Some(size)) => Packing::Chunks {
                sample_bytes: if size == 1 { pcm.frame_bytes } else { size },
            },
            (Some(pcm), None) if track.tables.has_fragments() => Packing::SizedChunks {
                frame_bytes: pcm.frame_bytes,
            },
            (None, Some(1)) => return Err(EntryRefusal::OneByteSamples.into()),
            _ => Packing::Samples,
        };
        let dolby_vision = [b"dvcC", b"dvvC", b"dvwC"].into_iter().find_map(|kind| {
            let body = entry.child(kind)?;
            Some(DolbyVisionRecord {
                kind: FourCc(*kind),
                body: body.to_vec(),
                record: parse_dolby_vision(body)?,
            })
        });

        Ok(MatroskaEntry {
            track_id: track.header.track_id,
            codec_id: codec.codec_id,
            codec_private: codec.codec_private,
            media,
            language: language(track.media.language),
            dolby_vision,
            enhancement_layer: entry.child(b"hvcE").map(<[u8]>::to_vec),
            payload: codec.payload,
            packing,
        })
    }

    /// The Matroska TrackType: 1 for video, 2 for audio, 0x11 for subtitles
    pub(crate) fn track_type(&self) -> u64 {
        match self.media {
            MediaFacts::Video(_) => VIDEO_TRACK_TYPE,
            MediaFacts::Audio(_) => AUDIO_TRACK_TYPE,
            MediaFacts::Subtitles => SUBTITLE_TRACK_TYPE,
        }
    }
}

/// The CodecID and CodecPrivate of a visual sample entry
fn video_codec(entry: &SampleEntry) -> Result<Codec, EntryRefusal> {
    let required = |config: &[u8; 4]| {
        let body = entry
            .child(config)
            .ok_or_else(|| missing_box(entry, config))?;
        Ok::<_, EntryRefusal>(Some(body.to_vec()))
    };

    let codec = match &entry.fourcc.0 {
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => Codec::new("V_MPEGH/ISO/HEVC", required(b"hvcC")?),
        b"avc1" | b"avc2" | b"avc3" | b"avc4" | b"dva1" | b"dvav" => {
            Codec::new("V_MPEG4/ISO/AVC", required(b"avcC")?)
        }
        b"av01" | b"dav1" => Codec::new("V_AV1", required(b"av1C")?),
        b"vp09" => Codec::new("V_VP9", None),
        b"m2v1" => Codec::new("V_MPEG2", None),
        b"mp4v" => {
            let stream = elementary_stream(entry)?;
            match stream.object_type {
                object_type::MPEG2_VIDEO_FIRST..=object_type::MPEG2_VIDEO_LAST => {
                    Codec::new("V_MPEG2", stream.specific_info.map(<[u8]>::to_vec))
                }
                _ => return Err(unknown_object_type(entry, stream)),
            }
        }
        _ => return Err(EntryRefusal::UnknownEntry(entry.fourcc)),
    };

    Ok(codec)
}

/// The CodecID and CodecPrivate of a sound sample entry. `first` is the
/// start of the track's first sample
fn audio_codec(
    entry: &SampleEntry,
    sound: &SoundFields,
    first: Option<&[u8]>,
) -> Result<Codec, EntryRefusal> {
    if let Some(format) = pcm_format(entry, sound)? {
        let layout = PcmLayout::of(format, sound)?;
        return Ok(Codec {
            payload: layout.payload,
            pcm: Some(layout),
            ..Codec::new(layout.codec_id, None)
        });
    }

    let codec = match &entry.fourcc.0 {
        b"mp4a" => {
            let stream = elementary_stream(entry)?;
            match stream.object_type {
                object_type::MPEG4_AUDIO
                | object_type::MPEG2_AAC_FIRST..=object_type::MPEG2_AAC_LAST => {
                    let config = stream.specific_info.ok_or(EntryRefusal::NoSpecificInfo)?;
                    Codec::new("A_AAC", Some(config.to_vec()))
                }
                object_type::MPEG2_AUDIO | object_type::MPEG1_AUDIO => {
                    Codec::new(mpeg_audio_layer(first)?, None)
                }
                object_type::DTS => Codec::new("A_DTS", None),
                _ => return Err(unknown_object_type(entry, stream)),
            }
        }
        b".mp3" => Codec::new(mpeg_audio_layer(first)?, None),
        b"ac-3" => Codec::new("A_AC3", None),
        b"ec-3" => Codec::new("A_EAC3", None),
        b"mlpa" => Codec::new("A_TRUEHD", None),
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" => Codec::new("A_DTS", None),
        b"Opus" => Codec::new("A_OPUS", Some(parsed_config(entry, b"dOps", opus_head)?)),
        b"fLaC" => Codec::new("A_FLAC", Some(parsed_config(entry, b"dfLa", flac_private)?)),
        b"alac" => Codec::new("A_ALAC", Some(parsed_config(entry, b"alac", alac_config)?)),
        _ => return Err(EntryRefusal::UnknownEntry(entry.fourcc)),
    };

    Ok(codec)
}

/// What `parse` makes of the entry's configuration box of `kind`. Refused
/// when the entry has no such box, or when `parse` finds it cut short
fn parsed_config(
    entry: &SampleEntry,
    kind: &[u8; 4],
    parse: fn(&[u8]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, EntryRefusal> {
    let body = configuration_box(entry, kind).ok_or_else(|| missing_box(entry, kind))?;

    parse(body).ok_or_else(|| short_box(kind))
}

fn missing_box(entry: &SampleEntry, config: &[u8; 4]) -> EntryRefusal {
    EntryRefusal::MissingBox {
        entry: entry.fourcc,
        config: FourCc(*config),
    }
}

fn short_box(config: &[u8; 4]) -> EntryRefusal {
    EntryRefusal::ShortBox(FourCc(*config))
}

/// The CodecID and CodecPrivate of an entry that is neither visual nor
/// sound
fn subtitle_codec(track: &Track) -> Result<Codec, EntryRefusal> {
    let entry = &track.entry;
    match &entry.fourcc.0 {
        b"tx3g" => Ok(Codec {
            payload: PayloadChange::TimedText,
            ..Codec::new("S_TEXT/UTF8", None)
        }),
        b"mp4s" => {
            let stream = elementary_stream(entry)?;
            if stream.object_type != object_type::VOBSUB {
                return Err(unknown_object_type(entry, stream));
            }

            let info = stream.specific_info.ok_or(EntryRefusal::NoSpecificInfo)?;
            // the track's size in whole pixels, as mkvmerge takes it
            let (width, height) = (track.header.width >> 16, track.header.height >> 16);
            Ok(Codec::new(
                "S_VOBSUB",
                Some(vobsub_index(info, width, height)),
            ))
        }
        b"text" => Err(EntryRefusal::QuickTimeText),
        b"wvtt" => Err(EntryRefusal::WebVtt),
        b"stpp" => Err(EntryRefusal::Ttml),
        _ => Err(EntryRefusal::UnknownEntry(entry.fourcc)),
    }
}

fn unknown_object_type(entry: &SampleEntry, stream: ElementaryStream) -> EntryRefusal {
    EntryRefusal::UnknownObjectType {
        entry: entry.fourcc,
        object_type: stream.object_type,
    }
}

/// The object type of the `esds` among the boxes of the sample entry
/// `entry`. `None` without one, and for one cut short
pub(crate) fn esds_object_type(entry: &SampleEntry) -> Option<u8> {
    parse_esds(entry.child(b"esds")?).map(|stream| stream.object_type)
}

/// The stream an entry's `esds` describes
fn elementary_stream(entry: &SampleEntry) -> Result<ElementaryStream<'_>, EntryRefusal> {
    let esds = configuration_box(entry, b"esds").ok_or_else(|| missing_box(entry, b"esds"))?;

    parse_esds(esds).ok_or_else(|| short_box(b"esds"))
}

/// The entry's boxes, then those of its QuickTime `wave` box, in file
/// order. A box of `wave` that does not fit ends its walk
fn configuration_boxes(entry: &SampleEntry) -> impl Iterator<Item = ChildBox<'_>> {
    let wave = entry.child(b"wave").unwrap_or_default();

    entry.children().chain(checked_children(wave))
}

/// The body of the first box of `kind` among `configuration_boxes`
fn configuration_box<'a>(entry: &'a SampleEntry, kind: &[u8; 4]) -> Option<&'a [u8]> {
    (configuration_boxes(entry))
        .find(|child| &child.kind.0 == kind)
        .map(|child| child.body)
}

/// `A_MPEG/L1`, `L2` or `L3`, by the layer of the MPEG audio frame header
/// at the start of `first`. The object type tells MPEG-1 sampling from
/// MPEG-2 sampling, not the layer: ffmpeg writes MP2 and MP3 under both
/// (`isom.c:51-54`)
fn mpeg_audio_layer(first: Option<&[u8]>) -> Result<&'static str, EntryRefusal> {
    let missing = EntryRefusal::NoFrameHeader("MPEG audio");
    let [sync, layer_byte, ..] = *first.ok_or(missing)? else {
        return Err(missing);
    };
    if sync != 0xFF || layer_byte & 0xE0 != 0xE0 {
        return Err(missing);
    }

    match layer_byte >> 1 & 3 {
        3 => Ok("A_MPEG/L1"),
        2 => Ok("A_MPEG/L2"),
        1 => Ok("A_MPEG/L3"),
        _ => Err(missing),
    }
}

/// The kind of a PCM entry's samples
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PcmSamples {
    Signed,
    Unsigned,
    Float,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteOrder {
    Big,
    Little,
}

/// What a PCM entry says of its samples
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PcmFormat {
    samples: PcmSamples,
    order: ByteOrder,
    bits: u32,
}

/// The format of a PCM entry. `None` for an entry that is no PCM. The
/// byte order comes from the entry's type, an `enda` box or `pcmC`, as
/// ffmpeg reads them (`isom.c:340-353`; `mov.c:2018-2103`)
fn pcm_format(entry: &SampleEntry, sound: &SoundFields) -> Result<Option<PcmFormat>, EntryRefusal> {
    use ByteOrder::*;
    use PcmSamples::*;

    let fields_bits = match sound.extension {
        SoundExtension::QuickTimeV2 {
            bits_per_channel, ..
        } => bits_per_channel,
        _ => u32::from(sound.sample_size),
    };
    let by_enda = match configuration_box(entry, b"enda").and_then(|body| body.first_chunk()) {
        Some(&flag) if u16::from_be_bytes(flag) != 0 => Little,
        _ => Big,
    };
    let pcmc = || {
        let body = configuration_box(entry, b"pcmC").ok_or_else(|| missing_box(entry, b"pcmC"))?;
        // the full box's version and flags, the format flags and the size
        match body.get(4..6) {
            Some(&[flags, bits]) => {
                let order = if flags & 1 != 0 { Little } else { Big };
                Ok((order, u32::from(bits)))
            }
            _ => Err(short_box(b"pcmC")),
        }
    };
    let format = |samples, order, bits| PcmFormat {
        samples,
        order,
        bits,
    };

    let format = match &entry.fourcc.0 {
        b"twos" => format(Signed, Big, fields_bits),
        b"sowt" => format(Signed, Little, fields_bits),
        b"raw " => format(Unsigned, Little, 8),
        b"in24" => format(Signed, by_enda, 24),
        b"in32" => format(Signed, by_enda, 32),
        b"fl32" => format(Float, by_enda, 32),
        b"fl64" => format(Float, by_enda, 64),
        // the format flags: 1 float, 2 big-endian, 4 signed
        b"lpcm" => match sound.extension {
            SoundExtension::QuickTimeV2 { format_flags, .. } => {
                let samples = if format_flags & 1 != 0 {
                    Float
                } else if format_flags & 4 != 0 {
                    Signed
                } else {
                    Unsigned
                };
                let order = if format_flags & 2 != 0 { Big } else { Little };
                format(samples, order, fields_bits)
            }
            _ => return Err(short_box(&entry.fourcc.0)),
        },
        b"ipcm" => {
            let (order, bits) = pcmc()?;
            format(Signed, order, bits)
        }
        b"fpcm" => {
            let (order, bits) = pcmc()?;
            format(Float, order, bits)
        }
        _ => return Ok(None),
    };

    Ok(Some(format))
}

/// How a PCM entry lays out its samples
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PcmLayout {
    codec_id: &'static str,
    bits: u32,
    payload: PayloadChange,
    /// The bytes of one sample of every channel
    frame_bytes: u32,
}

impl PcmLayout {
    /// The layout of samples of `format` under a sound entry of `sound`.
    /// Matroska has no big-endian float, so such samples are swapped.
    /// Matroska's 8-bit PCM is unsigned, so signed 8-bit samples have their
    /// sign bit flipped
    fn of(format: PcmFormat, sound: &SoundFields) -> Result<PcmLayout, EntryRefusal> {
        use ByteOrder::*;
        use PcmSamples::*;

        let PcmFormat {
            samples,
            order,
            bits,
        } = format;
        let codec_id = match (samples, order) {
            (Float, _) if !matches!(bits, 32 | 64) => {
                return Err(EntryRefusal::UnmappedFloat { bits });
            }
            (Float, _) => "A_PCM/FLOAT/IEEE",
            (Signed, _) if bits == 8 => "A_PCM/INT/LIT",
            // Matroska's 8-bit PCM is unsigned and its wider PCM signed
            (Signed, _) if bits < 8 => return Err(EntryRefusal::UnmappedPcm { bits }),
            (Unsigned, _) if bits > 8 => return Err(EntryRefusal::UnmappedPcm { bits }),
            (_, Little) => "A_PCM/INT/LIT",
            (_, Big) => "A_PCM/INT/BIG",
        };
        let payload = match (samples, order) {
            (Float, Big) => PayloadChange::ByteSwapped {
                width: bits as usize / 8,
            },
            (Signed, _) if bits == 8 => PayloadChange::SignFlipped,
            _ => PayloadChange::Same,
        };
        let frame_bytes = match sound.extension {
            SoundExtension::QuickTimeV1 {
                bytes_per_frame,
                samples_per_packet,
                ..
            } if bytes_per_frame != 0 && samples_per_packet != 0 => {
                bytes_per_frame / samples_per_packet
            }
            SoundExtension::QuickTimeV2 { channels, .. } => whole_bytes(channels, bits),
            _ => whole_bytes(sound.channels.into(), bits),
        };

        Ok(PcmLayout {
            codec_id,
            bits,
            payload,
            frame_bytes,
        })
    }
}

/// The bytes of a sample of `bits` in each of `channels`
fn whole_bytes(channels: u32, bits: u32) -> u32 {
    let bytes = u64::from(channels) * u64::from(bits) / 8;

    bytes.min(u32::MAX.into()) as u32
}

/// The rate, channels and bit depth of a sound entry. `first` is the start
/// of the track's first sample
fn audio_facts(
    track: &Track,
    sound: &SoundFields,
    codec: &Codec,
    first: Option<&[u8]>,
) -> AudioFacts {
    let entry = &track.entry;
    let (rate, channels, bits) = match sound.extension {
        SoundExtension::QuickTimeV2 {
            sample_rate,
            channels,
            bits_per_channel,
            ..
        } => (sample_rate, channels, bits_per_channel),
        _ => {
            let rate = field_rate(sound.sample_rate, track.media.timescale);
            let fields = (u32::from(sound.channels), u32::from(sound.sample_size));
            (f64::from(rate), fields.0, fields.1)
        }
    };
    let rate = stated_rate(entry, codec).map_or(rate, f64::from);
    let aac = match (codec.codec_id, codec.codec_private.as_deref()) {
        ("A_AAC", Some(config)) => aac_config(config),
        _ => None,
    };
    let channels = match codec.codec_id {
        "A_AC3" | "A_EAC3" => first.and_then(ac3_channels).unwrap_or(channels),
        // an entry may say 2 of a mono stream. mkvmerge takes the config's
        // count too (`r_qtmp4.cpp:3210-3211`)
        "A_AAC" => aac.and_then(|config| config.channels).unwrap_or(channels),
        _ => channels,
    };
    let bit_depth = match (codec.pcm, codec.codec_id) {
        (Some(pcm), _) => Some(pcm.bits),
        (None, "A_FLAC" | "A_ALAC") => stated_bit_depth(codec).or((bits != 0).then_some(bits)),
        _ => None,
    };

    AudioFacts {
        sampling_frequency: rate,
        channels,
        bit_depth,
        output_sampling_frequency: aac.and_then(|config| config.output_rate).map(f64::from),
    }
}

/// The whole part of a sound entry's 16.16 rate field, in Hz. A field
/// that reads 0 gives the track's timescale. ffmpeg writes a TrueHD
/// entry's rate as a plain number, which reads as 0 below 65,536 Hz.
/// ffmpeg halves any other rate above 65,535 Hz until it fits
/// (`movenc.c:1449-1450`). So a timescale above 65,535 Hz that is the
/// field's rate doubled gives the rate
fn field_rate(field: u32, timescale: u32) -> u32 {
    let rate = field >> 16;
    let halved = |rate: u32| {
        timescale > u16::MAX.into()
            && timescale.is_multiple_of(rate)
            && (timescale / rate).is_power_of_two()
    };

    match rate {
        0 => timescale,
        rate if halved(rate) => timescale,
        rate => rate,
    }
}

/// The rate the codec's own configuration states: AAC's
/// AudioSpecificConfig and ALAC's config, as mkvmerge takes them
/// (`r_qtmp4.cpp:3212`, `3741`), FLAC's STREAMINFO, TrueHD's `dmlp`
/// (`mov.c:8681`), or an ISO entry's `srat`
fn stated_rate(entry: &SampleEntry, codec: &Codec) -> Option<u32> {
    let private = codec.codec_private.as_deref();
    let rate = match (codec.codec_id, private) {
        ("A_AAC", Some(config)) => aac_config(config).map(|config| config.rate),
        ("A_FLAC", Some(private)) => flac_rate_and_bits(private).map(|(rate, _)| rate),
        ("A_ALAC", Some(config)) => alac_rate_and_bits(config).map(|(rate, _)| rate),
        ("A_TRUEHD", _) => configuration_box(entry, b"dmlp").and_then(truehd_rate),
        _ => None,
    };

    rate.or_else(|| configuration_box(entry, b"srat").and_then(srat_rate))
}

/// The bits of a sample that FLAC's STREAMINFO or ALAC's config states
fn stated_bit_depth(codec: &Codec) -> Option<u32> {
    let private = codec.codec_private.as_deref()?;
    let (_, bits) = match codec.codec_id {
        "A_FLAC" => flac_rate_and_bits(private)?,
        "A_ALAC" => alac_rate_and_bits(private)?,
        _ => return None,
    };

    (bits != 0).then_some(bits)
}

/// The start of `track`'s first sample, read from `input`, a file of
/// `file_length` bytes. At most `MOST_FIRST_SAMPLE_BYTES` are read, and
/// none past the file's end. `None` for a track of no samples, or one
/// whose first sample starts past the file's end
fn first_sample<R: Read + Seek>(
    track: &Track,
    file_length: u64,
    input: &mut R,
) -> Result<Option<Vec<u8>>, Mp4Error> {
    let Some(sample) = track.tables.samples().next() else {
        return Ok(None);
    };
    let left = file_length.saturating_sub(sample.offset);
    let length = u64::from(sample.size)
        .min(left)
        .min(MOST_FIRST_SAMPLE_BYTES);
    if length == 0 {
        return Ok(None);
    }

    let mut bytes = vec![0; length as usize];
    input.seek(SeekFrom::Start(sample.offset))?;
    input.read_exact(&mut bytes)?;

    Ok(Some(bytes))
}

/// The colour of the `colr` of the sample entry `entry`. `None` without a
/// `colr` of type `nclx` or `nclc`
pub(crate) fn colr_colour(entry: &SampleEntry) -> Option<Colour> {
    entry.child(b"colr").and_then(parse_colr)
}

/// `value`, a field of a `colr`, as Matroska stores it. `None` for a value
/// that leaves the field unspecified
pub(crate) fn specified_colour(value: u16) -> Option<u64> {
    (value != UNSPECIFIED_COLOUR).then_some(value.into())
}

/// The size mkvmerge shows the picture of `track` at: the `tkhd` width and
/// height, rounded to whole pixels. `None` when either is 0, when both
/// equal the sample entry's, and for a track of no visual entry
/// (`r_qtmp4.cpp:2966-2979`)
pub(crate) fn display_size(track: &Track) -> Option<(u32, u32)> {
    let EntryFields::Visual(visual) = &track.entry.fields else {
        return None;
    };
    // 16.16 fixed point, at most 65,536 once rounded
    let rounded = |fixed: u32| ((u64::from(fixed) + 0x8000) >> 16) as u32;
    let (width, height) = (rounded(track.header.width), rounded(track.header.height));
    let differs = width != u32::from(visual.width) || height != u32::from(visual.height);

    (width != 0 && height != 0 && differs).then_some((width, height))
}

/// The values of the body of a `colr`. `None` for an ICC profile, or a body
/// cut short
fn parse_colr(colr: &[u8]) -> Option<Colour> {
    let (kind, values) = colr.split_first_chunk::<4>()?;
    let value = |at: usize| Some(u16::from_be_bytes(*values.get(at..)?.first_chunk()?));
    let full_range = match kind {
        b"nclx" => Some(values.get(6)? & 0x80 != 0),
        b"nclc" => None,
        _ => return None,
    };

    Some(Colour {
        primaries: value(0)?,
        transfer: value(2)?,
        matrix: value(4)?,
        full_range,
    })
}

/// mkvmerge's projection pose for the picture of a track whose matrix is
/// `track` in a movie whose matrix is `movie`. `None` for a picture that
/// is not turned, and for a matrix mkvmerge leaves alone: one that is no
/// multiple of a turn, with or without a flip
pub(crate) fn projection_pose(track: &[i32; 9], movie: &[i32; 9]) -> Option<ProjectionPose> {
    // the first two columns are 16.16 fixed point, the third 2.30
    const SHIFTS: [u32; 3] = [16, 16, 30];
    let mut m = [[0i64; 3]; 3];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, value) in row.iter_mut().enumerate() {
            let sum: i64 = (0..3)
                .map(|k| (i64::from(track[i * 3 + k]) * i64::from(movie[k * 3 + j])) >> SHIFTS[k])
                .sum();
            // mkvmerge keeps each value in 32 bits
            *value = i64::from(sum as i32);
        }
    }

    if m[0][2] != 0 || m[1][2] != 0 || (m[0][0] == 0 && m[0][1] == 0) {
        return None;
    }

    let yaw = if m[0][0] == m[1][1] && -m[0][1] == m[1][0] {
        0.0
    } else if -m[0][0] == m[1][1] && m[0][1] == m[1][0] {
        180.0
    } else {
        return None;
    };
    let roll = (m[1][0] as f64).atan2(m[1][1] as f64).to_degrees();

    (yaw != 0.0 || roll != 0.0).then_some(ProjectionPose { yaw, roll })
}

/// The ISO 639-2 code `mdhd` packs in three 5-bit letters, each less 0x60.
/// `None` for a Macintosh language code, and for letters that are not a
/// to z
fn language(packed: u16) -> Option<String> {
    if packed < 0x400 {
        return None;
    }

    let letters: Vec<u8> = (0..3)
        .rev()
        .map(|n| (packed >> (5 * n) & 0x1F) as u8 + 0x60)
        .collect();

    (letters.iter().all(u8::is_ascii_lowercase))
        .then(|| String::from_utf8_lossy(&letters).into_owned())
}

/// The body of a `dvcC`, `dvvC` or `dvwC`: the version, then 7 bits of
/// profile, 6 of level, the RPU, EL and BL flags and 4 bits of
/// compatibility id. `None` for a body cut short
fn parse_dolby_vision(body: &[u8]) -> Option<DoviInfo> {
    let [_, _, high, low, compatibility, ..] = *body else {
        return None;
    };
    let fields = u16::from_be_bytes([high, low]);

    Some(DoviInfo {
        profile: (fields >> 9) as u8,
        level: (fields >> 3 & 0x3F) as u8,
        rpu_present: fields & 4 != 0,
        el_present: fields & 2 != 0,
        bl_present: fields & 1 != 0,
        compat_id: compatibility >> 4,
    })
}
