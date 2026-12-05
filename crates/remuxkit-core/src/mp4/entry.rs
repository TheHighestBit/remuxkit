use std::io::{Read, Seek, SeekFrom};

use muxkit::BlockAdditionMapping;

use super::Mp4Error;
use super::boxes::{ChildBox, FourCc, checked_children};
use super::clock::{NANOS_PER_SECOND, Packing, rescaled_to_nearest};
use super::codec_private::{
    ElementaryStream, WaveFormat, aac_config, alac_config, alac_rate_and_bits, bitmap_info_header,
    flac_private, flac_rate_and_bits, mpeg4_visual_pixel_aspect, opus_head, parse_esds, srat_rate,
    truehd_rate, vobsub_index,
};
use super::movie::{Movie, Track};
use super::payload::PayloadChange;
use super::sample_entry::{EntryFields, SampleEntry, SoundExtension, SoundFields, VisualFields};
use crate::mux::record_sample_aspect_ratio;
use crate::probe::{DoviInfo, ProjectionPose, ac3_channels};

/// The most of a track's first sample read for the facts its frame header
/// gives. An E-AC-3 access unit of eight substreams fits
const MOST_FIRST_SAMPLE_BYTES: u64 = 64 << 10;

/// The object types of an `esds` the table reads (ISO/IEC 14496-1).
/// MPEG-2 video and MPEG-2 AAC take a range each, by their profiles
mod object_type {
    pub(super) const MPEG4_VISUAL: u8 = 0x20;
    pub(super) const MPEG4_AUDIO: u8 = 0x40;
    pub(super) const MPEG2_VIDEO_FIRST: u8 = 0x60;
    pub(super) const MPEG2_VIDEO_LAST: u8 = 0x65;
    pub(super) const MPEG2_AAC_FIRST: u8 = 0x66;
    pub(super) const MPEG2_AAC_LAST: u8 = 0x68;
    pub(super) const MPEG2_AUDIO: u8 = 0x69;
    pub(super) const MPEG1_VIDEO: u8 = 0x6A;
    pub(super) const MPEG1_AUDIO: u8 = 0x6B;
    pub(super) const JPEG: u8 = 0x6C;
    pub(super) const DTS: u8 = 0xA9;
    pub(super) const VOBSUB: u8 = 0xE0;
}

/// A `colr` value that leaves a colour field unspecified. mkvmerge leaves
/// such a field out (`r_qtmp4.cpp:2981-2991`)
const UNSPECIFIED_COLOUR: u16 = 2;

/// The WAVEFORMATEX format tags of A-law, of mu-law and of AMR
/// narrowband, as ffmpeg writes them (`riff.c`, `ff_codec_wav_tags`)
const A_LAW_TAG: u16 = 0x0006;
const MU_LAW_TAG: u16 = 0x0007;
const AMR_NARROWBAND_TAG: u16 = 0x0038;

/// The rate of AMR narrowband, in Hz. Its sound is one channel
const AMR_NARROWBAND_RATE: f64 = 8000.0;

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
    /// The entry's configuration as Matroska holds it. Of video it is the
    /// `hvcC`, `avcC` or `av1C`, MPEG-4's DecoderSpecificInfo, ProRes's
    /// type, a QuickTime sample description or a BITMAPINFOHEADER. Of sound
    /// it is AAC's AudioSpecificConfig, an OpusHead, FLAC's metadata
    /// blocks, the ALACSpecificConfig or a WAVEFORMATEX. Of subtitles it is
    /// a VobSub idx header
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
    /// From `tkhd` (`display_size`), else from the pixel aspect ratio
    /// `pasp` states, else from the one of the video object layer of
    /// MPEG-4 part 2 or of an H.264 SPS (`pixel_aspect_size`)
    pub(crate) display_size: Option<(u32, u32)>,
    /// The duration of the most common `stts` delta, in nanoseconds. The
    /// IVF writer and the feed take it as the frame rate
    pub(crate) frame_duration: Option<u64>,
    /// The FieldOrder of an MJPEG picture of two fields
    /// (`mjpeg_field_order`). `None` for any other picture
    pub(crate) field_order: Option<u8>,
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
    /// The format tag of an `A_MS/ACM` sound. Its WAVEFORMATEX is the
    /// CodecPrivate, which the sound's facts fill
    wave_format_tag: Option<u16>,
}

