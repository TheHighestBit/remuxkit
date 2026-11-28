use crate::ebml::{children, first_child, read_float, read_uint};
use crate::encoding::ContentEncoding;
use crate::{Error, id};

/// The fields of a TrackEntry that a writer of the track's frames reads
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTrack {
    pub number: u64,
    pub codec_id: String,
    /// As the entry holds it: under `encodings` in the entry of a file's
    /// own Tracks, and decoded in the entry a reader gives of a track whose
    /// encodings it undoes
    pub codec_private: Option<Vec<u8>>,
    /// The ContentEncodings the entry declares. A reader's entry of a
    /// track it decodes declares none
    pub encodings: Vec<ContentEncoding>,
    /// Nanoseconds
    pub default_duration: Option<u64>,
    /// Hz. Matroska's default is 8000
    pub sampling_frequency: f64,
    /// Matroska's default is 1
    pub channels: u64,
    pub bit_depth: Option<u64>,
    /// Pixels. 0 when the entry has no Video
    pub pixel_width: u64,
    pub pixel_height: u64,
    /// The ISO 639-2 code of Language
    pub language: Option<String>,
    pub language_bcp47: Option<String>,
}

impl Default for SourceTrack {
    fn default() -> SourceTrack {
        SourceTrack {
            number: 0,
            codec_id: String::new(),
            codec_private: None,
            encodings: Vec::new(),
            default_duration: None,
            sampling_frequency: 8000.0,
            channels: 1,
            bit_depth: None,
            pixel_width: 0,
            pixel_height: 0,
            language: None,
            language_bcp47: None,
        }
    }
}

impl SourceTrack {
    /// The fields of the TrackEntry whose data is `entry`
    pub fn from_entry(entry: &[u8]) -> Result<SourceTrack, Error> {
        let mut track = SourceTrack::default();
        for field in children(entry)? {
            match field.header.id {
                id::TRACK_NUMBER => track.number = read_uint(field.data)?,
                id::CODEC_ID => track.codec_id = string_value(field.data),
                id::CODEC_PRIVATE => track.codec_private = Some(field.data.to_vec()),
                id::CONTENT_ENCODINGS => {
                    track.encodings = ContentEncoding::read_all(field.data)?;
                }
                id::DEFAULT_DURATION => track.default_duration = Some(read_uint(field.data)?),
                id::LANGUAGE => track.language = Some(string_value(field.data)),
                id::LANGUAGE_BCP47 => track.language_bcp47 = Some(string_value(field.data)),
                id::AUDIO => {
                    for audio in children(field.data)? {
                        match audio.header.id {
                            id::SAMPLING_FREQUENCY => {
                                track.sampling_frequency = read_float(audio.data)?;
                            }
                            id::CHANNELS => track.channels = read_uint(audio.data)?,
                            id::BIT_DEPTH => track.bit_depth = Some(read_uint(audio.data)?),
                            _ => {}
                        }
                    }
                }
                id::VIDEO => {
                    let size = |id| -> Result<u64, Error> {
                        let found = first_child(field.data, id)?;
                        found.map_or(Ok(0), |child| read_uint(child.data))
                    };
                    track.pixel_width = size(id::PIXEL_WIDTH)?;
                    track.pixel_height = size(id::PIXEL_HEIGHT)?;
                }
                _ => {}
            }
        }

        Ok(track)
    }
}

/// A string element's value. A string may end in NULs
fn string_value(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);

    text.trim_end_matches('\0').to_owned()
}
