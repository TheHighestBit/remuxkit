use super::colour_names::{matrix_name, primaries_name, transfer_name};
use super::{ColorInfo, Hdr10Info};

/// What a video stream's own headers code of its colour and of its static
/// HDR10 values. The probe reads them in the stream, beside ffprobe.
/// ffmpeg fills what they leave out from the container, in the frames it
/// decodes. So a decoded frame cannot show what only the container declares
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct CodedHeaders {
    /// The H.273 code of the colour primaries. `None` when the headers code
    /// no colour description
    pub primaries: Option<u8>,
    /// The H.273 code of the transfer characteristics. `None` when the
    /// headers code no colour description
    pub transfer: Option<u8>,
    /// The H.273 code of the matrix coefficients. `None` when the headers
    /// code no colour description
    pub matrix: Option<u8>,
    /// Whether the samples take the full range. `None` when the headers do
    /// not say
    pub full_range: Option<bool>,
    /// The chroma siting by ffmpeg's name, such as `topleft`. `None` when
    /// the headers declare none
    pub chroma_location: Option<&'static str>,
    /// The values of the SEI or the metadata OBUs of the first access unit.
    /// An HEVC track of a Matroska file adds the SEI of its configuration
    /// record. `None` without a mastering display and a light level
    pub hdr10: Option<Hdr10Info>,
}

impl CodedHeaders {
    /// The coded colour by ffmpeg's names, as ffprobe names a declared
    /// colour. A value the headers leave out is `None`
    pub fn colour_names(&self) -> ColorInfo {
        let name = |code: Option<u8>, name_of: fn(u64) -> Option<&'static str>| {
            code.and_then(|code| name_of(code.into()))
                .map(str::to_owned)
        };

        ColorInfo {
            primaries: name(self.primaries, primaries_name),
            transfer: name(self.transfer, transfer_name),
            matrix: name(self.matrix, matrix_name),
            range: (self.full_range).map(|full| if full { "pc" } else { "tv" }.to_owned()),
        }
    }
}

/// `values`, or `None` when they hold no value at all
pub(crate) fn some_values(values: Hdr10Info) -> Option<Hdr10Info> {
    (values != Hdr10Info::default()).then_some(values)
}
