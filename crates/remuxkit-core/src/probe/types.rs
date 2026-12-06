use std::sync::Arc;

use serde::Deserialize;

use super::{
    CodedHeaders, FfprobeObject, IrregularTextLine, Mp4Answer, Mp4Facts, Mp4Refusal, VideoLevel,
};

/// Represents one stream element from the ffprobe output
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RawStream {
    pub index: u32,                       // 0
    pub codec_type: String,               // "video", "audio", "subtitle"
    pub codec_name: Option<String>,       // "hevc"
    pub codec_long_name: Option<String>,  // "H.265 / HEVC (High Efficiency Video Coding)"
    pub profile: Option<String>,          // "Main 10"
    pub codec_tag_string: Option<String>, // "[0][0][0][0]"
    pub codec_tag: Option<String>,        // "0x0000"
    pub id: Option<String>,               // "0x100" (MPEG-TS; absent for MKV)

    #[serde(default, deserialize_with = "de_from_str")]
    pub r_frame_rate: Option<Rational>, // "24000/1001"
    #[serde(default, deserialize_with = "de_from_str")]
    pub avg_frame_rate: Option<Rational>, // "24000/1001"
    #[serde(default, deserialize_with = "de_from_str")]
    pub time_base: Option<Rational>, // "1/1000"

    pub start_pts: Option<i64>, // 0
    #[serde(default, deserialize_with = "de_from_str")]
    pub start_time: Option<f64>, // "0.000000"
    pub duration_ts: Option<i64>, // 8971463
    #[serde(default, deserialize_with = "de_from_str")]
    pub duration: Option<f64>, // "8971.463000"
    #[serde(default, deserialize_with = "de_from_str")]
    pub bit_rate: Option<u64>, // "3947823" (absent for MKV, see "BPS" tag)
    #[serde(default, deserialize_with = "de_from_str")]
    pub max_bit_rate: Option<u64>, // "6000000"
    #[serde(default, deserialize_with = "de_from_str")]
    pub bits_per_raw_sample: Option<u64>, // "24"
    #[serde(default, deserialize_with = "de_from_str")]
    pub nb_frames: Option<u64>, // "215100" (absent for MKV, see "NUMBER_OF_FRAMES" tag)

    pub extradata_size: Option<u64>, // 131

    #[serde(default)]
    pub disposition: Disposition, // {"default": 1, "dub": 0, "forced": 0, ...}
    #[serde(default)]
    pub tags: std::collections::HashMap<String, String>, // {"language": "eng", "title": "DTS-HD MA 5.1", "BPS": "2738305", ...}

    pub width: Option<u32>,                   // 3840
    pub height: Option<u32>,                  // 2160
    pub coded_width: Option<u32>,             // 3840
    pub coded_height: Option<u32>,            // 2160
    pub closed_captions: Option<u8>,          // 0
    pub film_grain: Option<u8>,               // 0
    pub has_b_frames: Option<u32>,            // 2
    pub sample_aspect_ratio: Option<String>,  // "1:1"
    pub display_aspect_ratio: Option<String>, // "16:9"
    pub pix_fmt: Option<String>,              // "yuv420p10le"
    pub level: Option<i32>,                   // 153
    pub color_range: Option<String>,          // "tv"
    pub color_space: Option<String>,          // "bt2020nc"
    pub color_transfer: Option<String>,       // "smpte2084"
    pub color_primaries: Option<String>,      // "bt2020"
    pub chroma_location: Option<String>,      // "topleft"
    pub field_order: Option<String>,          // "progressive"
    pub refs: Option<u32>,                    // 1
    #[serde(default, deserialize_with = "de_from_str")]
    pub is_avc: Option<bool>, // "true" (H.264 only)
    #[serde(default, deserialize_with = "de_from_str")]
    pub nal_length_size: Option<u64>, // "4" (H.264 only)

    pub sample_fmt: Option<String>, // "s32p"
    #[serde(default, deserialize_with = "de_from_str")]
    pub sample_rate: Option<u64>, // "48000"
    pub channels: Option<u32>,      // 6
    pub channel_layout: Option<String>, // "5.1(side)"
    pub bits_per_sample: Option<u32>, // 0
    pub initial_padding: Option<u32>, // 0

    #[serde(default)]
    pub side_data_list: Vec<SideData>, // [{"side_data_type": "DOVI configuration record", "dv_profile": 8, ...}]
}

/// Disposition information for this particular stream
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct Disposition {
    pub default: u8,
    pub dub: u8,
    pub original: u8,
    pub comment: u8,
    pub lyrics: u8,
    pub karaoke: u8,
    pub forced: u8,
    pub hearing_impaired: u8,
    pub visual_impaired: u8,
    pub clean_effects: u8,
    pub attached_pic: u8,
    pub timed_thumbnails: u8,
    pub non_diegetic: u8,
    pub captions: u8,
    pub descriptions: u8,
    pub metadata: u8,
    pub dependent: u8,
    pub still_image: u8,
    pub multilayer: u8,
}

/// Side data for this stream, dispatched on `side_data_type` explicitly.
#[derive(Debug, Clone)]
pub enum SideData {
    Dovi(RawDoviConfig),
    MasteringDisplay(Box<RawMasteringDisplay>),
    ContentLight(RawContentLight),
    FrameCropping(RawFrameCropping),
    DisplayMatrix(RawDisplayMatrix),
    Malformed(String),
    Unknown(serde_json::Value),
}

const DOVI_TAG: &str = "DOVI configuration record";
const MASTERING_TAG: &str = "Mastering display metadata";
const CONTENT_LIGHT_TAG: &str = "Content light level metadata";
const FRAME_CROPPING_TAG: &str = "Frame Cropping";
const DISPLAY_MATRIX_TAG: &str = "Display Matrix";

impl<'de> serde::Deserialize<'de> for SideData {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        fn dispatch<T: serde::de::DeserializeOwned>(
            v: serde_json::Value,
            tag: &str,
            wrap: fn(T) -> SideData,
        ) -> SideData {
            serde_json::from_value(v)
                .map(wrap)
                .unwrap_or_else(|_| SideData::Malformed(tag.to_owned()))
        }

        let v = serde_json::Value::deserialize(d)?;
        let tag = v
            .get("side_data_type")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);

        Ok(match tag.as_deref() {
            Some(DOVI_TAG) => dispatch(v, DOVI_TAG, SideData::Dovi),
            Some(MASTERING_TAG) => dispatch(v, MASTERING_TAG, |m| {
                SideData::MasteringDisplay(Box::new(m))
            }),
            Some(CONTENT_LIGHT_TAG) => dispatch(v, CONTENT_LIGHT_TAG, SideData::ContentLight),
            Some(FRAME_CROPPING_TAG) => dispatch(v, FRAME_CROPPING_TAG, SideData::FrameCropping),
            Some(DISPLAY_MATRIX_TAG) => dispatch(v, DISPLAY_MATRIX_TAG, SideData::DisplayMatrix),
            _ => SideData::Unknown(v),
        })
    }
}

/// DV configuration for this VideoTrack
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RawDoviConfig {
    pub dv_profile: u8,
    pub dv_level: u8,
    pub rpu_present_flag: u8,
    pub el_present_flag: u8,
    pub bl_present_flag: u8,
    pub dv_bl_signal_compatibility_id: u8,
}

/// Mastering display color volume (SMPTE 2086) side data record
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RawMasteringDisplay {
    #[serde(default, deserialize_with = "de_from_str")]
    pub red_x: Option<Rational>, // "11408507/16777216"
    #[serde(default, deserialize_with = "de_from_str")]
    pub red_y: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub green_x: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub green_y: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub blue_x: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub blue_y: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub white_point_x: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub white_point_y: Option<Rational>,
    #[serde(default, deserialize_with = "de_from_str")]
    pub min_luminance: Option<Rational>, // "5368709/1073741824" (nits)
    #[serde(default, deserialize_with = "de_from_str")]
    pub max_luminance: Option<Rational>, // "4000/1" (nits)
}

/// Content light level (CTA-861.3) side data record
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RawContentLight {
    pub max_content: Option<u32>, // 1114 (MaxCLL, nits)
    pub max_average: Option<u32>, // 109 (MaxFALL, nits)
}

/// The crop a container declares, as a side data record
#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(default)]
pub struct RawFrameCropping {
    pub crop_top: u32,    // 0
    pub crop_bottom: u32, // 8
    pub crop_left: u32,   // 0
    pub crop_right: u32,  // 0
}

/// The matrix a container turns or flips a picture by, as a side data
/// record
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct RawDisplayMatrix {
    /// Three lines of three numbers, each line after an index and a colon
    pub displaymatrix: Option<String>,
    pub rotation: Option<f64>, // 90
}

