use std::fmt;

use crate::probe::{IvfFramesUntimed, Mp4Refusal, Unnumbered};

/// Why remuxkit's muxer reads nothing of a file of a job that writes a new
/// file. Each is written as a clause that says what the file is
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRefusal {
    /// No reader of remuxkit's takes the kind of file. `format` is ffprobe's
    /// long name of the file's format
    NoReader { format: Option<String> },
    /// remuxkit's MP4 reader reads none of the file's tracks. `reason` is
    /// the reader's own
    Mp4Unread { reason: String },
    /// The probe's read of the Matroska file's track entries stopped short
    MatroskaEntriesUnread,
    /// A bare H.264 stream that remuxkit's framer does not read
    BareH264(BareH264Refusal),
    /// A bare HEVC stream whose first RPU names a profile of Dolby Vision
    /// that the framer writes no record of
    BareHevcDolbyVision { profile: u8 },
    /// An IVF file that remuxkit's IVF reader does not read
    Ivf(IvfRefusal),
    /// A file of a kind that ffmpeg's pipe carries, but for one thing
    Piped(PipedFileRefusal),
}

/// Why remuxkit's framer does not read a bare H.264 stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareH264Refusal {
    /// The stream's head holds no SPS that reads
    SpsUnread,
    /// The first SPS allows pictures coded as fields
    FieldsAllowed,
    /// The first SPS counts picture order by a type the framer does not
    /// read
    PictureOrderType { order_type: u8 },
}

/// Why remuxkit's IVF reader does not read an IVF file of AV1, VP8 or VP9
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IvfRefusal {
    /// A file of AV1 whose first frame holds no sequence header
    NoSequenceHeader,
    /// The probe could not time the file's frames
    Untimed(IvfFramesUntimed),
    /// A frame, counted from 1, lies at or before the time of the frame
    /// ahead of it, and both show a picture
    FrameOutOfOrder { frame: u64 },
    /// A frame, counted from 1, lies at a time that does not fit 64 bits of
    /// nanoseconds, which is past 584 years
    FrameTimeTooLarge { frame: u64 },
    /// A file of VP8 or VP9 whose header states no picture size, and whose
    /// first frame is no key frame that states one
    SizeUnstated,
}

/// Why ffmpeg's pipe does not carry a file of a kind it carries. `kind`
/// names the kind of file: "a transport stream"
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipedFileRefusal {
    /// The enhancement layer of the file's Dolby Vision is a picture track
    /// of its own, as a UHD Blu-ray holds it
    EnhancementLayerTrack {
        kind: &'static str,
    },
    /// A picture track holds Dolby Vision RPUs whose record the file does
    /// not declare. Its first RPU names `profile`, which is no profile of
    /// one layer. `None` where it names none
    DolbyVisionWithoutRecord {
        kind: &'static str,
        profile: Option<u8>,
    },
    /// A WavPack file with a correction file beside it
    WavPackCorrectionFile,
    /// A WavPack file that ends with an ID3v1 tag
    WavPackId3v1,
    /// A FLAC file that ends with a tag whose length it does not state
    FlacEndTagUnsized,
    /// A FLAC file whose STREAMINFO states a sample rate of 0
    FlacRateUnstated,
    /// A bare TrueHD file with AC-3 frames among its access units
    TrueHdWithAc3,
    Ogg(OggRefusal),
    /// A bare MPEG-1 or MPEG-2 video stream, of `version`, that does not
    /// start with a sequence header and an I picture
    MpegVideoNotAtAnIPicture {
        version: u8,
    },
    /// The file starts before 0, at `millis`
    StartsBeforeZero {
        kind: &'static str,
        millis: i64,
    },
}

