use serde::{Deserialize, Serialize};

use crate::ChapterShape;

/// What a Matroska file says of itself in Info, Tracks, Attachments and
/// Chapters
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Identity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writing_app: Option<String>,
    /// In file order
    pub tracks: Vec<TrackEntry>,
    /// In the order of their `place`
    pub attachments: Vec<AttachedFile>,
    /// `None` for a file without a chapter
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters: Option<ChapterShape>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_type: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// An ISO 639-2 code. An entry without one is English
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language_bcp47: Option<String>,
    pub flags: TrackFlags,
    /// Nanoseconds a frame lasts
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_duration: Option<u64>,
    /// In the order the file has them
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub content_encodings: Vec<ContentEncoding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<Video>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub block_addition_mappings: Vec<AdditionMapping>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_block_addition_id: Option<u64>,
}

/// The flags an entry sets. `None` for one it leaves out
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackFlags {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forced: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hearing_impaired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual_impaired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_descriptions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commentary: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentEncoding {
    pub order: u64,
    /// 1 for the frames, 2 for the CodecPrivate, 4 for the next encoding
    pub scope: u64,
    /// 0 for a compression, 1 for an encryption
    pub kind: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<ContentCompression>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentCompression {
    /// 0 for zlib, 3 for header stripping
    pub algorithm: u64,
    /// The bytes a header stripping took off each frame
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Video {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_unit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colour: Option<Colour>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Colour {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_coefficients: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits_per_channel: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma_subsampling_horz: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma_subsampling_vert: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cb_subsampling_horz: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cb_subsampling_vert: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma_siting_horz: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma_siting_vert: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer_characteristics: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primaries: Option<u64>,
    /// Nits
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cll: Option<u64>,
    /// Nits
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_fall: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mastering: Option<MasteringMetadata>,
}

/// Chromaticity coordinates are CIE 1931 x and y. Luminance is in nits
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MasteringMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_r_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_r_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_g_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_g_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_b_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_b_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub white_point_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub white_point_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub luminance_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub luminance_min: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdditionMapping {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id_type: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_data: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AttachedFile {
    /// The file's place among every AttachedFile, from 1. The places follow
    /// the order the Attachments elements were found in
    pub place: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The bytes of its data. `None` without data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}