/// One frame element from `-show_frames` output
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RawFrame {
    /// Where the packet the frame was decoded from starts in the file
    #[serde(default, deserialize_with = "de_from_str")]
    pub pkt_pos: Option<u64>, // "20000"
    pub pict_type: Option<String>,    // "I"
    pub interlaced_frame: Option<u8>, // 0
    pub top_field_first: Option<u8>,  // 0

    pub color_range: Option<String>,     // "tv"
    pub color_space: Option<String>,     // "bt2020nc"
    pub color_primaries: Option<String>, // "bt2020"
    pub color_transfer: Option<String>,  // "smpte2084"
    pub chroma_location: Option<String>, // "topleft"

    #[serde(default)]
    pub side_data_list: Vec<RawFrameSideData>,

    /// The whole frame as ffprobe printed it, set beside the fields read
    /// from it
    #[serde(skip)]
    pub object: Option<FfprobeObject>,
}

/// Side data attached to a decoded frame.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RawFrameSideData {
    pub side_data_type: Option<String>, // "Dolby Vision RPU Data"

    pub max_content: Option<u32>, // 1114 (MaxCLL, nits)
    pub max_average: Option<u32>, // 109 (MaxFALL, nits)
    /// The ST 2094-40 application version, when the side data is HDR10+
    #[serde(rename = "application version")]
    pub application_version: Option<u8>, // 1
    /// The mastering display's fields, when the side data is one
    #[serde(flatten)]
    pub mastering: RawMasteringDisplay,
}

/// Represents the format element from the ffprobe output
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RawFormat {
    pub format_name: Option<String>,      // "matroska,webm"
    pub format_long_name: Option<String>, // "Matroska / WebM"
    pub nb_streams: Option<u32>,          // 24

    #[serde(default, deserialize_with = "de_from_str")]
    pub start_time: Option<f64>, // "0.000000"
    #[serde(default, deserialize_with = "de_from_str")]
    pub duration: Option<f64>, // "11315.584000"
    #[serde(default, deserialize_with = "de_from_str")]
    pub size: Option<u64>, // "34215479539"
    #[serde(default, deserialize_with = "de_from_str")]
    pub bit_rate: Option<u64>, // "24189987"

    #[serde(default)]
    pub tags: std::collections::HashMap<String, String>, // {"title": "The Green Mile (1999)", "encoder": ...}
}

/// Everything probed from one media file
#[derive(Debug, Clone, serde::Serialize)]
pub struct MediaInfo {
    pub container: ContainerInfo,
    pub tracks: Vec<Track>,
    pub attachments: Vec<Attachment>,
}

/// Typed container-level info
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ContainerInfo {
    pub format: Option<String>, // demuxer family as ffprobe names it, e.g. "matroska,webm"
    /// ffprobe's long name of the format: "RealMedia"
    #[serde(skip)]
    pub format_long_name: Option<String>,
    pub start_secs: Option<f64>, // when the file starts, ffprobe's start_time
    pub duration_secs: Option<f64>,
    pub size_bytes: Option<u64>,
    pub bit_rate: Option<u64>,
    pub title: Option<String>, // tags.title
    /// Whether mkvmerge reads the file, by its format and its streams.
    /// `None` when ffprobe names no format
    #[serde(skip)]
    pub mkvmerge_reads: Option<bool>,
    /// Why remuxkit's own reader reads none of the MP4 file's tracks, as
    /// its error says it: "the file has no moov box". `None` for a file it
    /// reads, and for a file that is no MP4
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mp4_reader_failure: Option<String>,
    /// The MP4 file is fragmented. remuxkit's reader reads it for the
    /// muxer alone (`TrackCommon::fragmented`)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mp4_fragmented: bool,
    /// How the text of a SubRip, SSA or ASS file is encoded, where it is
    /// not UTF-8. `None` for text that is UTF-8, and for a file of another
    /// kind
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_encoding: Option<TextEncoding>,
    /// Whether ffmpeg reads a copy of a SubRip file or an SSA or ASS script
    /// in place of the file, which remuxkit's muxer writes
    /// (`text_for_ffmpeg`)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_read_from_a_copy: bool,
    /// The first line the probe found in a SubRip file or a script that
    /// ffmpeg's reader reads unlike mkvmerge's. `None` for a text read
    /// alike, and for a file of another kind
    #[serde(skip_serializing_if = "Option::is_none")]
    pub irregular_text_line: Option<IrregularTextLine>,
    /// The tag a FLAC or WavPack file ends with. `None` for a file that
    /// ends with no tag, and for a file of another kind
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_tag: Option<EndTag>,
    /// How many bytes the tags at the end of a FLAC or WavPack file take.
    /// `None` for a file that ends with no tag, for one whose tags do not
    /// each state their length, and for a file of another kind
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_tag_bytes: Option<u64>,
    /// Whether a bare TrueHD file holds AC-3 frames ahead of its access
    /// units or between them, as a Blu-ray's TrueHD track carries them.
    /// mkvmerge writes the AC-3 frames as a track of their own
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truehd_with_ac3: bool,
    /// Whether a WavPack file has a correction file beside it. mkvmerge
    /// looks for the file's name with a `c` added: `x.wvc` beside `x.wv`
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub correction_file: bool,
    /// What the first SPS of a bare H.264 stream says of its pictures.
    /// `None` for a file of another kind, and for a stream whose head holds
    /// no SPS that reads
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h264_first_sps: Option<H264FirstSps>,
    /// What the header list of an AVI file states of each of its streams,
    /// in the order ffmpeg numbers them. `None` for a file of another kind,
    /// and for an AVI file whose header list does not read
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avi_streams: Option<Vec<AviStreamFacts>>,
    /// Whether the STREAMINFO of a FLAC file states a sample rate of 0.
    /// ffprobe gives such a file the rate of its frames' headers. `false`
    /// for a file of another kind
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub flac_rate_unstated: bool,
    /// Whether ffprobe lists a picture of the file as a stream of the
    /// attached_pic disposition: a cover in an Ogg file's comments or in a
    /// file's tags. The probe lists no track of it
    #[serde(skip)]
    pub attached_pictures: bool,
    /// What the probe read of an Ogg file's pages and comments. `None` for
    /// a file of another kind, and for one whose pages do not read
    #[serde(skip)]
    pub ogg: Option<OggFacts>,
    /// Whether a bare MPEG-1 or MPEG-2 video stream starts with a sequence
    /// header and an I picture. `false` for a stream that starts otherwise,
    /// and for a file of another kind
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mpeg_video_starts_at_an_i_picture: bool,
    /// Why the probe could not read the times of an IVF file's frames
    /// (`av1::frame_rate_and_length`). remuxkit's IVF reader fails on such
    /// a file. `None` for a file whose frames the probe timed, and for a
    /// file of another kind
    #[serde(skip)]
    pub ivf_frames_untimed: Option<IvfFramesUntimed>,
    /// The first frame of an IVF file, counted from 1, on which remuxkit's
    /// IVF reader fails for its time: one before the time of the frame
    /// ahead of it, or at that time where both show a picture
    /// (`av1::ivf_frame_out_of_order`). `None` for a file whose frames
    /// follow one another, and for a file of another kind
    #[serde(skip)]
    pub ivf_frame_out_of_order: Option<u64>,
    /// The first frame of an IVF file, counted from 1, whose time does not
    /// fit 64 bits of nanoseconds (`av1::ivf_frame_time_too_large`).
    /// remuxkit's IVF reader fails on it. `None` for a file whose every
    /// time fits, and for a file of another kind
    #[serde(skip)]
    pub ivf_frame_time_too_large: Option<u64>,
    /// Whether an IVF file of VP8 or VP9 states no picture size that
    /// remuxkit's IVF reader takes for certain: its header states a side of
    /// 0, and its first frame is no key frame that states a size
    /// (`av1::vpx_ivf_size_unstated`). `false` for a file of another kind
    #[serde(skip)]
    pub ivf_size_unstated: bool,
    /// Whether the probe's read of a Matroska file's track entries stopped
    /// short: the file's head does not read to its end. The probe numbers
    /// none of its tracks then. `false` for a file of another kind
    #[serde(skip)]
    pub matroska_entries_unread: bool,
}

/// Why the probe could not read the times of an IVF file's frames
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IvfFramesUntimed {
    /// The file's header states a frame rate of 0
    NoFrameRate,
    /// The file holds no whole frame
    NoWholeFrame,
}

/// Why the probe gives a track of a Matroska file no TrackNumber
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unnumbered {
    /// The probe finds no entry of the track among the file's entries
    NoEntry,
    /// The track's entry states no TrackNumber
    NoNumber,
    /// An earlier entry of the file states the track's TrackNumber
    NumberRepeated { number: u64 },
    /// The entry's CodecID names another codec than ffprobe reads of the
    /// track's frames. The entry may be another track's
    CodecDisagrees { codec_id: String },
}