/// Why ffmpeg's pipe does not carry an Ogg file
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OggRefusal {
    /// The file holds more than one logical stream, side by side or one
    /// after another
    SeveralStreams,
    /// The probe could not read the file's pages
    PagesUnread,
    /// A page of the stream is missing
    MissingPage,
    /// A comment of the stream names a chapter
    ChapterComments,
    /// The Opus stream's header states no input sample rate
    OpusRateUnspecified,
    /// The file starts after 0
    StartsLate,
    /// The file starts before 0
    StartsEarly,
    /// The probe read no start of the file
    StartUnknown,
    /// The file's comments hold a cover picture
    CoverPicture,
    /// The LANGUAGE comment is no language code in lowercase
    LanguageNotACode { language: String },
}

/// Why the muxer does not take a track of a file that one of its readers
/// reads. Each is written as a clause that says what the track is
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackRefusal {
    /// A track of an MP4 file that remuxkit's MP4 reader does not serve
    Mp4(Mp4Refusal),
    /// A track of a Matroska file that the probe gives no TrackNumber
    Unnumbered(Unnumbered),
    /// A track of a file that ffmpeg's pipe carries, which the pipe does not
    /// carry
    Piped(PipedTrackRefusal),
}

/// Why ffmpeg's pipe does not carry a track of a file it carries. `codec`
/// is the track's codec in words, mostly ffprobe's long name of it. `kind`
/// names the kind of file
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipedTrackRefusal {
    /// A codec that the pipe was not tested with in that kind of file
    CodecNotCarried { codec: String, kind: &'static str },
    /// The track starts before 0, at `millis`
    StartsBeforeZero { millis: i64 },
    /// Sound whose frame length each frame's header states, where the probe
    /// could not read the first frame
    FirstFrameUnread { codec: String },
    /// Sound that does not start with a whole frame, in a kind of file
    /// whose read does not take such a start
    StartsInsideAFrame { kind: &'static str },
    /// A Blu-ray's LPCM that ffmpeg does not decode, of `bits` a sample
    BlurayLpcmUndecoded { bits: Option<u8> },
    /// Sound whose sample rate ffprobe gives as 0
    SampleRateUnknown,
    /// A picture whose width or height ffprobe gives as 0
    PictureSizeUnknown,
    /// A picture of an AVI file whose header does not read whole
    AviPicture(AviPictureRefusal),
}

/// Why the read of an AVI file does not take one of its pictures
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AviPictureRefusal {
    /// The file's header list does not read
    HeaderListUnread,
    /// The header list holds no stream of the picture
    NoStream,
    /// The stream's header states no picture
    NotAPicture,
    /// The stream's header states no frame rate, and the main header no
    /// frame period
    NoFrameRate,
    /// The stream format holds `bytes`, fewer than a BITMAPINFOHEADER
    FormatShort { bytes: u32 },
    /// H.264 whose first SPS counts picture order by type 1
    H264PictureOrderType1,
    /// H.264 whose first picture is coded as a field
    H264FirstPictureAField,
}

/// `millis` as seconds: `-0.120`
fn seconds(millis: i64) -> String {
    let sign = if millis < 0 { "-" } else { "" };
    let millis = millis.unsigned_abs();

    format!("{sign}{}.{:03}", millis / 1000, millis % 1000)
}

impl fmt::Display for FileRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileRefusal::NoReader {
                format: Some(format),
            } => write!(f, "remuxkit does not read its format ({format})"),
            FileRefusal::NoReader { format: None } => {
                write!(f, "remuxkit does not read its format")
            }
            FileRefusal::Mp4Unread { reason } => write!(f, "{}: {reason}", Mp4Refusal::FileUnread),
            FileRefusal::MatroskaEntriesUnread => {
                write!(
                    f,
                    "it is a Matroska file whose header does not read to its end"
                )
            }
            FileRefusal::BareH264(refusal) => refusal.fmt(f),
            FileRefusal::BareHevcDolbyVision { profile } => write!(
                f,
                "it is a bare HEVC stream with Dolby Vision of profile {profile}"
            ),
            FileRefusal::Ivf(refusal) => refusal.fmt(f),
            FileRefusal::Piped(refusal) => refusal.fmt(f),
        }
    }
}

