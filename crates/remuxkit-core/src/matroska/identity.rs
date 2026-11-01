use serde::{Deserialize, Serialize};

/// What a Matroska file says of itself in Info, Tracks and Attachments
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Identity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) writing_app: Option<String>,
    /// In file order
    pub(crate) tracks: Vec<TrackEntry>,
    /// In the order of their `place`
    pub(crate) attachments: Vec<AttachedFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TrackEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) uid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) track_type: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) codec_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// An ISO 639-2 code. An entry without one is English
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) language_bcp47: Option<String>,
    pub(crate) flags: TrackFlags,
    /// Nanoseconds a frame lasts
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) default_duration: Option<u64>,
    /// In the order the file has them
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) content_encodings: Vec<ContentEncoding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) video: Option<Video>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) block_addition_mappings: Vec<AdditionMapping>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_block_addition_id: Option<u64>,
}

/// The flags an entry sets. `None` for one it leaves out
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TrackFlags {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) forced: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hearing_impaired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) visual_impaired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text_descriptions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) original: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commentary: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ContentEncoding {
    pub(crate) order: u64,
    /// 1 for the frames, 2 for the CodecPrivate, 4 for the next encoding
    pub(crate) scope: u64,
    /// 0 for a compression, 1 for an encryption
    pub(crate) kind: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compression: Option<ContentCompression>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ContentCompression {
    /// 0 for zlib, 3 for header stripping
    pub(crate) algorithm: u64,
    /// The bytes a header stripping took off each frame
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) settings: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Video {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pixel_width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pixel_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) display_width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) display_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) display_unit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) colour: Option<Colour>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Colour {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matrix_coefficients: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bits_per_channel: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chroma_subsampling_horz: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chroma_subsampling_vert: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cb_subsampling_horz: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cb_subsampling_vert: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chroma_siting_horz: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chroma_siting_vert: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) range: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) transfer_characteristics: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primaries: Option<u64>,
    /// Nits
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_cll: Option<u64>,
    /// Nits
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_fall: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mastering: Option<MasteringMetadata>,
}

/// Chromaticity coordinates are CIE 1931 x and y. Luminance is in nits
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct MasteringMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primary_r_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primary_r_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primary_g_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primary_g_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primary_b_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) primary_b_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) white_point_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) white_point_y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) luminance_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) luminance_min: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AdditionMapping {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id_type: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) extra_data: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AttachedFile {
    /// The file's place among every AttachedFile, from 1. The places follow
    /// the order the Attachments elements were found in
    pub(crate) place: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) uid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    /// The bytes of its data. `None` without data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) size: Option<u64>,
}