impl Codec {
    fn new(codec_id: &'static str, codec_private: Option<Vec<u8>>) -> Codec {
        Codec {
            codec_id,
            codec_private,
            payload: PayloadChange::Same,
            pcm: None,
            wave_format_tag: None,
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
                let codec = video_codec(entry, visual)?;
                let timescale = track.media.timescale;
                let frame_duration = (track.tables.most_common_duration())
                    .map(|delta| rescaled_to_nearest(delta.into(), NANOS_PER_SECOND, timescale));
                let facts = VideoFacts {
                    width: visual.width,
                    height: visual.height,
                    colour: colr_colour(entry),
                    pose: projection_pose(&track.header.matrix, &movie.matrix),
                    display_size: display_size(track)
                        .or_else(|| pixel_aspect_size(&codec, entry, visual)),
                    frame_duration: frame_duration.map(|nanos| nanos as u64),
                    field_order: mjpeg_field_order(&codec, entry),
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
                let mut codec = audio_codec(entry, sound, first.as_deref())?;
                let facts = audio_facts(track, sound, &codec, first.as_deref());
                if let Some(tag) = codec.wave_format_tag {
                    codec.codec_private = Some(wave_format(tag, track, sound, &facts));
                }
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

/// The CodecID and CodecPrivate of a visual sample entry whose fields are
/// `visual`
fn video_codec(entry: &SampleEntry, visual: &VisualFields) -> Result<Codec, EntryRefusal> {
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
                object_type::MPEG4_VISUAL => {
                    let info = stream.specific_info.ok_or(EntryRefusal::NoSpecificInfo)?;
                    Codec::new("V_MPEG4/ISO/ASP", Some(info.to_vec()))
                }
                object_type::MPEG2_VIDEO_FIRST..=object_type::MPEG2_VIDEO_LAST => {
                    Codec::new("V_MPEG2", stream.specific_info.map(<[u8]>::to_vec))
                }
                object_type::MPEG1_VIDEO => {
                    Codec::new("V_MPEG1", stream.specific_info.map(<[u8]>::to_vec))
                }
                // ffmpeg writes MJPEG into an `.mp4` so
                object_type::JPEG => Codec::new("V_MJPEG", None),
                _ => return Err(unknown_object_type(entry, stream)),
            }
        }
        b"jpeg" => Codec::new("V_MJPEG", None),
        b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => Codec {
            payload: PayloadChange::IcpfHeaderDropped,
            ..Codec::new("V_PRORES", Some(entry.fourcc.0.to_vec()))
        },
        // a reader of `V_QUICKTIME` takes the codec from the description's
        // type
        b"AVdn" | b"AVdh" => Codec::new("V_QUICKTIME", Some(entry.whole_box())),
        // ffmpeg keeps QuickTime's `h263`. It matches a Video for Windows
        // type in any case (`riff.c`). It writes `H263` of 3GPP's `s263`
        b"s263" | b"h263" => {
            let compression = if &entry.fourcc.0 == b"h263" {
                *b"h263"
            } else {
                *b"H263"
            };
            let header = bitmap_info_header(visual.width, visual.height, visual.depth, compression);
            Codec::new("V_MS/VFW/FOURCC", Some(header))
        }
        // mkvmerge writes Sorenson Video 1 so (`r_qtmp4.cpp:1873-1878`)
        _ if matches!(&lowercase(entry.fourcc), b"svq1" | b"svqi") => {
            let header = bitmap_info_header(visual.width, visual.height, visual.depth, *b"SVQ1");
            Codec::new("V_MS/VFW/FOURCC", Some(header))
        }
        _ if named_by_mkvmerge(entry) => {
            return Err(EntryRefusal::UnknownEntry(entry.fourcc));
        }
        // mkvmerge writes any other entry so, as a QuickTime description.
        // The whole picture is written where the entry's `clap` crops it
        _ => Codec::new("V_QUICKTIME", Some(entry.whole_box())),
    };

    Ok(codec)
}

/// The object types of an `esds` that decide the codec mkvmerge writes a
/// visual entry under, ahead of the entry's type (`codec.cpp:341-359`)
const OBJECT_TYPES_MKVMERGE_NAMES: &[u8] = &[
    object_type::MPEG4_VISUAL,
    object_type::MPEG4_AUDIO,
    0x60,
    0x61,
    0x62,
    0x63,
    0x64,
    0x65,
    0x66,
    0x67,
    0x68,
    0x69,
    object_type::MPEG1_VIDEO,
    object_type::MPEG1_AUDIO,
    object_type::DTS,
    0xDD,
    object_type::VOBSUB,
];

/// Whether mkvmerge writes the visual entry `entry` under a CodecID of a
/// codec it names, where the reader has no row for the entry. Its codec is
/// named by the object type of its `esds`, or by its type in any case
/// (`codec.cpp:136-154`). Such an entry is refused. mkvmerge writes the
/// rest as `V_QUICKTIME`
fn named_by_mkvmerge(entry: &SampleEntry) -> bool {
    let of_esds = elementary_stream(entry)
        .is_ok_and(|stream| OBJECT_TYPES_MKVMERGE_NAMES.contains(&stream.object_type));
    let named = match &lowercase(entry.fourcc) {
        // MPEG-1 and MPEG-2, MPEG-4 part 2, AVC, HEVC, AV1 and ProRes
        b"mpeg" | b"mpg1" | b"mpg2" | b"mpgv" | b"mp1v" | b"mp2v" | b"h262" => true,
        [b'm', b'1' | b'2', b'v', _] => true,
        b"3iv2" | b"xvid" | b"xvix" | b"divx" | b"dx50" | b"fmp4" | b"mp4v" => true,
        [b'a', b'v', b'c', _] | b"h264" | b"x264" => true,
        b"hevc" | b"hvc1" | b"hev1" | b"h265" | b"x265" | b"dvh1" | b"dvhe" => true,
        b"av01" | b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" => true,
        // VP8 and VP9
        [b'v', b'p', b'8' | b'9', digit] => digit.is_ascii_digit(),
        b"vp09" => true,
        _ => false,
    };

    of_esds || named
}

/// The four letters of `fourcc`, each in lower case
fn lowercase(fourcc: FourCc) -> [u8; 4] {
    fourcc.0.map(|letter| letter.to_ascii_lowercase())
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
        b"samr" => Codec {
            wave_format_tag: Some(AMR_NARROWBAND_TAG),
            ..Codec::new("A_MS/ACM", None)
        },
        b"alaw" | b"ulaw" => {
            let tag = if &entry.fourcc.0 == b"alaw" {
                A_LAW_TAG
            } else {
                MU_LAW_TAG
            };
            Codec {
                pcm: Some(PcmLayout::companded(sound)),
                wave_format_tag: Some(tag),
                ..Codec::new("A_MS/ACM", None)
            }
        }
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
        b"text" => Ok(Codec {
            payload: PayloadChange::QuickTimeText,
            ..Codec::new("S_TEXT/UTF8", None)
        }),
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
    /// Big-endian samples are swapped to little-endian. Matroska has no
    /// big-endian float. mkvmerge swaps big-endian integers too, and players
    /// read little-endian PCM more widely. Matroska's 8-bit PCM is
    /// unsigned, so signed 8-bit samples have their sign bit flipped
    fn of(format: PcmFormat, sound: &SoundFields) -> Result<PcmLayout, EntryRefusal> {
        use ByteOrder::*;
        use PcmSamples::*;

        let PcmFormat {
            samples,
            order,
            bits,
        } = format;
        let codec_id = match samples {
            Float if !matches!(bits, 32 | 64) => {
                return Err(EntryRefusal::UnmappedFloat { bits });
            }
            Float => "A_PCM/FLOAT/IEEE",
            // Matroska's 8-bit PCM is unsigned and its wider PCM signed
            Signed if bits < 8 => return Err(EntryRefusal::UnmappedPcm { bits }),
            Unsigned if bits > 8 => return Err(EntryRefusal::UnmappedPcm { bits }),
            Signed | Unsigned => "A_PCM/INT/LIT",
        };
        let payload = match (samples, order) {
            (Signed, _) if bits == 8 => PayloadChange::SignFlipped,
            (Float | Signed, Big) => PayloadChange::ByteSwapped {
                width: bits as usize / 8,
            },
            _ => PayloadChange::Same,
        };

        Ok(PcmLayout {
            codec_id,
            bits,
            payload,
            frame_bytes: frame_bytes(sound, bits),
        })
    }

    /// The layout of A-law or mu-law under a sound entry of `sound`. A
    /// sample of each channel takes a byte. ffmpeg writes 16 into the
    /// entry's sample size [measured]
    fn companded(sound: &SoundFields) -> PcmLayout {
        PcmLayout {
            codec_id: "A_MS/ACM",
            bits: COMPANDED_BITS,
            payload: PayloadChange::Same,
            frame_bytes: frame_bytes(sound, COMPANDED_BITS),
        }
    }
}

/// The bits of a sample of A-law or of mu-law
const COMPANDED_BITS: u32 = 8;

/// The bytes of one sample of every channel of a PCM sound entry of
/// `sound`, whose samples take `bits`. A QuickTime entry of version 1
/// states them
fn frame_bytes(sound: &SoundFields, bits: u32) -> u32 {
    match sound.extension {
        SoundExtension::QuickTimeV1 {
            bytes_per_frame,
            samples_per_packet,
            ..
        } if bytes_per_frame != 0 && samples_per_packet != 0 => {
            bytes_per_frame / samples_per_packet
        }
        SoundExtension::QuickTimeV2 { channels, .. } => whole_bytes(channels, bits),
        _ => whole_bytes(sound.channels.into(), bits),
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
    // a 3GPP file leaves the template's values in an AMR entry's channel
    // count and rate. ffmpeg reads AMR narrowband as mono at 8 kHz
    // whatever they say (`mov.c:2998-3003`)
    let (rate, channels) = match &entry.fourcc.0 {
        b"samr" => (AMR_NARROWBAND_RATE, 1),
        _ => (rate, channels),
    };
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

/// The WAVEFORMATEX of the sound of `track` of format `tag`, as ffmpeg
/// writes it (`riffenc.c`, `ff_put_wav_header`). `sound` holds the entry's
/// fields, and `audio` the sound's facts. A-law and mu-law take 8 bits a
/// sample. Their bytes a second are their samples'. Any other sound takes
/// the entry's sample size, or 16 where the entry says 0. Its bytes a
/// second are an eighth of `bits_a_second_of` the track, rounded down.
/// ffmpeg's read of a flat file counts them so (`mov.c`, `mov_build_index`)
fn wave_format(tag: u16, track: &Track, sound: &SoundFields, audio: &AudioFacts) -> Vec<u8> {
    let channels = audio.channels.min(u16::MAX.into()) as u16;
    let rate = audio.sampling_frequency as u32;
    let (bits, bytes_a_second) = match tag {
        A_LAW_TAG | MU_LAW_TAG => {
            let bytes = u64::from(rate) * u64::from(channels);
            (COMPANDED_BITS as u16, bytes)
        }
        _ => {
            let bits = if sound.sample_size == 0 {
                16
            } else {
                sound.sample_size
            };
            (bits, bits_a_second_of(track) / 8)
        }
    };
    let format = WaveFormat {
        tag,
        channels,
        rate,
        bytes_a_second: bytes_a_second.min(u32::MAX.into()) as u32,
        bits,
    };

    format.wave_format_ex()
}

/// The bits a second of `track`: its samples' bits over their length,
/// rounded down. 0 for a track of no length
fn bits_a_second_of(track: &Track) -> u64 {
    let (bytes, duration) =
        (track.tables.samples()).fold((0u128, 0u128), |(bytes, duration), sample| {
            (
                bytes + u128::from(sample.size),
                duration + u128::from(sample.duration),
            )
        });
    let bits = bytes * 8 * u128::from(track.media.timescale);

    match duration {
        0 => 0,
        duration => (bits / duration).min(u64::MAX.into()) as u64,
    }
}

/// The pixel aspect ratio a picture's CodecPrivate states, as mkvmerge
/// takes it. It is the ratio of the video object layer of MPEG-4 part 2
/// (`p_mpeg4_p2.cpp`), and of an SPS of an H.264 record (`p_avc.cpp`).
/// mkvmerge reads no ratio of an HEVC record, as its read of an SPS there
/// finds no VPS. `None` for another codec, and without a ratio
fn stream_pixel_aspect(codec: &Codec) -> Option<(u32, u32)> {
    let info = codec.codec_private.as_deref()?;

    match codec.codec_id {
        "V_MPEG4/ISO/ASP" => {
            mpeg4_visual_pixel_aspect(info).map(|(across, down)| (across.into(), down.into()))
        }
        "V_MPEG4/ISO/AVC" => record_sample_aspect_ratio(info),
        _ => None,
    }
}

/// The pixel aspect ratio the `pasp` of the sample entry `entry` states:
/// its hSpacing over its vSpacing (ISO/IEC 14496-12, 12.1.4). One of equal
/// spacings states square pixels. mkvmerge reads no `pasp`. `None` without
/// a `pasp`, and for one with a 0 in it, which states no shape
fn pasp_pixel_aspect(entry: &SampleEntry) -> Option<(u32, u32)> {
    let pasp = entry.child(b"pasp")?;
    let across = u32::from_be_bytes(*pasp.first_chunk()?);
    let down = u32::from_be_bytes(*pasp.get(4..)?.first_chunk()?);

    (across != 0 && down != 0).then_some((across, down))
}

/// The display size of a picture of `visual` from the pixel aspect ratio
/// the `pasp` of its sample entry `entry` states (`pasp_pixel_aspect`), a
/// square one too. A `pasp` overrides the ratio the codec's own structures
/// state (ISO/IEC 14496-12, 12.1.4). Without one, the ratio is the one the
/// picture's CodecPrivate states (`stream_pixel_aspect`). A ratio wider
/// than square widens the picture, and a narrower one heightens it, each to
/// the nearest pixel. `None` without a ratio, for a size that is the
/// picture's own, and for a size past 32 bits
fn pixel_aspect_size(
    codec: &Codec,
    entry: &SampleEntry,
    visual: &VisualFields,
) -> Option<(u32, u32)> {
    let ratio = pasp_pixel_aspect(entry).or_else(|| stream_pixel_aspect(codec));
    let (aspect_width, aspect_height) = ratio?;
    let (width, height) = (u64::from(visual.width), u64::from(visual.height));
    let (aspect_width, aspect_height) = (u64::from(aspect_width), u64::from(aspect_height));
    let nearest = |numerator: u64, denominator: u64| {
        u32::try_from((2 * numerator + denominator) / (2 * denominator)).ok()
    };
    let size = match aspect_width.cmp(&aspect_height) {
        std::cmp::Ordering::Greater => {
            (nearest(width * aspect_width, aspect_height)?, height as u32)
        }
        _ => (width as u32, nearest(height * aspect_height, aspect_width)?),
    };

    (size != (width as u32, height as u32) && size.0 != 0 && size.1 != 0).then_some(size)
}

/// The FieldOrder of an MJPEG picture of two fields: the field detail of
/// the `fiel` of its sample entry `entry`. An MJPEG stream does not state
/// the order of its fields. QuickTime's details 1, 6, 9 and 14 are
/// Matroska's FieldOrder values of the same orders (RFC 9559,
/// 5.1.4.1.28.2). ffmpeg reads those four (`mov.c`, `mov_read_fiel`).
/// `None` for another codec, for a picture of one field, and for any other
/// detail
fn mjpeg_field_order(codec: &Codec, entry: &SampleEntry) -> Option<u8> {
    let [count, detail, ..] = *entry.child(b"fiel")? else {
        return None;
    };
    let ordered = codec.codec_id == "V_MJPEG" && count == 2 && matches!(detail, 1 | 6 | 9 | 14);

    ordered.then_some(detail)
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