impl fmt::Display for BareH264Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BareH264Refusal::SpsUnread => {
                write!(f, "it is a bare H.264 stream whose first SPS does not read")
            }
            BareH264Refusal::FieldsAllowed => {
                write!(
                    f,
                    "it is a bare H.264 stream that allows interlaced pictures"
                )
            }
            BareH264Refusal::PictureOrderType { order_type } => write!(
                f,
                "it is a bare H.264 stream that counts picture order by type {order_type}"
            ),
        }
    }
}

impl fmt::Display for IvfRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IvfRefusal::NoSequenceHeader => write!(
                f,
                "it is an IVF file of AV1 whose first frame holds no sequence header"
            ),
            IvfRefusal::Untimed(IvfFramesUntimed::NoFrameRate) => {
                write!(f, "it is an IVF file whose header states no frame rate")
            }
            IvfRefusal::Untimed(IvfFramesUntimed::NoWholeFrame) => {
                write!(f, "it is an IVF file that holds no whole frame")
            }
            IvfRefusal::FrameOutOfOrder { frame } => write!(
                f,
                "it is an IVF file whose frame {frame} lies at or before the time of the frame ahead of it, and both show a picture"
            ),
            IvfRefusal::FrameTimeTooLarge { frame } => write!(
                f,
                "it is an IVF file whose frame {frame} states a time too large to write"
            ),
            IvfRefusal::SizeUnstated => write!(
                f,
                "it is an IVF file whose header states no picture size, and whose first frame is no key frame that states one"
            ),
        }
    }
}

impl fmt::Display for PipedFileRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipedFileRefusal::EnhancementLayerTrack { kind } => write!(
                f,
                "it is {kind} whose Dolby Vision enhancement layer is a picture track of its own"
            ),
            PipedFileRefusal::DolbyVisionWithoutRecord {
                kind,
                profile: Some(profile),
            } => write!(
                f,
                "it is {kind} with Dolby Vision of profile {profile}, and no record of it"
            ),
            PipedFileRefusal::DolbyVisionWithoutRecord {
                kind,
                profile: None,
            } => write!(
                f,
                "it is {kind} with Dolby Vision of no profile that its first RPU names, and no record of it"
            ),
            PipedFileRefusal::WavPackCorrectionFile => {
                write!(f, "it is a WavPack file with a correction file beside it")
            }
            PipedFileRefusal::WavPackId3v1 => {
                write!(f, "it is a WavPack file that ends with an ID3v1 tag")
            }
            PipedFileRefusal::FlacEndTagUnsized => {
                write!(
                    f,
                    "it is a FLAC file that ends with a tag of no stated length"
                )
            }
            PipedFileRefusal::FlacRateUnstated => {
                write!(
                    f,
                    "it is a FLAC file whose header states a sample rate of 0"
                )
            }
            PipedFileRefusal::TrueHdWithAc3 => {
                write!(f, "it is a TrueHD file with AC-3 frames among its units")
            }
            PipedFileRefusal::Ogg(refusal) => refusal.fmt(f),
            PipedFileRefusal::MpegVideoNotAtAnIPicture { version } => write!(
                f,
                "it is a bare MPEG-{version} video stream that does not start with an I picture"
            ),
            PipedFileRefusal::StartsBeforeZero { kind, millis } => {
                write!(
                    f,
                    "it is {kind} that starts before 0, at {} s",
                    seconds(*millis)
                )
            }
        }
    }
}

impl fmt::Display for OggRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OggRefusal::SeveralStreams => write!(f, "it is an Ogg file of more than one stream"),
            OggRefusal::PagesUnread => write!(f, "it is an Ogg file whose pages do not read"),
            OggRefusal::MissingPage => write!(f, "it is an Ogg file with a page missing"),
            OggRefusal::ChapterComments => {
                write!(f, "it is an Ogg file whose comments name chapters")
            }
            OggRefusal::OpusRateUnspecified => {
                write!(f, "it is an Opus file whose header states no sample rate")
            }
            OggRefusal::StartsLate => write!(f, "it is an Ogg file that starts after 0"),
            OggRefusal::StartsEarly => write!(f, "it is an Ogg file that starts before 0"),
            OggRefusal::StartUnknown => write!(f, "it is an Ogg file whose start is not known"),
            OggRefusal::CoverPicture => write!(f, "it is an Ogg file with a cover picture"),
            OggRefusal::LanguageNotACode { language } => write!(
                f,
                "it is an Ogg file whose LANGUAGE comment, `{language}`, is no language code in lowercase"
            ),
        }
    }
}