/// What the probe read of an Ogg file's pages and comments
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OggFacts {
    /// The logical streams: those multiplexed at the file's start, and those
    /// chained after them
    pub streams: u32,
    /// Whether a page of a stream is missing: its sequence number skips one
    pub missing_page: bool,
    /// Whether a comment of the first stream's Opus or Vorbis comment header
    /// names a chapter: its name starts with `CHAPTER`. mkvmerge writes such
    /// comments as chapters
    pub chapter_comments: bool,
    /// Whether the first stream is of Opus, and its OpusHead states an input
    /// sample rate of 0, which RFC 7845, 5.1, reads as unspecified. mkvmerge
    /// then writes a SamplingFrequency of 0
    pub opus_rate_unspecified: bool,
    /// The packets that end in the first stream's pages, its header packets
    /// among them. A packet that goes on over pages counts on the page it
    /// ends on
    pub packets: u64,
}

/// What the first SPS of a bare H.264 stream says of its pictures
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct H264FirstSps {
    /// pic_order_cnt_type: 0, 1 or 2
    pub pic_order_cnt_type: u8,
    /// frame_mbs_only_flag: each picture of the stream is a frame
    pub frames_alone: bool,
}

/// What the header list of an AVI file states of one of its streams
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AviStreamFacts {
    /// Whether the stream's header states a picture: its fccType is `vids`
    pub picture: bool,
    /// Whether the stream's header states a frame rate, or the main header
    /// a frame period that times a stream that states none
    pub frame_rate: bool,
    /// The bytes of the stream's format chunk, `strf`. A picture's holds a
    /// BITMAPINFOHEADER of 40 bytes, and the codec's own header may follow
    pub format_bytes: u32,
    /// What the stream's H.264 says up to its first picture, where ffprobe
    /// names its codec H.264. `None` for a stream of another codec
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h264: Option<AviH264Start>,
}

/// What an AVI file's H.264 says up to its first picture: in the codec's
/// header that its stream format holds, and in the stream's first chunks
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct AviH264Start {
    /// pic_order_cnt_type of the stream's first SPS: 0, 1 or 2. `None`
    /// where no SPS ahead of the first picture reads
    pub pic_order_cnt_type: Option<u8>,
    /// Whether the stream's first picture is coded as a field: the
    /// field_pic_flag of its first slice. `false` where no slice was read
    pub first_picture_a_field: bool,
}

/// A tag at the end of a file of sound
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum EndTag {
    /// An ID3v1 tag: the last 128 bytes, which begin `TAG`
    Id3v1,
    /// An APE tag, which ends with a footer of 32 bytes that begins
    /// `APETAGEX`
    Ape,
    /// An ID3v2 tag, which ends with a footer of 10 bytes that begins `3DI`
    Id3v2,
}

/// How the text of a file of text subtitles is encoded, where it is not
/// UTF-8
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum TextEncoding {
    /// UTF-16 behind its byte order mark
    Utf16,
    /// Neither UTF-16 behind its byte order mark nor valid UTF-8. remuxkit
    /// reads such a text as Windows-1252
    Windows1252,
}

impl ContainerInfo {
    /// Whether the file is a Matroska container
    pub fn is_matroska(&self) -> bool {
        self.format
            .as_deref()
            .is_some_and(|f| f.split(',').any(|name| matches!(name, "matroska" | "webm")))
    }

    /// Whether the file is an MP4 or a QuickTime container
    pub fn is_mp4(&self) -> bool {
        self.format
            .as_deref()
            .is_some_and(|f| f.split(',').any(|name| matches!(name, "mp4" | "mov")))
    }

    /// What remuxkit's MP4 reader does not do with the file, as a
    /// sentence: it reads none of its tracks, with the reason, or it reads
    /// a fragmented file for a remux alone. `None` for a file it reads for
    /// every feature, and for a file that is no MP4
    pub fn mp4_reader_note(&self) -> Option<String> {
        if self.mp4_fragmented {
            return Some(Mp4Refusal::Fragmented.to_string());
        }

        let reason = self.mp4_reader_failure.as_deref()?;

        Some(format!("{}: {reason}", Mp4Refusal::FileUnread))
    }

    /// Whether the extraction reads the file's attachments. A Matroska
    /// file's are its attached files. An MP4 file's are its covers.
    /// mp4ameta reads the covers, so they stay when remuxkit's MP4 reader
    /// refuses the file
    pub fn extraction_reads_attachments(&self) -> bool {
        self.is_matroska() || self.is_mp4()
    }

    /// Whether the file is a bare HEVC stream
    pub fn is_hevc_stream(&self) -> bool {
        self.format.as_deref() == Some("hevc")
    }

    /// Whether the file is a bare H.264 stream
    pub fn is_h264_stream(&self) -> bool {
        self.format.as_deref() == Some("h264")
    }

    /// Whether the file is an IVF file, a bare AV1 stream with a frame
    /// header in front of each temporal unit
    pub fn is_ivf(&self) -> bool {
        self.format.as_deref() == Some("ivf")
    }

    /// Whether the file is a bare stream: HEVC, or AV1 in IVF. It has no
    /// container to declare a Dolby Vision record in
    pub fn is_bare_stream(&self) -> bool {
        self.is_hevc_stream() || self.is_ivf()
    }

    /// Whether the file is an AV1 stream of OBUs alone, without IVF's frame
    /// headers and so without frame times
    pub fn is_obu_stream(&self) -> bool {
        self.format.as_deref() == Some("obu")
    }

    /// Whether the file is a bare stream or an AV1 stream of OBUs. Either
    /// holds one video stream alone, which a pass reads itself
    pub fn is_bare_or_obu_stream(&self) -> bool {
        self.is_bare_stream() || self.is_obu_stream()
    }
}

/// Typed stream element
#[derive(Debug, Clone, serde::Serialize)]
pub enum Track {
    Video(Box<VideoTrack>),
    Audio(AudioTrack),
    Subtitle(SubtitleTrack),
    Other { index: u32, codec_type: String }, // catch-all: unrecognized AND unnormalizable
}

/// The track classes mkvmerge selects by
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
}

impl std::fmt::Display for TrackKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
            TrackKind::Subtitle => "subtitle",
        })
    }
}

impl Track {
    /// Shared fields, for the track kinds that carry them
    pub fn common(&self) -> Option<&TrackCommon> {
        match self {
            Track::Video(v) => Some(&v.common),
            Track::Audio(a) => Some(&a.common),
            Track::Subtitle(s) => Some(&s.common),
            Track::Other { .. } => None,
        }
    }

    /// The class mkvmerge selects the track by; `None` for the streams it
    /// cannot select
    pub fn kind(&self) -> Option<TrackKind> {
        match self {
            Track::Video(_) => Some(TrackKind::Video),
            Track::Audio(_) => Some(TrackKind::Audio),
            Track::Subtitle(_) => Some(TrackKind::Subtitle),
            Track::Other { .. } => None,
        }
    }

    pub(crate) fn common_mut(&mut self) -> Option<&mut TrackCommon> {
        match self {
            Track::Video(v) => Some(&mut v.common),
            Track::Audio(a) => Some(&mut a.common),
            Track::Subtitle(s) => Some(&mut s.common),
            Track::Other { .. } => None,
        }
    }
}

/// Shared fields between different track types
#[derive(Debug, Clone, serde::Serialize)]
pub struct TrackCommon {
    pub index: u32,
    pub codec: String,
    pub codec_id: Option<String>, // Matroska CodecID ("V_MPEGH/ISO/HEVC")
    pub language: Option<String>,
    pub language_ietf: Option<String>, // Matroska LanguageBCP47 ("pt-BR")
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub visual_impaired: bool,
    pub commentary: bool,
    pub original: bool,
    pub text_descriptions: bool,
    pub start_secs: Option<f64>, // when the track starts, ffprobe's start_time
    pub duration_secs: Option<f64>,
    pub bit_rate: Option<u64>,
    pub size_bytes: Option<u64>, // "NUMBER_OF_BYTES" statistics tag
    pub frames: Option<u64>,     // "NUMBER_OF_FRAMES" statistics tag
    pub uid: Option<u64>,        // Matroska TrackUID
    pub number: Option<u64>,     // Matroska TrackNumber, 1-based
    /// Why a track of a Matroska file has no `number`. `None` for a
    /// numbered track, and for a track of another kind of file
    #[serde(skip)]
    pub unnumbered: Option<Unnumbered>,
    pub content_encoding_algorithms: Option<String>, // "0" zlib, "3" header removal
    /// Each ContentEncoding of the Matroska entry, in its order
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub content_encodings: Vec<TrackEncoding>,
    /// Whether the Matroska entry declares BlockAdditions: a
    /// MaxBlockAdditionID other than 0
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub block_additions: bool,
    /// What ffprobe printed of the stream, whole and in its order. ffprobe
    /// itself prints it, so `--json` leaves it out
    #[serde(skip)]
    pub ffprobe: Option<FfprobeObject>,
    /// What remuxkit's own reader of an MP4 file says of the track. `None`
    /// for a track of another container, for a track of an MP4 file the
    /// reader does not read, and for a derived track. `None` too for a
    /// track of a fragmented file (`fragmented`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mp4: Option<Mp4Facts>,
    /// What remuxkit's reader says of the track, a track of a fragmented
    /// MP4 file. The muxer takes such a track by it. The rest of the plan
    /// takes the file as it did before the reader read fragments: `mp4`
    /// is `None`, and each feature of the reader is refused for the file
    /// (`Mp4Refusal::Fragmented`)
    // TODO: attach a fragmented file's tracks as a flat file's, once no
    // job of an MP4 file takes mkvmerge. Its extractions open then
    #[serde(skip)]
    pub fragmented: Option<FragmentedTrack>,
}

impl TrackCommon {
    /// What remuxkit's reader says of the track, a track of an MP4 file,
    /// flat or fragmented
    pub fn reader_facts(&self) -> Option<Mp4Facts> {
        self.mp4.or(self.fragmented.map(|track| track.facts))
    }

    /// `reader_facts` as the plan answers of them: each feature of the
    /// reader is refused for a track of a fragmented file
    pub fn reader_facts_as_planned(&self) -> Option<Mp4Facts> {
        let refused = Mp4Answer::Refused(Mp4Refusal::Fragmented);
        let of_fragmented = self.fragmented.map(|track| Mp4Facts {
            extraction: refused,
            pass: refused,
            carry: refused,
            bake: refused,
            ..track.facts
        });

        self.mp4.or(of_fragmented)
    }
}

/// A track of a fragmented MP4 file as remuxkit's reader reads it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentedTrack {
    /// The `tkhd` track_ID, which the muxer takes the track by
    pub track_id: u32,
    /// The Matroska CodecID of the track's entry. `None` for a track whose
    /// entry the reader refuses
    pub codec_id: Option<&'static str>,
    pub facts: Mp4Facts,
}

/// A ContentEncoding of a Matroska entry
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct TrackEncoding {
    /// ContentEncodingType. 0 for a compression, 1 for an encryption
    pub kind: u64,
    /// ContentCompAlgo of a compression. 0 for zlib, 3 for header stripping
    pub algorithm: u64,
}

impl MediaInfo {
    /// The video, audio and subtitle tracks in file order, each with its
    /// class; the mkvmerge track id is the index of the shared fields
    pub fn selectable(&self) -> impl Iterator<Item = (TrackKind, &TrackCommon)> {
        self.tracks
            .iter()
            .filter_map(|t| Some((t.kind()?, t.common()?)))
    }

    /// The selectable track at mkvmerge id `id`
    pub fn track(&self, id: u64) -> Option<(TrackKind, &TrackCommon)> {
        self.selectable().find(|(_, c)| u64::from(c.index) == id)
    }

    /// The video track at mkvmerge id `id`, whole
    pub fn video(&self, id: u64) -> Option<&VideoTrack> {
        self.tracks.iter().find_map(|t| match t {
            Track::Video(video) if u64::from(video.common.index) == id => Some(video.as_ref()),
            _ => None,
        })
    }

    /// The audio track at mkvmerge id `id`, whole
    pub fn audio(&self, id: u64) -> Option<&AudioTrack> {
        self.tracks.iter().find_map(|t| match t {
            Track::Audio(audio) if u64::from(audio.common.index) == id => Some(audio),
            _ => None,
        })
    }

    /// A track's size on disk: its own estimate, else the file's size when
    /// the track is a bare stream
    pub fn track_size(&self, track: &TrackCommon) -> Option<u64> {
        track
            .size_estimate()
            .or_else(|| (self.selectable().count() == 1).then_some(self.container.size_bytes?))
    }
}

impl TrackCommon {
    /// The track's size on disk: the statistics tag when the file carries
    /// one, else `bit_rate × duration`, else unknown
    pub fn size_estimate(&self) -> Option<u64> {
        self.size_bytes.or_else(|| {
            let secs = self.duration_secs.filter(|d| d.is_finite() && *d >= 0.0)?;
            Some((self.bit_rate? as f64 * secs / 8.0).round() as u64)
        })
    }
}

/// Stream element classified as a video track
#[derive(Debug, Clone, serde::Serialize)]
pub struct VideoTrack {
    pub common: TrackCommon,
    pub width: u32,
    pub height: u32,
    /// The crop the container declares. ffmpeg takes it off the picture
    /// it decodes. `None` when no side is cropped
    pub cropping: Option<ContainerCrop>,
    /// The shape of one pixel: its width over its height
    pub sample_aspect: Option<Rational>,
    /// Whether the container turns or flips the picture with a display
    /// matrix, by ffmpeg's rule. ffmpeg applies the matrix to the picture
    /// it decodes
    pub turned_by_container: bool,
    /// How the container turns the picture, as mkvmerge reads it. `None`
    /// for a matrix mkvmerge writes no pose of, and for a track of another
    /// container than MP4
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pose: Option<ProjectionPose>,
    /// The width and height mkvmerge shows the picture of an MP4 track at:
    /// its `tkhd` size, else the size the pixel aspect ratio of its H.264
    /// SPS or its MPEG-4 part 2 video object layer gives it. `None` when
    /// they are the picture's own, and for a track of another container
    /// than MP4
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_size: Option<(u32, u32)>,
    pub pix_fmt: Option<String>,
    pub bit_depth: Option<u8>, // from bits_per_raw_sample
    /// The codec profile the stream declares by ffprobe's name, such as
    /// `Main 10`
    pub profile: Option<String>,
    /// ffprobe gives the level. The stream's own headers give the tier,
    /// and their level takes the place of ffprobe's
    pub level: Option<VideoLevel>,
    pub frame_rate: Option<Rational>, // r_frame_rate
    /// The mean frame rate of the frames ffprobe read first. It is far
    /// from `frame_rate` on a track of a variable frame rate
    pub average_frame_rate: Option<Rational>, // avg_frame_rate
    pub color: ColorInfo,
    pub chroma_location: Option<String>, // "left", "topleft"
    pub hdr: HdrFormat,
    pub hdr10: Option<Hdr10Info>, // static HDR10 metadata, from side data records
    pub dovi: Option<DoviInfo>,   // from the DOVI side data record
    pub bitstream: Option<BitstreamInfo>, // first-frame analysis; None if the decode failed
    /// What the track's first RPU says. `None` when there is none, or
    /// the stream could not be read
    pub rpu: Option<RpuInfo>,
    /// What the stream's own headers code of its colour and its static
    /// HDR10 values. `None` when the probe did not read the stream: the
    /// stream of a TS file, and one that cannot be read
    pub coded: Option<CodedHeaders>,
    /// What the track's entry declares, see `TrackHeader`. `None` when the
    /// file has no entry for the track
    pub header: Option<TrackHeader>,
    /// What an AV1 track of a Matroska or an MP4 file carries in its own
    /// stream. `None` for another track, and when the stream could not be
    /// read
    pub av1_in_band: Option<Av1InBand>,
    /// Whether the track is a scalable AV1 stream: its first unit has an
    /// extension header on a frame header, a tile group or a frame. Each
    /// layer of such a stream shows a frame of its own
    pub av1_scalable: bool,
}

impl VideoTrack {
    /// The width and height of the picture as the container shows it:
    /// `width` and `height` less `cropping`
    pub fn shown_size(&self) -> (u32, u32) {
        let crop = self.cropping.unwrap_or_default();
        let columns = crop.left.saturating_add(crop.right);
        let rows = crop.top.saturating_add(crop.bottom);

        (
            self.width.saturating_sub(columns),
            self.height.saturating_sub(rows),
        )
    }
}