impl fmt::Display for TrackRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrackRefusal::Mp4(refusal) => refusal.fmt(f),
            TrackRefusal::Unnumbered(Unnumbered::NoEntry) => {
                write!(f, "the file's header holds no entry of it that reads")
            }
            TrackRefusal::Unnumbered(Unnumbered::NoNumber) => {
                write!(f, "its entry in the file states no TrackNumber")
            }
            TrackRefusal::Unnumbered(Unnumbered::NumberRepeated { number }) => write!(
                f,
                "the file gives its TrackNumber, {number}, to an earlier track too"
            ),
            TrackRefusal::Unnumbered(Unnumbered::CodecDisagrees { codec_id }) => write!(
                f,
                "its entry names it `{codec_id}`, which is not the codec of its frames"
            ),
            TrackRefusal::Piped(refusal) => refusal.fmt(f),
        }
    }
}

impl fmt::Display for PipedTrackRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipedTrackRefusal::CodecNotCarried { codec, kind } => {
                write!(f, "it is {codec} in {kind}")
            }
            PipedTrackRefusal::StartsBeforeZero { millis } => {
                write!(f, "it starts before 0, at {} s", seconds(*millis))
            }
            PipedTrackRefusal::FirstFrameUnread { codec } => {
                write!(f, "it is {codec} whose first frame does not read")
            }
            PipedTrackRefusal::StartsInsideAFrame { kind } => {
                write!(f, "it is sound whose first frame is cut, in {kind}")
            }
            PipedTrackRefusal::BlurayLpcmUndecoded { bits: Some(bits) } => write!(
                f,
                "it is Blu-ray LPCM of {bits} bits, which ffmpeg does not decode"
            ),
            PipedTrackRefusal::BlurayLpcmUndecoded { bits: None } => write!(
                f,
                "it is Blu-ray LPCM of a sample size that ffmpeg does not decode"
            ),
            PipedTrackRefusal::SampleRateUnknown => {
                write!(f, "it is sound whose sample rate ffprobe does not find")
            }
            PipedTrackRefusal::PictureSizeUnknown => {
                write!(f, "it is a picture whose size ffprobe does not find")
            }
            PipedTrackRefusal::AviPicture(refusal) => refusal.fmt(f),
        }
    }
}

impl fmt::Display for AviPictureRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AviPictureRefusal::HeaderListUnread => write!(
                f,
                "it is a picture of an AVI file whose header list does not read"
            ),
            AviPictureRefusal::NoStream => write!(
                f,
                "it is a picture of which the AVI file's header lists no stream"
            ),
            AviPictureRefusal::NotAPicture => write!(
                f,
                "it is a picture that the AVI file's header does not state as one"
            ),
            AviPictureRefusal::NoFrameRate => {
                write!(f, "it is a picture whose AVI header states no frame rate")
            }
            AviPictureRefusal::FormatShort { bytes } => write!(
                f,
                "it is a picture whose AVI stream format holds {bytes} bytes, too few for a picture's header"
            ),
            AviPictureRefusal::H264PictureOrderType1 => write!(
                f,
                "it is H.264 in an AVI file that counts picture order by type 1"
            ),
            AviPictureRefusal::H264FirstPictureAField => write!(
                f,
                "it is H.264 in an AVI file whose first picture is coded as a field"
            ),
        }
    }
}

/// A file's refusal is written as its words
impl serde::Serialize for FileRefusal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A track's refusal is written as its words
impl serde::Serialize for TrackRefusal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