/// The pixels a container cuts off each side of a track's picture
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct ContainerCrop {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

/// How mkvmerge turns a track's picture for display. It writes the pose
/// into the track's Projection. An MP4 track's comes from its matrix times
/// the movie's (`r_qtmp4.cpp:1583-1645`)
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct ProjectionPose {
    /// 180 when the picture is flipped left to right, else 0
    pub yaw: f64,
    /// In degrees
    pub roll: f64,
}

/// What a video track's entry declares of its frames and its colour. On
/// a bare HEVC stream, the frame duration its SPS gives. On an MP4 track,
/// the colour of its `colr` that mkvmerge writes: the primaries, the
/// transfer characteristics and the matrix coefficients
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct TrackHeader {
    /// Nanoseconds a frame lasts
    pub default_duration: Option<u64>,
    pub color_primaries: Option<u64>,
    pub color_transfer_characteristics: Option<u64>,
    pub color_matrix_coefficients: Option<u64>,
    pub color_range: Option<u64>,
    /// The horizontal siting, then the vertical
    pub chroma_siting: Option<(u64, u64)>,
    /// Nits
    pub max_content_light: Option<u64>,
    /// Nits
    pub max_frame_light: Option<u64>,
    /// Nits
    pub min_luminance: Option<f64>,
    /// Nits
    pub max_luminance: Option<f64>,
    /// The x and the y of the red, the green and the blue primary
    pub chromaticity_coordinates: Option<[(f64, f64); 3]>,
    /// The x and the y of the white point
    pub white_color_coordinates: Option<(f64, f64)>,
}

impl TrackHeader {
    /// Each element the header holds, with its value as a file stores it
    pub(crate) fn elements(&self) -> Vec<(HeaderElement, HeaderValue)> {
        use HeaderElement::*;
        let wholes = [
            (DefaultDuration, self.default_duration),
            (ColourPrimaries, self.color_primaries),
            (
                ColourTransferCharacteristics,
                self.color_transfer_characteristics,
            ),
            (ColourMatrixCoefficients, self.color_matrix_coefficients),
            (ColourRange, self.color_range),
            (MaxContentLight, self.max_content_light),
            (MaxFrameLight, self.max_frame_light),
        ];
        let siting = (self.chroma_siting).map(|(h, v)| HeaderValue::Pair(h, v));
        let primaries = (self.chromaticity_coordinates)
            .map(|[(rx, ry), (gx, gy), (bx, by)]| HeaderValue::floats(&[rx, ry, gx, gy, bx, by]));
        let white = (self.white_color_coordinates).map(|(x, y)| HeaderValue::floats(&[x, y]));
        let others = [
            (
                MinLuminance,
                self.min_luminance.map(|v| HeaderValue::floats(&[v])),
            ),
            (
                MaxLuminance,
                self.max_luminance.map(|v| HeaderValue::floats(&[v])),
            ),
            (ChromaSiting, siting),
            (ChromaticityCoordinates, primaries),
            (WhiteColourCoordinates, white),
        ];

        let wholes = wholes
            .into_iter()
            .filter_map(|(element, value)| Some((element, HeaderValue::Whole(value?))));
        let others = others
            .into_iter()
            .filter_map(|(element, value)| Some((element, value?)));
        wholes.chain(others).collect()
    }
}

/// One element of a track header
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeaderElement {
    DefaultDuration,
    ColourPrimaries,
    ColourTransferCharacteristics,
    ColourMatrixCoefficients,
    ColourRange,
    MaxContentLight,
    MaxFrameLight,
    MinLuminance,
    MaxLuminance,
    ChromaSiting,
    ChromaticityCoordinates,
    WhiteColourCoordinates,
}

impl HeaderElement {
    /// The element's name in words
    pub(crate) fn name(self) -> &'static str {
        match self {
            HeaderElement::DefaultDuration => "default duration",
            HeaderElement::ColourPrimaries => "colour primaries",
            HeaderElement::ColourTransferCharacteristics => "colour transfer characteristics",
            HeaderElement::ColourMatrixCoefficients => "colour matrix coefficients",
            HeaderElement::ColourRange => "colour range",
            HeaderElement::MaxContentLight => "max content light",
            HeaderElement::MaxFrameLight => "max frame light",
            HeaderElement::MinLuminance => "min luminance",
            HeaderElement::MaxLuminance => "max luminance",
            HeaderElement::ChromaSiting => "chroma siting",
            HeaderElement::ChromaticityCoordinates => "chromaticity coordinates",
            HeaderElement::WhiteColourCoordinates => "white colour coordinates",
        }
    }
}

/// The value of a track header's element, as a file stores it
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum HeaderValue {
    Whole(u64),
    /// Two whole numbers, such as a horizontal and a vertical siting
    Pair(u64, u64),
    /// Floats in the 32 bits a file stores them in
    Floats(Vec<f32>),
}

impl HeaderValue {
    /// `values` in the 32 bits a file stores them in
    fn floats(values: &[f64]) -> HeaderValue {
        HeaderValue::Floats(values.iter().map(|value| *value as f32).collect())
    }
}

/// The values of a pair or of floats are joined by commas. A float is the
/// shortest text that reads back as its 32 bits
impl std::fmt::Display for HeaderValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeaderValue::Whole(value) => write!(f, "{value}"),
            HeaderValue::Pair(first, second) => write!(f, "{first},{second}"),
            HeaderValue::Floats(values) => {
                let texts: Vec<String> = values.iter().map(f32::to_string).collect();
                f.write_str(&texts.join(","))
            }
        }
    }
}

/// What ffmpeg decodes of the first video frame. ffmpeg fills what the
/// stream leaves out from the container: the colour, the mastering display,
/// the light level and the siting. So the frame cannot show what only the
/// container declares. `VideoTrack::coded` holds what the stream's own
/// headers code, and `Av1InBand` what an AV1 track carries
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct BitstreamInfo {
    pub hdr10plus: bool,          // SMPTE 2094-40 dynamic metadata SEI present
    pub dv_rpu: bool,             // Dolby Vision RPUs actually in the frames
    pub hdr10: Option<Hdr10Info>, // static HDR10 metadata carried as SEI
    /// The application version of the frame's HDR10+ metadata. `None`
    /// without it
    pub hdr10plus_version: Option<u8>,
    pub color: ColorInfo,
    /// The chroma siting the stream itself declares. An HEVC stream that
    /// declares none decodes as `left`. A Matroska AV1 track's frames carry
    /// the container's
    pub chroma_location: Option<String>,
    pub interlaced: bool,
    /// What ffprobe printed of the frame, whole and in its order. ffprobe
    /// itself prints it, so `--json` leaves it out
    #[serde(skip)]
    pub ffprobe_frame: Option<FfprobeObject>,
}

/// A disagreement between declared (container/stream) metadata and what the
/// decoded bitstream actually carries
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Mismatch {
    /// DOVI configuration record declared, but no RPUs in the frames
    DvDeclaredButNoRpu,
    /// RPUs present in the frames, but no DOVI configuration record declared
    RpuWithoutConfigRecord,
    /// Mastering display / content light metadata exists only at container
    /// level, not as bitstream SEI; it can be lost on remux
    Hdr10MetadataOnlyInContainer,
    /// A color property is declared differently than the bitstream encodes it
    ColorDisagrees {
        field: &'static str,
        declared: String,
        bitstream: String,
    },
}

/// Color information about a video track
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ColorInfo {
    pub primaries: Option<String>, // "bt2020"
    pub transfer: Option<String>,  // "smpte2084"
    pub matrix: Option<String>,    // color_space: "bt2020nc"
    pub range: Option<String>,     // "tv"
}

/// Picks one colour value out of a probe's colour, such as its primaries
pub type ColourValue = fn(&ColorInfo) -> &Option<String>;

/// A colour value a probe gives, unless it is `unknown`
pub(crate) fn known_colour(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| *value != "unknown")
}

/// HDR information of the video track
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum HdrFormat {
    Sdr,
    Hdr10, // PQ transfer, no DV record
    DolbyVision(DvProfile),
    Hdr10Plus,
}

impl HdrFormat {
    /// The Dolby Vision profile, when the track is Dolby Vision
    pub fn dolby_vision_profile(self) -> Option<DvProfile> {
        match self {
            HdrFormat::DolbyVision(profile) => Some(profile),
            HdrFormat::Sdr | HdrFormat::Hdr10 | HdrFormat::Hdr10Plus => None,
        }
    }
}

/// What an AV1 track of a Matroska or an MP4 file carries in its own
/// stream, read from its av1C and its first frame. ffmpeg's decoder gives
/// each frame the container's mastering display and siting, so the first
/// frame ffprobe decodes shows them even where the stream lacks them
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Av1InBand {
    /// The av1C's `chroma_sample_position`: 0 for unknown, 1 for left and
    /// 2 for top-left
    pub chroma_sample_position: u8,
    /// The static HDR10 values of the metadata OBUs of the first block. The
    /// av1C's are not read, since an extraction leaves the av1C behind. A
    /// value the block leaves out is `None`
    pub hdr10: Hdr10Info,
    /// Whether the av1C's config OBUs hold a Dolby Vision RPU or HDR10+
    /// metadata. mkvmerge copies the first unit's RPU and HDR10+ there when
    /// it muxes an IVF file
    pub dynamic_metadata_in_av1c: bool,
}

/// Static HDR10 metadata (SMPTE 2086 mastering display + CTA-861.3 content
/// light level) for this video track
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct Hdr10Info {
    pub max_cll: Option<u32>,       // brightest pixel of the stream, nits
    pub max_fall: Option<u32>,      // brightest frame average, nits
    pub min_luminance: Option<f64>, // mastering display floor, nits
    pub max_luminance: Option<f64>, // mastering display peak, nits
    /// The mastering display's primaries. `None` when the metadata leaves
    /// out one of them
    pub mastering_primaries: Option<MasteringPrimaries>,
}

/// The CIE 1931 x and y of a mastering display's primaries and of its
/// white point
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct MasteringPrimaries {
    pub red: (f64, f64),
    pub green: (f64, f64),
    pub blue: (f64, f64),
    pub white_point: (f64, f64),
}

impl Hdr10Info {
    /// These values, each missing one taken from `fallback`
    pub fn filled_from(self, fallback: Hdr10Info) -> Hdr10Info {
        Hdr10Info {
            max_cll: self.max_cll.or(fallback.max_cll),
            max_fall: self.max_fall.or(fallback.max_fall),
            min_luminance: self.min_luminance.or(fallback.min_luminance),
            max_luminance: self.max_luminance.or(fallback.max_luminance),
            mastering_primaries: self.mastering_primaries.or(fallback.mastering_primaries),
        }
    }

    /// The L6 fallback values of these, for a generated RPU. `None` without
    /// the mastering display's range. A missing MaxCLL or MaxFALL is 0, the
    /// value for unknown
    pub fn level6(&self) -> Option<Level6> {
        let mastered = self.max_luminance.is_some() && self.min_luminance.is_some();

        mastered.then(|| self.partial_level6())
    }

    /// The L6 values of these. A missing value is 0, the value for unknown
    pub fn partial_level6(&self) -> Level6 {
        let whole = |value: Option<f64>| {
            value.map_or(0, |v| v.round().clamp(0.0, f64::from(u16::MAX)) as u16)
        };
        let light = |value: Option<u32>| value.map_or(0, |v| v.min(u16::MAX.into()) as u16);

        Level6 {
            max_display_mastering_luminance: whole(self.max_luminance),
            min_display_mastering_luminance: whole(
                self.min_luminance
                    .map(|min| min * L6_MIN_LUMINANCE_STEPS_PER_NIT),
            ),
            max_content_light_level: light(self.max_cll),
            max_frame_average_light_level: light(self.max_fall),
        }
    }
}

impl MasteringPrimaries {
    /// The x and the y of red, green, blue and the white point, in that
    /// order
    pub fn coordinates(self) -> impl Iterator<Item = f64> {
        let MasteringPrimaries {
            red,
            green,
            blue,
            white_point,
        } = self;

        [red, green, blue, white_point]
            .into_iter()
            .flat_map(|(x, y)| [x, y])
    }
}

impl VideoTrack {
    /// The L6 values the track's HDR10 static metadata gives: the
    /// container's record first, else the SEI of the frames
    pub fn level6(&self) -> Option<Level6> {
        let sei = self.bitstream.as_ref().and_then(|b| b.hdr10.as_ref());

        self.hdr10
            .as_ref()
            .and_then(Hdr10Info::level6)
            .or_else(|| sei.and_then(Hdr10Info::level6))
    }

    /// A colour value of the track: the stream's, else the container's.
    /// `value` picks it out of either. `None` when neither knows it
    pub fn declared_colour(&self, value: ColourValue) -> Option<&str> {
        let stream =
            (self.bitstream.as_ref()).and_then(|bitstream| known_colour(value(&bitstream.color)));

        stream.or(known_colour(value(&self.color)))
    }

    /// The track's static HDR values. Each is the first frame's value when
    /// the probe read one there, and the container's otherwise
    pub fn static_values(&self) -> Option<Hdr10Info> {
        let frame = self.bitstream.as_ref().and_then(|b| b.hdr10);

        match (frame, self.hdr10) {
            (Some(frame), Some(container)) => Some(frame.filled_from(container)),
            (frame, container) => frame.or(container),
        }
    }

    /// The primaries of the track's mastering display: the container's
    /// record first, else the SEI of the frames
    pub fn mastering_primaries(&self) -> Option<MasteringPrimaries> {
        let sei = self.bitstream.as_ref().and_then(|b| b.hdr10);

        [self.hdr10, sei]
            .into_iter()
            .flatten()
            .find_map(|hdr10| hdr10.mastering_primaries)
    }

    /// Every L6 value the track's HDR10 static metadata gives, 0 for the
    /// rest. Each value comes from the container's record, else from the
    /// SEI of the frames
    pub fn partial_level6(&self) -> Level6 {
        let record = self.hdr10.unwrap_or_default();
        let sei = (self.bitstream.as_ref())
            .and_then(|b| b.hdr10)
            .unwrap_or_default();

        Hdr10Info {
            max_cll: record.max_cll.or(sei.max_cll),
            max_fall: record.max_fall.or(sei.max_fall),
            min_luminance: record.min_luminance.or(sei.min_luminance),
            max_luminance: record.max_luminance.or(sei.max_luminance),
            mastering_primaries: record.mastering_primaries.or(sei.mastering_primaries),
        }
        .partial_level6()
    }
}

/// A track's Dolby Vision profile. Profile 10 is AV1's. An AV1 track's
/// RPUs say 5 or 8. Only its record says 10
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum DvProfile {
    P5,
    P7,
    P8 { compat_id: u8 },
    P10 { compat_id: u8 },
    Other(u8),
}

impl DvProfile {
    /// The profile a configuration record names by its `profile` and its
    /// `compat_id`. Only profiles 8 and 10 keep the compatibility id
    pub(crate) fn of_record(profile: u8, compat_id: u8) -> DvProfile {
        match profile {
            5 => DvProfile::P5,
            7 => DvProfile::P7,
            8 => DvProfile::P8 { compat_id },
            10 => DvProfile::P10 { compat_id },
            other => DvProfile::Other(other),
        }
    }

    /// The profile's number: 8 for 8.1 and for 8.4
    pub fn number(self) -> u8 {
        match self {
            DvProfile::P5 => 5,
            DvProfile::P7 => 7,
            DvProfile::P8 { .. } => 8,
            DvProfile::P10 { .. } => 10,
            DvProfile::Other(number) => number,
        }
    }

    /// The profile the RPUs of a track of this profile say. A profile 10
    /// track's RPUs say 5 under 10.0. Under any other compatibility id they
    /// say 8 with that id. Any other profile's RPUs say that profile
    pub(crate) fn said_by_rpus(self) -> DvProfile {
        match self {
            DvProfile::P10 { compat_id: 0 } => DvProfile::P5,
            DvProfile::P10 { compat_id } => DvProfile::P8 { compat_id },
            other => other,
        }
    }
}

/// DV info about this video track
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DoviInfo {
    pub profile: u8,
    pub level: u8,
    pub rpu_present: bool,
    pub el_present: bool,
    pub bl_present: bool,
    pub compat_id: u8,
}

/// What the first RPU of a track says
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct RpuInfo {
    pub profile: u8,
    /// Profile 7 only
    pub enhancement: Option<Enhancement>,
    /// 1 = CM v2.9, 2 = CM v4.0
    pub dm_version: u8,
    /// The L5 letterbox offsets: left, right, top, bottom
    pub active_area: Option<[u16; 4]>,
    /// The L6 ST 2086 fallback values
    pub level6: Option<Level6>,
    /// Whether the mapping curves change the picture. Profile 8.1 carries
    /// an identity mapping
    pub mapped: bool,
    /// Whether the access unit of the RPU also holds NAL units of the
    /// enhancement layer, of type 63. An RPU read from an RPU file has none
    pub el_units: bool,
    /// How many RPUs the access unit of the RPU holds. A frame takes one.
    /// 1 for an RPU read from an RPU file
    pub rpus_in_access_unit: u8,
}

/// How many of L6's steps make 1 nit of the mastering display's minimum
/// luminance. A step is 0.0001 nits
pub(crate) const L6_MIN_LUMINANCE_STEPS_PER_NIT: f64 = 10_000.0;

/// The L6 ST 2086 fallback values of an RPU. The luminances are in nits,
/// the minimum in ten-thousandths of a nit
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Level6 {
    pub max_display_mastering_luminance: u16,
    pub min_display_mastering_luminance: u16,
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
}

impl Level6 {
    /// These values, each 0 among them taken from `fallback`. 0 is the
    /// value for unknown
    pub fn filled_from(self, fallback: Level6) -> Level6 {
        let filled = |own: u16, fallback: u16| if own > 0 { own } else { fallback };

        Level6 {
            max_display_mastering_luminance: filled(
                self.max_display_mastering_luminance,
                fallback.max_display_mastering_luminance,
            ),
            min_display_mastering_luminance: filled(
                self.min_display_mastering_luminance,
                fallback.min_display_mastering_luminance,
            ),
            max_content_light_level: filled(
                self.max_content_light_level,
                fallback.max_content_light_level,
            ),
            max_frame_average_light_level: filled(
                self.max_frame_average_light_level,
                fallback.max_frame_average_light_level,
            ),
        }
    }

    /// The static HDR10 values these give a picture of `primaries`. L6 has
    /// no primaries of its own. A value of 0 is unknown. A floor of 0 beside
    /// a peak is a floor of 0 nits. A mastering display may reach black
    pub fn static_values(self, primaries: Option<MasteringPrimaries>) -> Hdr10Info {
        let known = |value: u16| (value > 0).then_some(value);
        let min_nits = |steps: u16| f64::from(steps) / L6_MIN_LUMINANCE_STEPS_PER_NIT;
        let floor = self.min_display_mastering_luminance;
        let floor_known = floor > 0 || self.max_display_mastering_luminance > 0;

        Hdr10Info {
            max_cll: known(self.max_content_light_level).map(u32::from),
            max_fall: known(self.max_frame_average_light_level).map(u32::from),
            min_luminance: floor_known.then(|| min_nits(floor)),
            max_luminance: known(self.max_display_mastering_luminance).map(f64::from),
            mastering_primaries: primaries,
        }
    }
}

/// The enhancement layer of a profile 7 stream
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Enhancement {
    Mel,
    Fel,
}

/// What an RPU file or an HDR10+ JSON file holds
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HdrMetadataFile {
    /// How many RPUs, and what the first one says
    Rpu { count: u64, first: RpuInfo },
    /// How many frames, and whether the scene summary covers them in
    /// order. Generating Dolby Vision needs the summary, injecting does not
    Hdr10Plus {
        count: u64,
        scenes_cover_frames: bool,
    },
}

/// Why an HDR metadata file cannot be used
#[derive(Debug, Clone, thiserror::Error)]
pub enum HdrMetadataFileError {
    /// Shared, since `io::Error` cannot be cloned
    #[error(transparent)]
    Io(Arc<std::io::Error>),
    #[error("{0}")]
    Invalid(String),
}

impl From<std::io::Error> for HdrMetadataFileError {
    fn from(error: std::io::Error) -> Self {
        HdrMetadataFileError::Io(Arc::new(error))
    }
}

/// Stream element classified as an audio track
#[derive(Debug, Clone, serde::Serialize)]
pub struct AudioTrack {
    pub common: TrackCommon,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>, // display string, e.g. "7.1"
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>, // from bits_per_raw_sample, which lossy codecs leave unset
    pub profile: Option<String>, // carries "Dolby TrueHD + Dolby Atmos" etc.
    pub spatial: SpatialAudio, // from the profile and the first frames
    pub extended_surround: Option<ExtendedSurround>, // from the first frames
    pub dialnorm: Option<i8>,  // dB, from the first frames, AC-3 and E-AC-3 only
    /// What the header of the first frame says of the track's frames. The
    /// muxer times a track that ffmpeg's pipe carries by it
    #[serde(skip)]
    pub first_frame: Option<FirstFrame>,
    /// Whether the first packet the probe read of the track starts with a
    /// whole frame of its codec. `None` where it read none
    #[serde(skip)]
    pub starts_with_a_frame: Option<bool>,
    /// The bytes ahead of the track's first frame in the file, which
    /// ffmpeg's parser drops. Read for DTS of a program stream alone.
    /// `None` where the probe read none
    #[serde(skip)]
    pub bytes_ahead_of_a_frame: Option<u64>,
}

/// What the header of an audio track's first frame says of its frames
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstFrame {
    /// The samples of each channel that the frame holds
    pub samples: u32,
    /// The rate the frame's samples are counted at, in Hz. A DTS core
    /// counts at its own rate, which an extension may double
    pub rate: u32,
    /// The bits of a sample of the source, where a DTS core states them
    pub source_bits: Option<u8>,
}

impl AudioTrack {
    /// Whether the codec keeps every sample, by ffprobe's codec name. DTS
    /// is lossy but for its Master Audio extension, which only the profile
    /// names. A codec not known here counts as lossy
    pub fn is_lossless(&self) -> bool {
        let codec = self.common.codec.as_str();
        let master_audio = || (self.profile.as_deref()).is_some_and(|p| p.starts_with("DTS-HD MA"));

        matches!(
            codec,
            "flac" | "alac" | "truehd" | "mlp" | "tta" | "ape" | "wavpack" | "s302m"
        ) || codec.starts_with("pcm_")
            || (codec == "dts" && master_audio())
    }
}

/// Object-based audio format of an audio track
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub enum SpatialAudio {
    #[default]
    None,
    Atmos {
        objects: Option<u32>,
        /// The channels mixed to fixed speakers, like "LFE"
        bed: Option<String>,
    },
    DtsX,
}

/// A back centre channel beyond the 5.1 layout of an audio track
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ExtendedSurround {
    DtsEs,
    /// Dolby Digital Surround EX, matrixed into the surround channels
    SurroundEx,
}

/// Stream element classified as a subtitle track
#[derive(Debug, Clone, serde::Serialize)]
pub struct SubtitleTrack {
    pub common: TrackCommon,
    pub kind: SubtitleKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum SubtitleKind {
    Text,
    Bitmap,
    Unknown,
}

/// A file attached to a Matroska file, or an MP4 file's cover
#[derive(Debug, Clone, serde::Serialize)]
pub struct Attachment {
    /// The attachment's place in the file, from 1
    pub id: u64,
    pub filename: Option<String>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
    pub description: Option<String>,
    pub uid: Option<u64>,
}

impl Attachment {
    /// Whether the attachment is a picture by its MIME type
    pub fn is_image(&self) -> bool {
        self.mimetype
            .as_deref()
            .is_some_and(|m| m.starts_with("image/"))
    }
}

/// For fields that can be string or num, depending on ffprobe cadence
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum MaybeStringly {
    Bool(bool),
    Num(serde_json::Number),
    Str(String),
}

fn de_from_str<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let v: Option<MaybeStringly> = Option::deserialize(d)?;
    let s = match v {
        None => return Ok(None),
        Some(MaybeStringly::Bool(b)) => b.to_string(),
        Some(MaybeStringly::Num(n)) => n.to_string(),
        Some(MaybeStringly::Str(s)) => s,
    };

    match s.as_str() {
        "N/A" | "" => Ok(None),
        v => v.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

/// Mainly for framerate, eg. "24000/1001"
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rational {
    pub num: i64,
    pub den: i64,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid rational `{input}`")]
pub struct ParseRationalError {
    input: String,
    /// Absent when the digits were fine but the scaling overflowed
    #[source]
    source: Option<std::num::ParseIntError>,
}

impl Rational {
    /// `None` when the denominator is zero
    pub fn to_f64(self) -> Option<f64> {
        (self.den != 0).then(|| self.num as f64 / self.den as f64)
    }
}

/// `24000/1001`, the form `FromStr` reads
impl std::fmt::Display for Rational {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

/// One side as written: its digits without the point, and how many of
/// them followed it. `23.976` is `(23976, 3)`, `24` is `(24, 0)`
fn decimal(s: &str) -> Option<(i64, u32)> {
    let Some((whole, frac)) = s.split_once('.') else {
        return Some((s.parse().ok()?, 0));
    };

    // a bare point, a sign or a second point after it is not a number
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let digits = u32::try_from(frac.len()).ok()?;
    let mantissa = format!("{whole}{frac}").parse().ok()?;

    Some((mantissa, digits))
}

/// `24000/1001`, a whole `24`, and decimals on either side: `23.976` is
/// `23976/1000` and `25/23.976` is `25000/23976`, so the pair stays whole
impl std::str::FromStr for Rational {
    type Err = ParseRationalError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (n, d) = s.split_once('/').unwrap_or((s, "1"));
        let invalid = |source| ParseRationalError {
            input: s.to_owned(),
            source,
        };
        // the integer error says more than "invalid" when there is one
        let side = |part: &str| decimal(part).ok_or_else(|| invalid(part.parse::<i64>().err()));
        // each side is scaled by the other's digits, which keeps the value.
        // Essentially, what value do we need to multiply the value by to
        // get rid of the decimal point
        let scale = |v: i64, digits: u32| {
            10i64
                .checked_pow(digits)
                .and_then(|factor| v.checked_mul(factor))
                .ok_or_else(|| invalid(None))
        };

        let (num, num_digits) = side(n)?;
        let (den, den_digits) = side(d)?;

        Ok(Self {
            num: scale(num, den_digits)?,
            den: scale(den, num_digits)?,
        })
    }
}

/// Duration in seconds parsed from Matroska statistics-tag timestamps
/// like "02:29:31.463000000" (HH:MM:SS.nnnnnnnnn).
#[derive(Debug, Clone, Copy)]
pub struct TagDuration(pub f64);

#[derive(Debug, thiserror::Error)]
#[error("invalid duration timestamp `{0}`")]
pub struct ParseTagDurationError(String);

impl std::str::FromStr for TagDuration {
    type Err = ParseTagDurationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseTagDurationError(s.to_owned());
        let mut parts = s.splitn(3, ':');
        let (h, m, sec) = (
            parts.next().ok_or_else(err)?,
            parts.next().ok_or_else(err)?,
            parts.next().ok_or_else(err)?,
        );

        let h: f64 = h.parse().map_err(|_| err())?;
        let m: f64 = m.parse().map_err(|_| err())?;
        let sec: f64 = sec.parse().map_err(|_| err())?;

        Ok(TagDuration(h * 3600.0 + m * 60.0 + sec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_data_dispatches_on_tag() {
        let dovi: SideData = serde_json::from_str(
            r#"{"side_data_type": "DOVI configuration record", "dv_profile": 8, "dv_level": 6,
                "rpu_present_flag": 1, "el_present_flag": 0, "bl_present_flag": 1,
                "dv_bl_signal_compatibility_id": 1}"#,
        )
        .unwrap();
        assert!(matches!(dovi, SideData::Dovi(c) if c.dv_profile == 8));

        // a recognized tag with a broken payload must not be misfiled as Unknown
        let malformed: SideData = serde_json::from_str(
            r#"{"side_data_type": "DOVI configuration record", "dv_profile": "wat"}"#,
        )
        .unwrap();
        assert!(matches!(malformed, SideData::Malformed(t) if t == "DOVI configuration record"));

        let unknown: SideData =
            serde_json::from_str(r#"{"side_data_type": "Stereo 3D", "type": "side by side"}"#)
                .unwrap();
        assert!(matches!(unknown, SideData::Unknown(_)));
    }

    #[test]
    fn the_mastering_display_gives_l6_in_its_units() {
        let hdr10 = Hdr10Info {
            max_cll: Some(1114),
            max_fall: None,
            min_luminance: Some(0.005),
            max_luminance: Some(4000.0),
            mastering_primaries: None,
        };
        assert_eq!(
            hdr10.level6(),
            Some(Level6 {
                max_display_mastering_luminance: 4000,
                min_display_mastering_luminance: 50,
                max_content_light_level: 1114,
                max_frame_average_light_level: 0,
            })
        );

        let unmastered = Hdr10Info {
            max_luminance: None,
            ..hdr10
        };
        assert_eq!(unmastered.level6(), None);
        assert_eq!(
            unmastered.partial_level6(),
            Level6 {
                max_display_mastering_luminance: 0,
                min_display_mastering_luminance: 50,
                max_content_light_level: 1114,
                max_frame_average_light_level: 0,
            },
            "what is known stays"
        );
    }

    #[test]
    fn lossless_audio_is_known_by_its_codec_and_dts_by_its_profile() {
        let lossless = |name, id| {
            let probe = crate::testing::fixture(name);
            probe.audio(id).expect("an audio track").is_lossless()
        };
        assert!(lossless("green-mile", 1), "TrueHD");
        assert!(lossless("expanse-s02e01", 1), "DTS-HD MA");
        assert!(lossless("fireflies", 1), "FLAC");
        assert!(!lossless("green-mile", 2), "AC-3");
        assert!(!lossless("lantern", 1), "AAC");

        let Track::Audio(mut audio) = crate::testing::audio(0) else {
            unreachable!()
        };
        audio.common.codec = "pcm_s24le".to_owned();
        assert!(audio.is_lossless());
        audio.common.codec = "dts".to_owned();
        assert!(!audio.is_lossless(), "the DTS core alone is lossy");
    }

    #[test]
    fn rational_parses() {
        let cases: &[(&str, Option<(i64, i64)>)] = &[
            ("24000/1001", Some((24000, 1001))),
            ("1/1000", Some((1, 1000))),
            ("0/0", Some((0, 0))), // deliberately allowed; filtered at use sites
            ("24", Some((24, 1))),
            ("-1/2", Some((-1, 2))),
            ("", None),
            ("abc", None),
            ("1/", None),
            ("/2", None),
            ("1/2/3", None),
            (" 1/2", None),
            ("1.", None),
            (".", None),
            ("1/2.", None),
            ("1.2.3", None),
            ("2.-5", None),              // a sign after the point is not a digit
            ("1/-2.5", Some((10, -25))), // a sign before it is fine
            // a decimal on either side scales both, so the pair stays whole
            ("23.976", Some((23976, 1000))),
            ("1.5/2", Some((15, 20))),
            ("25/23.976", Some((25000, 23976))),
            ("-0.5", Some((-5, 10))),
            ("9223372036854775807.1", None), // the mantissa overflows
            ("1/0.0000000000000000001", None), // the scaling overflows
        ];

        for (input, expected) in cases {
            let got = input.parse::<Rational>().ok().map(|r| (r.num, r.den));
            assert_eq!(got, *expected, "input: {input:?}");
        }
    }

    #[test]
    fn tag_duration_parses() {
        let cases: &[(&str, Option<f64>)] = &[
            (
                "02:29:31.463000000",
                Some(2.0 * 3600.0 + 29.0 * 60.0 + 31.463),
            ),
            ("00:00:00.000000000", Some(0.0)),
            ("00:00:05", Some(5.0)),
            ("01:00:00.5", Some(3600.5)),
            ("100:00:00.000000000", Some(360_000.0)),
            ("", None),
            ("5.0", None),
            ("00:05", None),
            ("aa:bb:cc", None),
            ("00:00:00.00.00", None),
        ];

        for (input, expected) in cases {
            let got = input.parse::<TagDuration>().ok().map(|d| d.0);
            match (got, expected) {
                (Some(g), Some(e)) => {
                    assert!((g - e).abs() < 1e-6, "input: {input:?}, got {g}, want {e}")
                }
                (g, e) => assert_eq!(g.is_some(), e.is_some(), "input: {input:?}, got {g:?}"),
            }
        }
    }

    #[test]
    fn a_track_takes_l6_from_its_record_before_its_frames() {
        let Track::Video(mut video) = crate::testing::video(0) else {
            unreachable!()
        };
        assert_eq!(video.level6(), None);
        let sei = Hdr10Info {
            max_cll: Some(1114),
            max_fall: None,
            min_luminance: Some(0.005),
            max_luminance: Some(4000.0),
            mastering_primaries: None,
        };
        video.bitstream = Some(BitstreamInfo {
            hdr10: Some(sei),
            ..Default::default()
        });
        let peak = |video: &VideoTrack| video.level6().map(|l6| l6.max_display_mastering_luminance);
        assert_eq!(peak(&video), Some(4000));
        video.hdr10 = Some(Hdr10Info {
            max_luminance: Some(1000.0),
            ..sei
        });
        assert_eq!(peak(&video), Some(1000));
        // a record without the display's range defers to the frames
        video.hdr10 = Some(Hdr10Info {
            max_luminance: None,
            ..sei
        });
        assert_eq!(peak(&video), Some(4000));
        assert_eq!(video.partial_level6(), video.level6().unwrap());
        // a record with the range takes `level6` whole. `partial_level6`
        // takes the MaxCLL it leaves out from the frames
        video.hdr10 = Some(Hdr10Info {
            max_cll: None,
            ..sei
        });
        assert_eq!(video.level6().unwrap().max_content_light_level, 0);
        assert_eq!(video.partial_level6().max_content_light_level, 1114);

        // neither has the range: each known value comes from either
        video.hdr10 = Some(Hdr10Info {
            max_cll: None,
            max_fall: Some(400),
            min_luminance: None,
            max_luminance: None,
            mastering_primaries: None,
        });
        video.bitstream = Some(BitstreamInfo {
            hdr10: Some(Hdr10Info {
                max_luminance: None,
                ..sei
            }),
            ..Default::default()
        });
        assert_eq!(video.level6(), None);
        assert_eq!(
            video.partial_level6(),
            Level6 {
                max_display_mastering_luminance: 0,
                min_display_mastering_luminance: 50,
                max_content_light_level: 1114,
                max_frame_average_light_level: 400,
            }
        );
    }
}
