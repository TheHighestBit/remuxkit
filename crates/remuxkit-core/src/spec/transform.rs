use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use super::{
    FelUse, HdrMetadataFiles, TrackRef, VideoEncode, bakes_fel, default_fel_use, validate,
};
use crate::probe::{
    ColorInfo, ContainerInfo, DvProfile, Enhancement, HdrMetadataFile, MediaInfo, RpuInfo,
    SpatialAudio, TrackHeader, TrackKind, VideoTrack,
};
pub use crate::probe::{Level6, Rational};

/// What transformation operations to apply to a track
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackTransform {
    pub track: TrackRef,
    pub intents: Intents,
}

/// Separated by track kind because the operations are very different
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intents {
    Video(VideoIntents),
    Audio(AudioIntents),
    Subtitle(SubtitleIntents),
}

impl Intents {
    /// The set of a track of `kind` that asks for nothing yet
    pub fn of(kind: TrackKind) -> Intents {
        match kind {
            TrackKind::Video => Intents::Video(VideoIntents::default()),
            TrackKind::Audio => Intents::Audio(AudioIntents::default()),
            TrackKind::Subtitle => Intents::Subtitle(SubtitleIntents::default()),
        }
    }

    pub fn kind(&self) -> TrackKind {
        match self {
            Intents::Video(_) => TrackKind::Video,
            Intents::Audio(_) => TrackKind::Audio,
            Intents::Subtitle(_) => TrackKind::Subtitle,
        }
    }

    /// Whether no field asks for anything
    pub fn is_empty(&self) -> bool {
        match self {
            Intents::Video(video) => {
                video.dolby_vision.is_none() && video.hdr10plus.is_none() && video.encode.is_none()
            }
            Intents::Audio(audio) => audio.sync.is_none() && audio.encode.is_none(),
            Intents::Subtitle(subtitle) => subtitle.sync.is_none(),
        }
    }

    /// The video set, when the track is a video track
    pub fn video(&self) -> Option<&VideoIntents> {
        match self {
            Intents::Video(video) => Some(video),
            Intents::Audio(_) | Intents::Subtitle(_) => None,
        }
    }

    /// The encode the set asks for, of an audio or a video track
    pub fn encode(&self) -> Option<Encode> {
        match self {
            Intents::Audio(audio) => audio.encode.map(Encode::Audio),
            Intents::Video(video) => video.encode.map(Encode::Video),
            Intents::Subtitle(_) => None,
        }
    }

    /// The encode the set asks for, when the track is an audio track
    pub fn audio_encode(&self) -> Option<AudioEncode> {
        match self {
            Intents::Audio(audio) => audio.encode,
            Intents::Video(_) | Intents::Subtitle(_) => None,
        }
    }

    /// The encode the set asks for, when the track is a video track
    pub fn video_encode(&self) -> Option<VideoEncode> {
        self.video().and_then(|video| video.encode)
    }

    /// The timestamp correction the set asks for, whatever the kind.
    /// Every kind that can be synced answers here, so nothing downstream
    /// has to know which one it is
    pub fn sync(&self) -> Option<TrackSync> {
        match self {
            Intents::Video(_) => None,
            Intents::Audio(audio) => audio.sync,
            Intents::Subtitle(subtitle) => subtitle.sync,
        }
    }

    /// The set with its audio encode replaced, the rest as it was. A set
    /// of another kind comes back unchanged
    pub fn with_audio_encode(self, encode: Option<AudioEncode>) -> Intents {
        match self {
            Intents::Audio(audio) => Intents::Audio(AudioIntents { encode, ..audio }),
            Intents::Video(_) | Intents::Subtitle(_) => self,
        }
    }

    /// The set without its encode, the rest as it was
    pub fn without_encode(self) -> Intents {
        match self {
            Intents::Audio(audio) => Intents::Audio(AudioIntents {
                encode: None,
                ..audio
            }),
            Intents::Video(video) => Intents::Video(VideoIntents {
                encode: None,
                ..video
            }),
            Intents::Subtitle(_) => self,
        }
    }

    /// The set with its sync replaced, the rest as it was. Video is never
    /// synced, so a video set comes back unchanged
    pub fn with_sync(self, sync: Option<TrackSync>) -> Intents {
        match self {
            Intents::Video(_) => self,
            Intents::Audio(mut audio) => {
                audio.sync = sync;
                Intents::Audio(audio)
            }
            Intents::Subtitle(mut subtitle) => {
                subtitle.sync = sync;
                Intents::Subtitle(subtitle)
            }
        }
    }
}

/// The encode a set of intents asks for, of an audio or a video track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encode {
    Audio(AudioEncode),
    Video(VideoEncode),
}

impl Encode {
    /// The Matroska codec id of the encoded track
    pub fn codec_id(self) -> &'static str {
        match self {
            Encode::Audio(encode) => encode.codec.codec_id(),
            Encode::Video(encode) => encode.codec.codec_id(),
        }
    }

    /// The name ffprobe reports the encoded track by
    pub fn probe_name(self) -> &'static str {
        match self {
            Encode::Audio(encode) => encode.codec.probe_name(),
            Encode::Video(encode) => encode.codec.probe_name(),
        }
    }
}

/// A set: each field is one intent, at most once, in no order
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioIntents {
    /// A shift only: see [`TrackSync::can_stretch`]
    #[serde(default)]
    pub sync: Option<TrackSync>,
    #[serde(default)]
    pub encode: Option<AudioEncode>,
}

/// The track encoded anew by ffmpeg
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioEncode {
    pub codec: AudioCodec,
    /// Kilobits per second. A lossy codec needs one, a lossless one takes
    /// none
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    /// Fewer channels than the track has. `None` keeps them, or keeps the
    /// most the encoder writes
    #[serde(default)]
    pub downmix: Option<Downmix>,
}

impl AudioEncode {
    /// The downmix a track of `channels` is encoded through. Without one, a
    /// track with more channels than the  encoder writes is mixed to 5.1
    pub fn downmix_for(&self, channels: Option<u32>) -> Option<Downmix> {
        let own = Downmix::Surround51;
        let most = self.codec.max_channels();
        let over = most == own.channels() && channels.is_some_and(|n| n > most);

        self.downmix.or(over.then_some(own))
    }

    /// The channels an encode of a track of `channels` has
    pub fn encoded_channels(&self, channels: Option<u32>) -> Option<u32> {
        let asked = self.downmix.map(Downmix::channels);
        let kept = match (asked, channels) {
            (Some(asked), Some(channels)) => Some(asked.min(channels)),
            (asked, channels) => asked.or(channels),
        };

        kept.map(|kept| kept.min(self.codec.max_channels()))
    }
}

/// An encode's rate as the plan and the pickers show it: `640 kbps`
pub fn kbps_label(kbps: u32) -> String {
    format!("{kbps} kbps")
}

/// An encode's quality setting as the plan and the row show it, such as
/// `crf 18` or `cq 22`. The word is the encoder's own
pub fn quality_label(encode: &VideoEncode) -> String {
    let word = encode.encoder.quality_scale(encode.codec).word;

    format!("{} {}", word.to_lowercase(), encode.quality)
}

/// The channels an encode mixes its track down to
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Downmix {
    Stereo,
    Surround51,
}

impl Downmix {
    pub const ALL: [Downmix; 2] = [Downmix::Stereo, Downmix::Surround51];

    pub fn channels(self) -> u32 {
        match self {
            Downmix::Stereo => 2,
            Downmix::Surround51 => 6,
        }
    }

    /// ffmpeg's name for the layout the mix comes out in
    pub fn layout(self) -> &'static str {
        match self {
            Downmix::Stereo => "stereo",
            Downmix::Surround51 => "5.1",
        }
    }
}

impl std::fmt::Display for Downmix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Downmix::Stereo => "2.0",
            Downmix::Surround51 => "5.1",
        })
    }
}

/// The layout ffmpeg takes a track of `channels` to have when its
/// container names none
pub fn default_layout(channels: u32) -> Option<&'static str> {
    match channels {
        1 => Some("mono"),
        2 => Some("stereo"),
        3 => Some("2.1"),
        4 => Some("4.0"),
        5 => Some("5.0"),
        6 => Some("5.1"),
        7 => Some("6.1"),
        8 => Some("7.1"),
        _ => None,
    }
}

/// What an audio track can be encoded to
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Flac,
    Opus,
    Aac,
    Eac3,
    Ac3,
}

/// Every rate AC-3 is written at, in kbps
const AC3_RATES: [u32; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// The sample rates ffmpeg's AC-3 and E-AC-3 encoders write at. ffmpeg
/// resamples any other rate to the nearest of these
const AC3_SAMPLE_RATES: [u32; 3] = [48_000, 44_100, 32_000];

/// The layouts ffmpeg's AC-3 and E-AC-3 encoders list
const AC3_LAYOUTS: [&str; 14] = [
    "mono",
    "stereo",
    "2.1",
    "3.0",
    "3.0(back)",
    "3.1",
    "4.0",
    "quad",
    "quad(side)",
    "4.1",
    "5.0",
    "5.0(side)",
    "5.1",
    "5.1(side)",
];

impl AudioCodec {
    pub const ALL: [AudioCodec; 5] = [
        AudioCodec::Flac,
        AudioCodec::Opus,
        AudioCodec::Aac,
        AudioCodec::Eac3,
        AudioCodec::Ac3,
    ];

    /// Whether every sample comes out as it went in, so no bitrate applies
    pub fn is_lossless(self) -> bool {
        self == AudioCodec::Flac
    }

    /// The name ffprobe reports a track of the codec by
    pub fn probe_name(self) -> &'static str {
        match self {
            AudioCodec::Flac => "flac",
            AudioCodec::Opus => "opus",
            AudioCodec::Aac => "aac",
            AudioCodec::Eac3 => "eac3",
            AudioCodec::Ac3 => "ac3",
        }
    }

    /// ffmpeg's encoder for the codec
    pub fn encoder(self) -> &'static str {
        match self {
            AudioCodec::Flac => "flac",
            AudioCodec::Opus => "libopus",
            AudioCodec::Aac => "aac",
            AudioCodec::Eac3 => "eac3",
            AudioCodec::Ac3 => "ac3",
        }
    }

    /// The Matroska codec id of a track of the codec
    pub fn codec_id(self) -> &'static str {
        match self {
            AudioCodec::Flac => "A_FLAC",
            AudioCodec::Opus => "A_OPUS",
            AudioCodec::Aac => "A_AAC",
            AudioCodec::Eac3 => "A_EAC3",
            AudioCodec::Ac3 => "A_AC3",
        }
    }

    /// The most channels an encode to the codec has. A track with more is
    /// downmixed to fit. E-AC-3 carries 7.1, but ffmpeg writes 5.1 at
    /// most. AAC stops at 5.1 because its 7.1 is ambiguous. The standard
    /// defines it as front-wide 7.1, and ffprobe reads it as 7.1
    pub fn max_channels(self) -> u32 {
        match self {
            AudioCodec::Aac | AudioCodec::Eac3 | AudioCodec::Ac3 => 6,
            AudioCodec::Flac | AudioCodec::Opus => 8,
        }
    }

    /// The rates a track of `channels` at `sample_rate` Hz is written at.
    /// `None` for a lossless codec
    pub fn rates(self, channels: u32, sample_rate: u32) -> Option<Rates> {
        let channels = channels.clamp(1, self.max_channels());
        match self {
            AudioCodec::Flac => None,
            // libopus refuses more than 256 kbps a channel
            AudioCodec::Opus => Some(Rates::Range(6 * channels..=256 * channels)),
            // the encoder writes more than it is asked below 16 kbps a
            // channel, and less above 170. The LFE of 5.1 takes next to
            // nothing, so the sixth channel adds no rate
            AudioCodec::Aac => Some(Rates::Range(16 * channels..=170 * channels.min(5))),
            // AC-3 and E-AC-3 fail mid-run on a rate too low for the audio.
            // 32 kbps a channel is well above where they do
            AudioCodec::Eac3 => {
                let written = AC3_SAMPLE_RATES
                    .into_iter()
                    .min_by_key(|rate| rate.abs_diff(sample_rate))
                    .expect("the encoders write at three rates");

                // an E-AC-3 frame holds 4096 bytes at most and 256 samples
                // at least. That is 6144 kbps at 48 kHz
                Some(Rates::Range(32 * channels..=written * 128 / 1000))
            }
            AudioCodec::Ac3 => {
                let enough = AC3_RATES.partition_point(|rate| *rate < 32 * channels);
                Some(Rates::Table(&AC3_RATES[enough..]))
            }
        }
    }

    /// What the encoder does with a decoded `layout`
    pub fn takes(self, layout: &str) -> Takes {
        match (self, layout) {
            (AudioCodec::Flac, _) => Takes::Direct,
            (AudioCodec::Eac3 | AudioCodec::Ac3, _) if AC3_LAYOUTS.contains(&layout) => {
                Takes::Direct
            }
            // the layouts libopus has a channel mapping for
            (
                AudioCodec::Opus,
                "mono" | "stereo" | "3.0" | "quad" | "5.0" | "5.1" | "6.1" | "7.1",
            ) => Takes::Direct,
            // the layouts AAC has a channel configuration for. The encoder
            // writes any other with a program config element. An ADTS file
            // extracted from such a track does not decode
            (AudioCodec::Aac, "mono" | "stereo" | "3.0" | "4.0" | "5.0" | "5.1") => Takes::Direct,
            (AudioCodec::Opus, "quad(side)") => Takes::Relabel("quad"),
            (AudioCodec::Opus | AudioCodec::Aac, "5.0(side)") => Takes::Relabel("5.0"),
            (AudioCodec::Opus | AudioCodec::Aac, "5.1(side)") => Takes::Relabel("5.1"),
            _ => Takes::Refused,
        }
    }
}

/// The kbps an encoder writes at
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Rates {
    /// Exactly these, in rising order: AC-3's table
    Table(&'static [u32]),
    /// Anything in the range
    Range(RangeInclusive<u32>),
}

impl Rates {
    pub fn contains(&self, kbps: u32) -> bool {
        match self {
            Rates::Table(rates) => rates.contains(&kbps),
            Rates::Range(range) => range.contains(&kbps),
        }
    }
}

/// `192, 224 or 256 kbps` for a table, and `12 to 512 kbps` for a range
impl std::fmt::Display for Rates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rates::Table(rates) => {
                let (last, rest) = rates.split_last().ok_or(std::fmt::Error)?;
                let rest: Vec<String> = rest.iter().map(u32::to_string).collect();
                if rest.is_empty() {
                    write!(f, "{last} kbps")
                } else {
                    write!(f, "{} or {last} kbps", rest.join(", "))
                }
            }
            Rates::Range(range) => write!(f, "{} to {} kbps", range.start(), range.end()),
        }
    }
}

/// What an encoder does with a decoded layout
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    /// As it is
    Direct,
    /// Relabelled first, without mixing: 5.1(side) as 5.1
    Relabel(&'static str),
    /// Moved or refused by the encoder
    Refused,
}

impl std::fmt::Display for AudioCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AudioCodec::Flac => "FLAC",
            AudioCodec::Opus => "Opus",
            AudioCodec::Aac => "AAC",
            AudioCodec::Eac3 => "E-AC-3",
            AudioCodec::Ac3 => "AC-3",
        })
    }
}

/// A set: each field is one intent, at most once, in no order
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubtitleIntents {
    #[serde(default)]
    pub sync: Option<TrackSync>,
    // TODO: convert between text formats also maybe?
}

/// A correction to a track's timestamps, applied by the muxer as it
/// writes the output: the stretch multiplies, then the shift moves.
/// Not applicable to a video track.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackSync {
    /// Milliseconds, negative to start earlier
    #[serde(default)]
    pub shift_ms: i64,
    /// Multiplies every timestamp, for a linear drift; `None` is 1.
    /// `25/23.976` fits a 25 fps subtitle to a 23.976 fps video
    #[serde(default)]
    pub stretch: Option<Rational>,
}

impl TrackSync {
    /// Whether a track of `kind` can be stretched. A subtitle's cues are
    /// only timestamps, but audio plays its samples at their own rate: a
    /// stretch would move its timestamps and leave its sound as it was
    pub fn can_stretch(kind: TrackKind) -> bool {
        kind == TrackKind::Subtitle
    }

    /// Whether the correction would move nothing: no shift and no stretch
    pub fn asks_nothing(&self) -> bool {
        self.shift_ms == 0 && self.stretch.is_none()
    }

    /// Whether the stretch is a ratio that can be multiplied by: both
    /// halves positive, and between 1/10 and 10. A drift between two frame
    /// rates is far smaller
    pub fn stretch_is_valid(&self) -> bool {
        self.stretch.is_none_or(|r| {
            let (num, den) = (i128::from(r.num), i128::from(r.den));
            num > 0 && den > 0 && num <= 10 * den && den <= 10 * num
        })
    }
}

/// `+250 ms`, `-1500 ms × 25000/23976`, or `× 25000/23976` when the
/// stretch moves the timestamps alone, in mkvmerge's own `d,o/p` order.
/// `0 ms` when nothing moves, so the text is never blank
impl std::fmt::Display for TrackSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.shift_ms, self.stretch) {
            (0, None) => f.write_str("0 ms"),
            (0, Some(stretch)) => write!(f, "× {stretch}"),
            (shift, None) => write!(f, "{shift:+} ms"),
            (shift, Some(stretch)) => write!(f, "{shift:+} ms × {stretch}"),
        }
    }
}

/// A set: each field is one intent, at most once, in no order
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VideoIntents {
    #[serde(default)]
    pub dolby_vision: Option<DolbyVision>,
    #[serde(default)]
    pub hdr10plus: Option<Hdr10Plus>,
    #[serde(default)]
    pub encode: Option<VideoEncode>,
}

impl VideoIntents {
    /// The RPU file the set reads
    pub fn rpu_file(&self) -> Option<&Path> {
        match &self.dolby_vision.as_ref()?.source {
            RpuSource::File(path) => Some(path),
            RpuSource::Track
            | RpuSource::Hdr10Plus { .. }
            | RpuSource::MeasuredHdr10Plus { .. } => None,
        }
    }

    /// The HDR10+ JSON the RPUs are generated from, when one is picked
    pub fn generate_file(&self) -> Option<&Path> {
        match &self.dolby_vision.as_ref()?.source {
            RpuSource::Hdr10Plus { file, .. } => file.as_deref(),
            RpuSource::Track | RpuSource::File(_) | RpuSource::MeasuredHdr10Plus { .. } => None,
        }
    }

    /// The HDR10+ JSON written in place of the track's metadata, when one
    /// is picked
    pub fn hdr10plus_file(&self) -> Option<&Path> {
        self.hdr10plus.as_ref().and_then(Hdr10Plus::file)
    }
}

/// One pass over the RPUs. The source says where they come from and the
/// target what the track becomes
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DolbyVision {
    #[serde(default)]
    pub source: RpuSource,
    #[serde(default)]
    pub target: DvTarget,
    #[serde(default)]
    pub active_area: Option<ActiveArea>,
    #[serde(default)]
    pub level6: Option<Level6>,
    #[serde(default)]
    pub cm_version: Option<CmVersion>,
}

impl DolbyVision {
    /// Whether the pass would change nothing: the track's own RPUs kept
    /// with no edit
    pub fn asks_nothing(&self) -> bool {
        self.source == RpuSource::Track
            && self.target == DvTarget::Keep
            && self.active_area.is_none()
            && self.level6.is_none()
            && self.cm_version.is_none()
    }

    /// Whether a field besides the target is set
    pub fn has_edit(&self) -> bool {
        self.active_area.is_some() || self.level6.is_some() || self.cm_version.is_some()
    }
}

/// Where the RPUs the pass writes come from. The target and the edits
/// apply to them whichever it is
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpuSource {
    /// The track's own
    #[default]
    Track,
    /// One RPU per frame in display order. The track's own RPUs and
    /// enhancement layer are dropped
    File(PathBuf),
    /// Generated from HDR10+ metadata, one shot per scene. The metadata
    /// is the track's own, or `file` when one is given
    #[serde(rename = "hdr10plus")]
    Hdr10Plus {
        #[serde(default)]
        peak: PeakSource,
        #[serde(default)]
        file: Option<PathBuf>,
    },
    /// Generated from HDR10+ measured from the decoded picture, one shot
    /// per measured scene
    #[serde(rename = "measured_hdr10plus")]
    MeasuredHdr10Plus {
        #[serde(default = "measurement_peak")]
        peak: PeakSource,
    },
}

impl RpuSource {
    /// The HDR metadata file the RPUs are made from: an RPU file, or the
    /// HDR10+ JSON they are generated from
    pub fn file(&self) -> Option<&Path> {
        match self {
            RpuSource::Track | RpuSource::MeasuredHdr10Plus { .. } => None,
            RpuSource::File(path) => Some(path),
            RpuSource::Hdr10Plus { file, .. } => file.as_deref(),
        }
    }
}

/// What gives a generated shot its maximum brightness. All but
/// `BrightestBlock` are HDR10+ values, as dovi_tool's
/// `--hdr10plus-peak-source` names them
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeakSource {
    /// The brightest measurement of the frame's brightness distribution
    #[default]
    Histogram,
    /// The distribution's last measurement, usually its 99.98% percentile
    Histogram99,
    /// The brightest of the frame's three MaxSCL components
    MaxScl,
    /// The three MaxSCL components as one BT.2020 luminance
    MaxSclLuminance,
    /// The scene's largest block mean of the pixels' largest of R', G' and
    /// B', in PQ. A block's side is about 1/960 of the picture's width. Only
    /// a measurement has it
    BrightestBlock,
}

impl PeakSource {
    pub const ALL: [PeakSource; 5] = [
        PeakSource::Histogram,
        PeakSource::Histogram99,
        PeakSource::MaxScl,
        PeakSource::MaxSclLuminance,
        PeakSource::BrightestBlock,
    ];

    /// The peak of RPUs generated from measured HDR10+ when none is
    /// picked. On two Dolby Vision discs its median distance from the
    /// disc's own L1 maximum was within 20 PQ codes
    pub const MEASUREMENT_DEFAULT: PeakSource = PeakSource::BrightestBlock;

    /// Whether only RPUs generated from a measurement can take the peak
    pub fn needs_measurement(self) -> bool {
        self == PeakSource::BrightestBlock
    }
}

/// The peak of a measured source that names none
fn measurement_peak() -> PeakSource {
    PeakSource::MEASUREMENT_DEFAULT
}

/// The CLI's names. The HDR10+ values take dovi_tool's names
impl std::fmt::Display for PeakSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PeakSource::Histogram => "histogram",
            PeakSource::Histogram99 => "histogram99",
            PeakSource::MaxScl => "max-scl",
            PeakSource::MaxSclLuminance => "max-scl-luminance",
            PeakSource::BrightestBlock => "brightest-block",
        })
    }
}

/// The profile the track comes out as
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DvTarget {
    /// The RPU rewritten as it is. The edits alone change it
    #[default]
    Keep,
    /// Profile 7 or 5 to 8.1: the base layer with a converted RPU, the
    /// enhancement layer discarded. dovi_tool modes 2 and 3
    Profile81,
    /// Profile 7 or 8 to 8.1 with the mapping kept. dovi_tool mode 5
    Profile81Mapped,
    /// Profile 7 FEL to MEL: the enhancement layer stays, emptied.
    /// dovi_tool mode 1
    Mel,
    /// Profile 7 or 8 to 8.4, for an HLG base layer. dovi_tool mode 4
    Profile84,
    /// No Dolby Vision: the RPUs and the enhancement layer dropped, the
    /// HDR10 base layer alone. dovi_tool `remove`
    Removed,
}

impl DvTarget {
    pub const ALL: [DvTarget; 6] = [
        DvTarget::Profile81,
        DvTarget::Profile81Mapped,
        DvTarget::Mel,
        DvTarget::Profile84,
        DvTarget::Removed,
        DvTarget::Keep,
    ];

    /// The profile a track of `from` comes out as. `None` for `Removed`
    pub fn profile(self, from: DvProfile) -> Option<DvProfile> {
        match self {
            DvTarget::Keep => Some(from),
            DvTarget::Profile81 | DvTarget::Profile81Mapped => Some(DvProfile::P8 { compat_id: 1 }),
            DvTarget::Mel => Some(DvProfile::P7),
            DvTarget::Profile84 => Some(DvProfile::P8 { compat_id: 4 }),
            DvTarget::Removed => None,
        }
    }

    /// The enhancement layer a track with `from` comes out with
    pub fn enhancement(self, from: Option<Enhancement>) -> Option<Enhancement> {
        match self {
            DvTarget::Keep => from,
            DvTarget::Mel => Some(Enhancement::Mel),
            DvTarget::Profile81
            | DvTarget::Profile81Mapped
            | DvTarget::Profile84
            | DvTarget::Removed => None,
        }
    }
}

impl std::fmt::Display for DvTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DvTarget::Keep => "keep",
            DvTarget::Profile81 => "P8.1",
            DvTarget::Profile81Mapped => "P8.1 mapped",
            DvTarget::Mel => "P7 MEL",
            DvTarget::Profile84 => "P8.4",
            DvTarget::Removed => "none",
        })
    }
}

/// The L5 letterbox offsets
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveArea {
    /// All offsets zero: the picture fills the frame. dovi_tool `--crop`
    Crop,
    /// Offsets in pixels of the coded frame, for every frame
    Offsets {
        left: u16,
        right: u16,
        top: u16,
        bottom: u16,
    },
}

impl ActiveArea {
    /// Left, right, top, bottom
    pub fn offsets(self) -> [u16; 4] {
        match self {
            ActiveArea::Crop => [0; 4],
            ActiveArea::Offsets {
                left,
                right,
                top,
                bottom,
            } => [left, right, top, bottom],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CmVersion {
    /// The CM v4.0 blocks removed: L3, L8, L9, L10, L11 and L254. The
    /// editor's `remove_cmv4`
    V29,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hdr10Plus {
    /// The ST 2094-40 SEI messages dropped. dovi_tool `--drop-hdr10plus`
    Drop,
    /// One metadata entry per frame in display order. The track's own
    /// messages are removed
    File(PathBuf),
    /// Measured from the decoded picture, one entry per frame in display
    /// order. The track's own messages are removed
    Measured,
}

impl Hdr10Plus {
    /// The file the metadata is taken from, when it comes from one
    pub fn file(&self) -> Option<&Path> {
        match self {
            Hdr10Plus::Drop | Hdr10Plus::Measured => None,
            Hdr10Plus::File(path) => Some(path),
        }
    }
}

/// A transform the probe allows for a track, with what it can produce
#[derive(Debug, Clone, PartialEq)]
pub enum Offer {
    /// The track can carry Dolby Vision
    DolbyVision {
        /// What the track is now; `None` without Dolby Vision
        from: Option<DvProfile>,
        enhancement: Option<Enhancement>,
        /// The targets for the track's own RPUs
        targets: Vec<DvTarget>,
        /// If the RPUs can be generated from already exisiting HDR10+
        /// metadata or the video is PQ and a JSON can be picked
        generate: bool,
        /// The L5 offsets of the first RPU
        active_area: Option<[u16; 4]>,
        level6: Option<Level6>,
        /// Whether the RPU is CM v4.0, so `CmVersion::V29` has blocks to remove
        cm_v40: bool,
        /// Whether RPUs can be generated from HDR10+ measured from the
        /// picture
        measurable: bool,
    },
    /// The track can carry ST 2094-40 metadata
    Hdr10Plus {
        /// Whether the track's frames carry ST 2094-40 metadata now
        present: bool,
        /// Whether the picture can be measured for HDR10+
        measurable: bool,
    },
    /// A subtitle, which mkvmerge shifts and stretches as it writes it
    /// An audio or subtitle track, which mkvmerge shifts as it writes it,
    /// and stretches when it is a subtitle
    TrackSync { kind: TrackKind },
    /// An audio track, which ffmpeg encodes anew, as it is now
    AudioEncode {
        codec: String,
        channels: Option<u32>,
        sample_rate: Option<u32>,
        spatial: SpatialAudio,
    },
    /// A video track, which ffmpeg encodes anew, as it is now. The width
    /// and the height are of the picture as the container shows it
    VideoEncode {
        codec: String,
        width: u32,
        height: u32,
        pix_fmt: Option<String>,
        interlaced: bool,
        /// What the encode starts from when its `fel` is `None`. `None`
        /// for a track without both layers of a bake
        fel_default: Option<FelUse>,
    },
}

impl Offer {
    /// Whether the transform means the same on every track of its class,
    /// so one edit can set it on all of them. A sync does; a Dolby Vision
    /// or HDR10+ edit depends on what each track carries
    pub fn class_wide(&self) -> bool {
        matches!(self, Offer::TrackSync { .. })
    }
}

/// The transforms one edit can set on all of `tracks` alike: the
/// class-wide offers every one of them has. None for no tracks
pub fn class_offers(tracks: &[TrackRef], probes: &[MediaInfo]) -> Vec<Offer> {
    let mut each = tracks.iter().map(|&track| {
        probes
            .get(track.source)
            .map_or_else(Vec::new, |probe| offers(track, probe))
    });
    let Some(first) = each.next() else {
        return Vec::new();
    };

    let mut shared: Vec<Offer> = first.into_iter().filter(Offer::class_wide).collect();
    for offered in each {
        shared.retain(|offer| offered.contains(offer));
    }
    shared
}

/// The transforms the probe allows for `track`, one per intent, in the
/// order the pane lists them
pub fn offers(track: TrackRef, probe: &MediaInfo) -> Vec<Offer> {
    if let Some(audio) = probe.audio(track.id) {
        return vec![
            Offer::AudioEncode {
                codec: audio.common.codec.clone(),
                channels: audio.channels,
                sample_rate: audio.sample_rate,
                spatial: audio.spatial.clone(),
            },
            Offer::TrackSync {
                kind: TrackKind::Audio,
            },
        ];
    }
    if let Some((kind @ TrackKind::Subtitle, _)) = probe.track(track.id) {
        return vec![Offer::TrackSync { kind }];
    }

    let container = &probe.container;
    let Some(video) = probe.video(track.id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if container.is_matroska() || container.is_mp4() {
        let (width, height) = video.shown_size();
        out.push(Offer::VideoEncode {
            codec: video.common.codec.clone(),
            width,
            height,
            pix_fmt: video.pix_fmt.clone(),
            interlaced: is_interlaced(video),
            fel_default: default_fel_use(video, container),
        });
    }
    // the pass reads HEVC, and only out of these two containers
    if (!container.is_matroska() && !container.is_hevc_stream()) || !is_hevc(video) {
        return out;
    }

    // the track's own RPUs
    let own = video
        .rpu
        .filter(|_| validate::dolby_vision_blocker(track, probe).is_none());
    let hdr10plus = has_hdr10plus(video);
    let (pq, hlg) = (is_pq(video), is_hlg(video));
    let measurable = pq && validate::measure_blocker(video).is_none();

    // a file replaces the RPUs of any PQ or HLG picture
    if own.is_some() || pq || hlg {
        out.push(Offer::DolbyVision {
            from: video.hdr.dolby_vision_profile(),
            enhancement: own.and_then(|rpu| rpu.enhancement),
            targets: own.map_or_else(Vec::new, |_| track_targets(video)),
            // the frames' own metadata, or a JSON picked for it
            generate: hdr10plus || pq,
            active_area: own.and_then(|rpu| rpu.active_area),
            level6: own.and_then(|rpu| rpu.level6),
            cm_v40: own.is_some_and(|rpu| rpu.dm_version == 2),
            measurable,
        });
    }
    if pq || hdr10plus {
        out.push(Offer::Hdr10Plus {
            present: hdr10plus,
            measurable,
        });
    }

    out
}

/// Whether the track is HEVC, the one codec the conversion reads.
/// ffprobe's codec name answers, and so does the container's codec id
pub(super) fn is_hevc(video: &VideoTrack) -> bool {
    video.common.codec == "hevc" || video.common.codec_id.as_deref() == Some("V_MPEGH/ISO/HEVC")
}

/// Whether the frames of `video` carry ST 2094-40 metadata
pub(crate) fn has_hdr10plus(video: &VideoTrack) -> bool {
    video.bitstream.as_ref().is_some_and(|b| b.hdr10plus)
}

/// Whether the first frame of `video` is interlaced
pub(crate) fn is_interlaced(video: &VideoTrack) -> bool {
    video.bitstream.as_ref().is_some_and(|b| b.interlaced)
}

/// Whether the pass can carry RPUs and HDR10+ metadata across the encode
/// that `intents` asks of `video`. `container` is the file the track is
/// in. The pass writes the metadata only into HEVC frames. It reads HEVC
/// frames only out of a Matroska file. True when `intents` asks for no
/// encode
pub(crate) fn encode_carries_dynamic_metadata(
    video: &VideoTrack,
    intents: Option<&VideoIntents>,
    container: &ContainerInfo,
) -> bool {
    match intents.and_then(|set| set.encode) {
        Some(encode) => {
            encode.codec.carries_dynamic_metadata() && container.is_matroska() && is_hevc(video)
        }
        None => true,
    }
}

/// Whether the encode that `intents` asks of `video` rules `target` out
/// for RPUs from `source`. `container` is the file the track is in.
///
/// Without a bake, profile 7 RPUs describe an enhancement layer that the
/// encode drops. `Keep` and `Mel` would leave the track's own RPUs at
/// profile 7. RPUs from a file and generated RPUs name no enhancement
/// layer, so nothing is ruled out for them.
///
/// A bake rules out every target but the track's own RPUs at 8.1, and
/// `Removed`. False when `intents` asks for no encode, and when the pass
/// does not carry RPUs across the encode
pub fn encode_rules_out(
    source: &RpuSource,
    target: DvTarget,
    video: &VideoTrack,
    intents: Option<&VideoIntents>,
    container: &ContainerInfo,
) -> bool {
    let Some(encode) = intents.and_then(|set| set.encode) else {
        return false;
    };
    if bakes_fel(encode, video, container) {
        let own_rpus_at_8_1 = *source == RpuSource::Track && target == DvTarget::Profile81;
        return !own_rpus_at_8_1 && target != DvTarget::Removed;
    }

    let layered = video.rpu.is_some_and(|rpu| rpu.profile == 7);

    *source == RpuSource::Track
        && layered
        && matches!(target, DvTarget::Keep | DvTarget::Mel)
        && encode_carries_dynamic_metadata(video, intents, container)
}

/// Whether the output's copy of `video` carries RPUs. The track already
/// has RPUs or they get added via Intents. `container` is the file the
/// track is in. False when the track is encoded and the pass cannot carry
/// RPUs across the encode
pub fn carries_rpu(
    video: &VideoTrack,
    intents: Option<&VideoIntents>,
    container: &ContainerInfo,
) -> bool {
    if !encode_carries_dynamic_metadata(video, intents, container) {
        return false;
    }

    match intents.and_then(|v| v.dolby_vision.as_ref()) {
        Some(dv) if dv.target == DvTarget::Removed => false,
        Some(dv) if dv.source != RpuSource::Track => true,
        _ => video.rpu.is_some(),
    }
}

/// Whether the output's copy of `video` carries HDR10+ metadata. The track
/// already has HDR10+ or it gets added via Intents. `container` is the
/// file the track is in. False when the track is encoded and the pass
/// cannot carry HDR10+ metadata across the encode
pub fn carries_hdr10plus(
    video: &VideoTrack,
    intents: Option<&VideoIntents>,
    container: &ContainerInfo,
) -> bool {
    if !encode_carries_dynamic_metadata(video, intents, container) {
        return false;
    }

    match intents.and_then(|v| v.hdr10plus.as_ref()) {
        Some(Hdr10Plus::Drop) => false,
        Some(Hdr10Plus::File(_) | Hdr10Plus::Measured) => true,
        None => has_hdr10plus(video),
    }
}

/// The profiles `video` can be written as, `Keep` last, when its RPUs
/// come from `source`. `files` holds what each picked file was probed to
/// hold
pub fn targets(video: &VideoTrack, source: &RpuSource, files: &HdrMetadataFiles) -> Vec<DvTarget> {
    match source {
        RpuSource::Track => track_targets(video),
        RpuSource::File(path) => match files.get(path) {
            Some(Ok(HdrMetadataFile::Rpu { first, .. })) => file_targets(video, *first),
            // a file that could not be read, or a JSON picked as an RPU file
            Some(Ok(HdrMetadataFile::Hdr10Plus { .. }) | Err(_)) | None => Vec::new(),
        },
        // generated RPUs are written at 8.1, so nothing converts them
        RpuSource::Hdr10Plus { .. } | RpuSource::MeasuredHdr10Plus { .. } => vec![DvTarget::Keep],
    }
}

/// The profiles an RPU file allows, by its `first` RPU and the transfer
/// of `video`. 8.1 is written onto a PQ picture and 8.4 onto an HLG one.
/// A file brings no enhancement layer, so `Mel` is never among them. A
/// file is picked to be written, so `Removed` is not either
pub(super) fn file_targets(video: &VideoTrack, first: RpuInfo) -> Vec<DvTarget> {
    let (pq, hlg) = (is_pq(video), is_hlg(video));
    match first.profile {
        7 if hlg => vec![DvTarget::Profile84],
        7 if pq => vec![DvTarget::Profile81, DvTarget::Profile81Mapped],
        8 if hlg && first.mapped => vec![DvTarget::Profile84, DvTarget::Keep],
        // an identity mapping would read the HLG picture as PQ, so the file
        // is converted, which puts the HLG curve in
        8 if hlg => vec![DvTarget::Profile84],
        8 if pq && first.mapped => vec![DvTarget::Profile81Mapped, DvTarget::Keep],
        8 if pq => vec![DvTarget::Keep],
        // profile 5 describes an IPT picture, which no base layer here is
        _ => Vec::new(),
    }
}

/// The profile of an RPU file's `first` RPU, as `video` carries it.
/// The `.1` or `.4` of profile 8 is the compatibility id of the Dolby
/// Vision configuration record. The container stores that record beside
/// the track, and a naked RPU has no field for it. mkvmerge sets the id from
/// the base layer's transfer when it writes the record: 4 on HLG, 1 on PQ
pub(crate) fn file_profile(first: RpuInfo, video: &VideoTrack) -> DvProfile {
    match first.profile {
        5 => DvProfile::P5,
        7 => DvProfile::P7,
        8 => DvProfile::P8 {
            compat_id: if is_hlg(video) { 4 } else { 1 },
        },
        other => DvProfile::Other(other),
    }
}

/// The RPU a Dolby Vision pass on `video` starts from, and its profile.
/// It is the track's own, an RPU file's first, or a generated one. A
/// generated RPU is 8.1, and there is none to read before the job runs. A
/// file that was not read gives neither
pub fn starting_rpu(
    dolby_vision: &DolbyVision,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
) -> (Option<RpuInfo>, Option<DvProfile>) {
    match &dolby_vision.source {
        RpuSource::Track => (video.rpu, video.hdr.dolby_vision_profile()),
        RpuSource::File(path) => match files.get(path) {
            Some(Ok(HdrMetadataFile::Rpu { first, .. })) => {
                (Some(*first), Some(file_profile(*first, video)))
            }
            _ => (None, None),
        },
        RpuSource::Hdr10Plus { .. } | RpuSource::MeasuredHdr10Plus { .. } => {
            (None, Some(DvProfile::P8 { compat_id: 1 }))
        }
    }
}

/// The profiles the track's own RPUs allow, by their profile, their
/// enhancement layer and the transfer of `video`. `Keep` last
pub(crate) fn track_targets(video: &VideoTrack) -> Vec<DvTarget> {
    let Some(rpu) = video.rpu else {
        return Vec::new();
    };
    let mut targets = match (rpu.profile, rpu.enhancement) {
        (7, Some(Enhancement::Fel)) => vec![
            DvTarget::Profile81,
            DvTarget::Mel,
            DvTarget::Profile81Mapped,
        ],
        (7, _) => vec![DvTarget::Profile81, DvTarget::Profile81Mapped],
        (5, _) => vec![DvTarget::Profile81],
        (8, _) if rpu.mapped => vec![DvTarget::Profile81Mapped],
        _ => Vec::new(),
    };
    if matches!(rpu.profile, 7 | 8) && is_hlg(video) {
        targets.push(DvTarget::Profile84);
    }
    targets.push(DvTarget::Removed);
    targets.push(DvTarget::Keep);
    targets
}

/// Whether the base layer's transfer is HLG
pub(crate) fn is_hlg(video: &VideoTrack) -> bool {
    transfer_is(video, 18, "arib-std-b67")
}

/// Whether the base layer's transfer is PQ. HDR10, HDR10+ and Dolby
/// Vision 8.1 are all carried on it
pub(crate) fn is_pq(video: &VideoTrack) -> bool {
    transfer_is(video, 16, "smpte2084")
}

/// Whether the base layer has BT.2020 primaries and the BT.2020
/// non-constant luminance matrix
pub(crate) fn is_wide_gamut(video: &VideoTrack) -> bool {
    colour_is(video, Colour::Primaries, 9, "bt2020")
        && colour_is(video, Colour::Matrix, 9, "bt2020nc")
}

/// Whether the base layer has the BT.2020 non-constant luminance matrix
pub(super) fn is_bt2020_matrix(video: &VideoTrack) -> bool {
    colour_is(video, Colour::Matrix, 9, "bt2020nc")
}

/// Whether the track's transfer is the one `code` and `name` stand for
pub(crate) fn transfer_is(video: &VideoTrack, code: u64, name: &str) -> bool {
    colour_is(video, Colour::Transfer, code, name)
}

/// A colour property of a track
#[derive(Debug, Clone, Copy)]
enum Colour {
    Primaries,
    Matrix,
    Transfer,
}

impl Colour {
    /// Its code in the container's track header
    fn code(self, header: &TrackHeader) -> Option<u64> {
        match self {
            Colour::Primaries => header.color_primaries,
            Colour::Matrix => header.color_matrix_coefficients,
            Colour::Transfer => header.color_transfer_characteristics,
        }
    }

    /// The name in a stream declaration
    fn name(self, info: &ColorInfo) -> Option<&str> {
        match self {
            Colour::Primaries => info.primaries.as_deref(),
            Colour::Matrix => info.matrix.as_deref(),
            Colour::Transfer => info.transfer.as_deref(),
        }
    }
}

/// Whether the track's `colour` is the one `code` and `name` stand for.
/// Three places can say so: the container's track header gives the
/// number, the stream declaration and the decoded frame give the name.
/// Any one of them is enough
fn colour_is(video: &VideoTrack, colour: Colour, code: u64, name: &str) -> bool {
    let in_header = video
        .header
        .as_ref()
        .is_some_and(|h| colour.code(h) == Some(code));
    let declared = colour.name(&video.color) == Some(name);
    let decoded = (video.bitstream.as_ref()).is_some_and(|b| colour.name(&b.color) == Some(name));
    in_header || declared || decoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{HdrFormat, RpuInfo, Track};
    use crate::spec::{Preset, VideoCodec, VideoEncoder};
    use crate::testing::{brighter_fel, dolby_vision_7, info, matroska_info, x265_encode};

    #[test]
    fn every_audio_and_subtitle_track_is_offered_a_sync_whatever_its_container() {
        use crate::testing::{audio, subtitle};
        let sync = |kind| [Offer::TrackSync { kind }];

        let mut srt = info(vec![subtitle(0)]);
        srt.container.format = Some("srt".to_owned());
        assert_eq!(offers(TrackRef::input(0), &srt), sync(TrackKind::Subtitle));
        let mut ac3 = info(vec![audio(0)]);
        ac3.container.format = Some("ac3".to_owned());
        assert!(offers(TrackRef::input(0), &ac3).ends_with(&sync(TrackKind::Audio)));

        let mut mkv = info(vec![dolby_vision_7(0), audio(1), subtitle(2)]);
        mkv.container.format = Some("matroska,webm".to_owned());
        assert!(offers(TrackRef::input(1), &mkv).ends_with(&sync(TrackKind::Audio)));
        assert_eq!(offers(TrackRef::input(2), &mkv), sync(TrackKind::Subtitle));
        assert!(
            !offers(TrackRef::input(0), &mkv).contains(&Offer::TrackSync {
                kind: TrackKind::Video
            }),
            "video is never synced"
        );
    }

    #[test]
    fn a_class_is_offered_what_every_track_of_it_can_take_alike() {
        use crate::testing::{audio, subtitle};

        let mut mkv = info(vec![
            dolby_vision_7(0),
            dolby_vision_7(1),
            audio(2),
            subtitle(3),
            subtitle(4),
        ]);
        mkv.container.format = Some("matroska,webm".to_owned());
        let mut srt = info(vec![subtitle(0)]);
        srt.container.format = Some("srt".to_owned());
        let probes = [mkv, srt];
        let class = |tracks: &[TrackRef]| class_offers(tracks, &probes);

        // subtitles from both files, and a lone audio track
        let subtitles = [3, 4].map(TrackRef::input);
        let with_extra = [TrackRef::input(3), TrackRef::new(1, 0)];
        for tracks in [&subtitles[..], &with_extra, &[TrackRef::input(2)]] {
            assert!(class(tracks).iter().all(Offer::class_wide), "{tracks:?}");
            assert_eq!(class(tracks).len(), 1, "{tracks:?}");
        }

        // two alike Dolby Vision tracks still are not one edit
        let videos = [0, 1].map(TrackRef::input);
        assert_eq!(offers(videos[0], &probes[0]), offers(videos[1], &probes[0]));
        assert!(class(&videos).is_empty());
        assert!(class(&[]).is_empty());
    }

    #[test]
    fn a_sync_lands_in_the_set_of_its_kind() {
        let shift = Some(TrackSync {
            shift_ms: -80,
            stretch: None,
        });
        for kind in [TrackKind::Audio, TrackKind::Subtitle] {
            let set = Intents::of(kind).with_sync(shift);
            assert_eq!((set.kind(), set.sync()), (kind, shift));
            assert!(set.with_sync(None).is_empty());
        }
        let video = Intents::of(TrackKind::Video).with_sync(shift);
        assert_eq!(video.sync(), None, "video is never synced");

        assert!(TrackSync::can_stretch(TrackKind::Subtitle));
        assert!(!TrackSync::can_stretch(TrackKind::Audio));
    }

    #[test]
    fn a_sync_reads_in_mkvmerges_order() {
        let sync = |shift_ms, stretch: Option<&str>| {
            TrackSync {
                shift_ms,
                stretch: stretch.map(|r| r.parse().unwrap()),
            }
            .to_string()
        };

        assert_eq!(sync(250, None), "+250 ms");
        assert_eq!(sync(-1500, Some("25/23.976")), "-1500 ms × 25000/23976");
        assert_eq!(sync(0, Some("25/24")), "× 25/24");
        assert_eq!(sync(0, None), "0 ms", "never blank");
    }

    #[test]
    fn an_audio_track_is_offered_an_encode_with_what_it_is_now() {
        let mut atmos = crate::testing::audio(1);
        if let Track::Audio(a) = &mut atmos {
            a.common.codec = "truehd".to_owned();
            a.channels = Some(8);
            a.sample_rate = Some(48_000);
            a.spatial = SpatialAudio::Atmos {
                objects: Some(11),
                bed: None,
            };
        }
        let probe = info(vec![crate::testing::video(0), atmos]);

        let offered = offers(TrackRef::input(1), &probe);
        assert_eq!(
            offered,
            [
                Offer::AudioEncode {
                    codec: "truehd".to_owned(),
                    channels: Some(8),
                    sample_rate: Some(48_000),
                    spatial: SpatialAudio::Atmos {
                        objects: Some(11),
                        bed: None,
                    },
                },
                Offer::TrackSync {
                    kind: TrackKind::Audio
                },
            ]
        );
        assert!(!offered[0].class_wide(), "each track picks its own bitrate");
    }

    #[test]
    fn an_audio_encode_reads_by_name_and_a_lossless_one_needs_no_bitrate() {
        let set: AudioIntents =
            serde_json::from_str(r#"{"encode": {"codec": "eac3", "bitrate_kbps": 640}}"#).unwrap();
        let eac3 = AudioEncode {
            codec: AudioCodec::Eac3,
            bitrate_kbps: Some(640),
            downmix: None,
        };
        assert_eq!(set.encode, Some(eac3));
        assert!(!Intents::Audio(set).is_empty(), "an encode alone asks");
        let flac: AudioEncode = serde_json::from_str(r#"{"codec": "flac"}"#).unwrap();
        assert_eq!((flac.codec, flac.bitrate_kbps), (AudioCodec::Flac, None));
        assert!(flac.codec.is_lossless() && !eac3.codec.is_lossless());
        assert_eq!(eac3.codec.to_string(), "E-AC-3");
    }

    #[test]
    fn a_downmix_reads_by_name_and_an_omitted_one_keeps_the_channels() {
        let encode = |json| serde_json::from_str::<AudioEncode>(json).unwrap();
        let stereo = encode(r#"{"codec": "ac3", "bitrate_kbps": 192, "downmix": "stereo"}"#);
        assert_eq!(stereo.downmix, Some(Downmix::Stereo));
        let surround = encode(r#"{"codec": "flac", "downmix": "surround51"}"#);
        assert_eq!(surround.downmix, Some(Downmix::Surround51));
        assert_eq!(encode(r#"{"codec": "flac"}"#).downmix, None);

        let mixes = [Downmix::Stereo, Downmix::Surround51];
        assert_eq!(mixes.map(Downmix::channels), [2, 6]);
        assert_eq!(mixes.map(Downmix::layout), ["stereo", "5.1"]);
        assert_eq!(mixes.map(|mix| mix.to_string()), ["2.0", "5.1"]);
    }

    #[test]
    fn an_encode_has_the_fewer_of_its_tracks_and_its_downmixs_channels() {
        let encode = |codec, downmix| AudioEncode {
            codec,
            bitrate_kbps: None,
            downmix,
        };
        let plain = |codec| encode(codec, None);

        assert_eq!(plain(AudioCodec::Opus).encoded_channels(Some(8)), Some(8));
        assert_eq!(plain(AudioCodec::Ac3).encoded_channels(Some(8)), Some(6));
        assert_eq!(plain(AudioCodec::Ac3).encoded_channels(Some(2)), Some(2));
        assert_eq!(plain(AudioCodec::Ac3).encoded_channels(None), None);

        let stereo = encode(AudioCodec::Flac, Some(Downmix::Stereo));
        assert_eq!(stereo.encoded_channels(Some(8)), Some(2));
        assert_eq!(stereo.encoded_channels(None), Some(2));
        assert_eq!(stereo.encoded_channels(Some(1)), Some(1), "never more");
    }

    #[test]
    fn a_track_with_no_layout_has_ffmpegs_default_for_its_channels() {
        let layouts = [1, 2, 3, 4, 5, 6, 7, 8].map(default_layout);
        let named = ["mono", "stereo", "2.1", "4.0", "5.0", "5.1", "6.1", "7.1"];
        assert_eq!(layouts, named.map(Some));
        assert_eq!([default_layout(0), default_layout(9)], [None; 2]);
    }

    #[test]
    fn a_track_with_more_channels_than_the_encoder_writes_is_mixed_to_5_1() {
        let encode = |codec, downmix| AudioEncode {
            codec,
            bitrate_kbps: None,
            downmix,
        };
        let surround = Some(Downmix::Surround51);

        for codec in [AudioCodec::Aac, AudioCodec::Eac3, AudioCodec::Ac3] {
            let own = |channels| encode(codec, None).downmix_for(channels);
            assert_eq!([own(Some(8)), own(Some(7))], [surround; 2], "{codec}");
            assert_eq!([own(Some(6)), own(None)], [None; 2], "{codec}");
        }
        // FLAC and Opus write all eight
        for codec in [AudioCodec::Flac, AudioCodec::Opus] {
            assert_eq!(encode(codec, None).downmix_for(Some(8)), None);
        }

        // the one asked for comes first
        let stereo = encode(AudioCodec::Ac3, Some(Downmix::Stereo));
        assert_eq!(stereo.downmix_for(Some(8)), Some(Downmix::Stereo));
        assert_eq!(stereo.downmix_for(None), Some(Downmix::Stereo));
    }

    #[test]
    fn each_codec_has_its_encoder_its_codec_id_and_its_most_channels() {
        let rules = AudioCodec::ALL.map(|c| (c.encoder(), c.codec_id(), c.max_channels()));
        assert_eq!(
            rules,
            [
                ("flac", "A_FLAC", 8),
                ("libopus", "A_OPUS", 8),
                ("aac", "A_AAC", 6),
                ("eac3", "A_EAC3", 6),
                ("ac3", "A_AC3", 6),
            ]
        );
    }

    #[test]
    fn the_rates_follow_the_codec_the_channels_and_the_sample_rate() {
        use AudioCodec::*;
        let rates = |codec: AudioCodec, channels| codec.rates(channels, 48_000);
        let range =
            |codec: AudioCodec, channels, sample_rate| match codec.rates(channels, sample_rate) {
                Some(Rates::Range(range)) => range,
                other => panic!("no range: {other:?}"),
            };

        assert_eq!(rates(Flac, 6), None, "lossless takes no rate");
        assert_eq!(range(Opus, 2, 48_000), 12..=512);
        assert_eq!(range(Opus, 8, 48_000), 48..=2048);
        assert_eq!(range(Aac, 2, 48_000), 32..=340);
        assert_eq!(range(Aac, 6, 48_000), 96..=850, "the LFE adds no rate");
        assert_eq!(range(Eac3, 2, 48_000), 64..=6144);
        assert_eq!(range(Eac3, 6, 48_000), 192..=6144);

        // E-AC-3's top follows the sample rate it is written at, the
        // nearest of 48, 44.1 and 32 kHz
        assert_eq!(range(Eac3, 2, 44_100), 64..=5644);
        assert_eq!(range(Eac3, 2, 32_000), 64..=4096);
        assert_eq!(range(Eac3, 2, 96_000), 64..=6144);
        assert_eq!(range(Eac3, 2, 22_050), 64..=4096);
        assert_eq!(range(Opus, 2, 44_100), range(Opus, 2, 48_000));

        // AC-3 has a table, cut below 32 kbps a channel
        assert_eq!(rates(Ac3, 1), Some(Rates::Table(&AC3_RATES)));
        let surround = rates(Ac3, 6).unwrap();
        assert_eq!(
            surround,
            Rates::Table(&[192, 224, 256, 320, 384, 448, 512, 576, 640])
        );
        assert!(surround.contains(640) && !surround.contains(600) && !surround.contains(160));
        let stereo = rates(Opus, 2).unwrap();
        assert!(stereo.contains(12) && stereo.contains(512));
        assert!(!stereo.contains(11) && !stereo.contains(513));
        assert_eq!(stereo.to_string(), "12 to 512 kbps");
        assert_eq!(
            surround.to_string(),
            "192, 224, 256, 320, 384, 448, 512, 576 or 640 kbps"
        );
        assert_eq!(Rates::Table(&[640]).to_string(), "640 kbps");

        // a track with more channels is downmixed to the encoder's most
        assert_eq!(rates(Ac3, 8), rates(Ac3, 6));
        assert_eq!(rates(Aac, 8), rates(Aac, 6));
        assert_ne!(rates(Opus, 8), rates(Opus, 6));
    }

    #[test]
    fn each_encoder_takes_relabels_or_refuses_a_layout() {
        use AudioCodec::*;
        use Takes::*;
        let takes = |codec: AudioCodec, layouts: &[&str]| -> Vec<Takes> {
            layouts.iter().map(|layout| codec.takes(layout)).collect()
        };

        // layouts ffmpeg's decoders give
        let decoded = ["stereo", "5.1(side)", "5.1", "6.1", "7.1", "2.1", "4.0"];
        assert_eq!(takes(Flac, &decoded), [Direct; 7]);
        assert_eq!(
            takes(Opus, &decoded),
            [
                Direct,
                Relabel("5.1"),
                Direct,
                Direct,
                Direct,
                Refused,
                Refused
            ]
        );
        assert_eq!(
            takes(Aac, &decoded),
            [
                Direct,
                Relabel("5.1"),
                Direct,
                Refused,
                Refused,
                Refused,
                Direct
            ]
        );
        for codec in [Eac3, Ac3] {
            assert_eq!(
                takes(codec, &decoded),
                [Direct, Direct, Direct, Refused, Refused, Direct, Direct]
            );
        }

        // only Opus has quad, and both relabel a 5.0 with side surrounds
        let side = ["quad(side)", "5.0(side)"];
        assert_eq!(takes(Opus, &side), [Relabel("quad"), Relabel("5.0")]);
        assert_eq!(takes(Aac, &side), [Refused, Relabel("5.0")]);
        assert_eq!(Aac.takes("quad"), Refused);

        // six channels the AC-3 encoders do not list would be mixed
        assert_eq!(takes(Ac3, &["hexagonal", "6.0"]), [Refused; 2]);
        assert_eq!(takes(Flac, &["hexagonal", "7.1(wide)"]), [Direct; 2]);
        assert_eq!(Opus.takes("no such layout"), Refused);
    }

    #[test]
    fn the_kind_is_the_tag_and_an_omitted_field_is_no_intent() {
        let transform: TrackTransform = serde_json::from_str(
            r#"{"track": {"source": 0, "id": 0}, "intents": {"video": {"dolby_vision": {"target": "profile81"}}}}"#,
        )
        .unwrap();

        assert_eq!(
            transform.intents,
            Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            })
        );
        assert_eq!(transform.intents.kind(), TrackKind::Video);
        assert!(!transform.intents.is_empty());

        let transform: TrackTransform =
            serde_json::from_str(r#"{"track": {"source": 0, "id": 0}, "intents": {"video": {}}}"#)
                .unwrap();
        assert!(transform.intents.is_empty());

        // every field of the set, by name
        let full: DolbyVision = serde_json::from_str(
            r#"{"target": "removed", "active_area": {"offsets": {"left": 0, "right": 0, "top": 280, "bottom": 280}},
                "level6": {"max_display_mastering_luminance": 4000, "min_display_mastering_luminance": 50,
                           "max_content_light_level": 1000, "max_frame_average_light_level": 400},
                "cm_version": "v29"}"#,
        )
        .unwrap();
        assert_eq!(full.target, DvTarget::Removed);
        assert_eq!(full.active_area.unwrap().offsets(), [0, 0, 280, 280]);
        assert_eq!(full.cm_version, Some(CmVersion::V29));
        assert!(full.has_edit() && !full.asks_nothing());
        assert!(DolbyVision::default().asks_nothing());
        let plus: VideoIntents = serde_json::from_str(r#"{"hdr10plus": "drop"}"#).unwrap();
        assert_eq!(plus.hdr10plus, Some(Hdr10Plus::Drop));

        // where the metadata comes from, by name
        let from_file: DolbyVision =
            serde_json::from_str(r#"{"source": {"file": "other.rpu.bin"}}"#).unwrap();
        assert_eq!(from_file.source, RpuSource::File("other.rpu.bin".into()));
        assert!(
            !from_file.asks_nothing() && !from_file.has_edit(),
            "a file replaces the RPUs without editing them"
        );
        let generated: DolbyVision = serde_json::from_str(
            r#"{"source": {"hdr10plus": {"peak": "max_scl", "file": "other.json"}}}"#,
        )
        .unwrap();
        assert_eq!(
            generated.source,
            RpuSource::Hdr10Plus {
                peak: PeakSource::MaxScl,
                file: Some("other.json".into()),
            }
        );
        assert_eq!(generated.source.file(), Some(Path::new("other.json")));
        assert_eq!(PeakSource::MaxScl.to_string(), "max-scl");

        let own: DolbyVision = serde_json::from_str(r#"{"source": {"hdr10plus": {}}}"#).unwrap();
        assert_eq!(
            own.source,
            RpuSource::Hdr10Plus {
                peak: PeakSource::Histogram,
                file: None,
            },
            "the track's own HDR10+ at dovi_tool's peak source"
        );
        let plus: VideoIntents =
            serde_json::from_str(r#"{"hdr10plus": {"file": "other.json"}}"#).unwrap();
        assert_eq!(
            plus.hdr10plus.as_ref().and_then(Hdr10Plus::file),
            Some(Path::new("other.json"))
        );
    }

    #[test]
    fn measured_hdr10plus_reads_by_its_names() {
        let intents: VideoIntents = serde_json::from_str(
            r#"{"hdr10plus": "measured",
                "dolby_vision": {"source": {"measured_hdr10plus": {"peak": "brightest_block"}}}}"#,
        )
        .unwrap();

        assert_eq!(intents.hdr10plus, Some(Hdr10Plus::Measured));
        assert_eq!(
            intents.dolby_vision.map(|dv| dv.source),
            Some(RpuSource::MeasuredHdr10Plus {
                peak: PeakSource::BrightestBlock,
            })
        );

        let unpeaked: VideoIntents =
            serde_json::from_str(r#"{"dolby_vision": {"source": {"measured_hdr10plus": {}}}}"#)
                .unwrap();
        assert_eq!(
            unpeaked.dolby_vision.map(|dv| dv.source),
            Some(RpuSource::MeasuredHdr10Plus {
                peak: PeakSource::MEASUREMENT_DEFAULT,
            }),
            "a measurement's own default"
        );
    }

    #[test]
    fn a_video_encode_alone_is_an_intent() {
        let set: VideoIntents =
            serde_json::from_str(r#"{"encode": {"codec": "av1", "crf": 25, "preset": 4}}"#)
                .unwrap();
        let encode = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            quality: 25,
            preset: Some(Preset::SvtAv1(4)),
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        };
        assert_eq!(
            set,
            VideoIntents {
                encode: Some(encode),
                ..VideoIntents::default()
            }
        );
        assert!(!Intents::Video(set).is_empty());
    }

    #[test]
    fn each_target_names_the_profile_it_makes() {
        let p7 = DvProfile::P7;
        assert_eq!(DvTarget::Keep.profile(p7), Some(p7));
        assert_eq!(
            DvTarget::Profile81.profile(p7),
            Some(DvProfile::P8 { compat_id: 1 })
        );
        assert_eq!(
            DvTarget::Profile84.profile(p7),
            Some(DvProfile::P8 { compat_id: 4 })
        );
        assert_eq!(DvTarget::Mel.profile(p7), Some(p7));
        assert_eq!(DvTarget::Removed.profile(p7), None);
        assert_eq!(
            DvTarget::Mel.enhancement(Some(Enhancement::Fel)),
            Some(Enhancement::Mel)
        );
        assert_eq!(
            DvTarget::Keep.enhancement(Some(Enhancement::Fel)),
            Some(Enhancement::Fel)
        );
        assert_eq!(
            DvTarget::Profile81.enhancement(Some(Enhancement::Fel)),
            None
        );
        assert_eq!(DvTarget::Profile81Mapped.to_string(), "P8.1 mapped");
    }

    /// A Matroska profile 7 FEL file, its RPU edited by `edit`
    fn file(edit: impl Fn(&mut RpuInfo)) -> MediaInfo {
        let mut probe = info(vec![dolby_vision_7(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        edit(video.rpu.as_mut().unwrap());
        probe
    }

    /// The offers of track 0 of `probe`, without its encode offer
    fn metadata_offers(probe: &MediaInfo) -> Vec<Offer> {
        let mut offered = offers(TrackRef::input(0), probe);
        offered.retain(|offer| !matches!(offer, Offer::VideoEncode { .. }));

        offered
    }

    fn offered(probe: &MediaInfo) -> Vec<DvTarget> {
        match metadata_offers(probe).into_iter().next() {
            Some(Offer::DolbyVision { targets, .. }) => targets,
            other => panic!("no Dolby Vision offer: {other:?}"),
        }
    }

    #[test]
    fn the_targets_follow_the_profile_the_layer_and_the_transfer() {
        use DvTarget::*;
        let fel = file(|_| {});
        assert_eq!(
            offered(&fel),
            [Profile81, Mel, Profile81Mapped, Removed, Keep]
        );
        let offer = metadata_offers(&fel).remove(0);
        assert!(matches!(
            offer,
            Offer::DolbyVision {
                from: Some(DvProfile::P7),
                enhancement: Some(Enhancement::Fel),
                active_area: Some([0, 0, 280, 280]),
                level6: Some(_),
                cm_v40: true,
                ..
            }
        ));

        let mel = file(|r| r.enhancement = Some(Enhancement::Mel));
        assert_eq!(offered(&mel), [Profile81, Profile81Mapped, Removed, Keep]);
        let p5 = file(|r| {
            r.profile = 5;
            r.enhancement = None;
        });
        assert_eq!(offered(&p5), [Profile81, Removed, Keep]);
        let p8 = file(|r| {
            r.profile = 8;
            r.enhancement = None;
            r.mapped = false;
        });
        assert_eq!(offered(&p8), [Removed, Keep]);
        let p8_mapped = file(|r| {
            r.profile = 8;
            r.enhancement = None;
        });
        assert_eq!(offered(&p8_mapped), [Profile81Mapped, Removed, Keep]);

        let mut hlg = file(|_| {});
        let Track::Video(video) = &mut hlg.tracks[0] else {
            unreachable!()
        };
        video.color.transfer = Some("arib-std-b67".to_owned());
        assert_eq!(
            offered(&hlg),
            [Profile81, Mel, Profile81Mapped, Profile84, Removed, Keep]
        );

        // HDR10+ is its own offer, Dolby Vision or not
        let plus = hdr10plus_track(true);
        assert_eq!(
            offers(TrackRef::input(0), &plus).pop(),
            Some(Offer::Hdr10Plus {
                present: true,
                measurable: false
            })
        );
        assert!(offers(TrackRef::input(1), &plus).is_empty());
    }

    /// A Matroska HDR10 file, its frames carrying HDR10+ or not
    fn hdr10plus_track(present: bool) -> MediaInfo {
        let mut probe = info(vec![crate::testing::hdr10(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        video.bitstream = Some(crate::probe::BitstreamInfo {
            hdr10plus: present,
            ..Default::default()
        });
        probe
    }

    #[test]
    fn a_track_without_dolby_vision_is_offered_the_sources_that_bring_it() {
        let offered = |probe: &MediaInfo| match metadata_offers(probe).remove(0) {
            Offer::DolbyVision {
                from,
                targets,
                generate,
                ..
            } => (from, targets, generate),
            other => panic!("no Dolby Vision offer: {other:?}"),
        };

        // no RPUs to read, so no targets and no `Track` source: a file
        // brings them, or the frames' own HDR10+ generates them
        assert_eq!(offered(&hdr10plus_track(true)), (None, Vec::new(), true));
        assert_eq!(
            metadata_offers(&hdr10plus_track(false)),
            [
                Offer::DolbyVision {
                    from: None,
                    enhancement: None,
                    targets: Vec::new(),
                    generate: true,
                    active_area: None,
                    level6: None,
                    cm_v40: false,
                    measurable: false,
                },
                Offer::Hdr10Plus {
                    present: false,
                    measurable: false
                },
            ],
            "a PQ track takes a file, or a JSON to generate from"
        );

        // a Dolby Vision track takes a file in place of its own RPUs
        let (from, targets, generate) = offered(&file(|_| {}));
        assert_eq!((from, generate), (Some(DvProfile::P7), false));
        assert_eq!(targets.first(), Some(&DvTarget::Profile81));

        // neither transfer, no RPU, no offer but the encode
        let mut sdr = hdr10plus_track(false);
        let crate::probe::Track::Video(video) = &mut sdr.tracks[0] else {
            unreachable!()
        };
        video.color.transfer = None;
        video.hdr = HdrFormat::Sdr;
        assert!(metadata_offers(&sdr).is_empty());

        // and no HEVC, no offer but the encode either
        let mut avc = hdr10plus_track(true);
        let crate::probe::Track::Video(video) = &mut avc.tracks[0] else {
            unreachable!()
        };
        video.common.codec = "h264".to_owned();
        video.common.codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
        assert!(metadata_offers(&avc).is_empty());
    }

    #[test]
    fn a_pq_picture_that_can_be_measured_is_offered_a_measurement() {
        let measurable = |present: bool, pix_fmt: &str| {
            let mut probe = hdr10plus_track(present);
            let Track::Video(video) = &mut probe.tracks[0] else {
                unreachable!()
            };
            video.pix_fmt = Some(pix_fmt.to_owned());
            video.color.matrix = Some("bt2020nc".to_owned());
            metadata_offers(&probe)
                .into_iter()
                .map(|offer| match offer {
                    Offer::DolbyVision { measurable, .. } | Offer::Hdr10Plus { measurable, .. } => {
                        measurable
                    }
                    other => panic!("not a metadata offer: {other:?}"),
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(measurable(false, "yuv420p10le"), [true, true]);
        assert_eq!(
            measurable(true, "yuv420p10le"),
            [true, true],
            "its own HDR10+ too"
        );
        assert_eq!(measurable(false, "yuv422p10le"), [false, false]);
    }

    #[test]
    fn a_video_track_of_a_matroska_or_an_mp4_file_is_offered_an_encode() {
        let video = TrackRef::input(0);
        let mut probe = hdr10plus_track(false);
        let Track::Video(track) = &mut probe.tracks[0] else {
            unreachable!()
        };
        track.pix_fmt = Some("yuv420p10le".to_owned());
        track.cropping = Some(crate::probe::ContainerCrop {
            left: 0,
            right: 0,
            top: 140,
            bottom: 140,
        });

        // the track as it is now, in the size its container shows
        let encode = Offer::VideoEncode {
            codec: "hevc".to_owned(),
            width: 1920,
            height: 800,
            pix_fmt: Some("yuv420p10le".to_owned()),
            interlaced: false,
            fel_default: None,
        };
        assert_eq!(offers(video, &probe).first(), Some(&encode));
        assert!(!encode.class_wide(), "each track has its own picture");

        // the pass reads no MP4 file, so its track has the encode alone
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        assert_eq!(offers(video, &probe), [encode]);

        // another container is offered no encode. ffmpeg and mkvmerge give
        // an AVI's frames different times
        probe.container.format = Some("avi".to_owned());
        assert!(offers(video, &probe).is_empty());

        // a bare stream is converted, and never encoded
        probe.container.format = Some("hevc".to_owned());
        let bare = offers(video, &probe);
        assert_eq!(bare, metadata_offers(&probe));
        assert!(!bare.is_empty());
    }

    /// A Matroska file whose track 0 is `testing::brighter_fel`, which an
    /// HEVC encode bakes by default
    fn baked_by_default() -> MediaInfo {
        matroska_info(vec![brighter_fel(0)])
    }

    #[test]
    fn an_encode_of_both_layers_is_offered_with_what_it_starts_from() {
        let offered = offers(TrackRef::input(0), &baked_by_default());
        let Some(Offer::VideoEncode { fel_default, .. }) = offered.first() else {
            panic!("an encode is offered first: {offered:?}");
        };
        assert_eq!(*fel_default, Some(FelUse::Composed));
    }

    #[test]
    fn a_bake_rules_out_every_target_but_the_tracks_own_rpus_at_8_1_and_none() {
        let probe = baked_by_default();
        let video = probe.video(0).unwrap();
        let encoded = VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        };
        let rules_out = |source: &RpuSource, target| {
            encode_rules_out(source, target, video, Some(&encoded), &probe.container)
        };

        let own = RpuSource::Track;
        assert!(!rules_out(&own, DvTarget::Profile81));
        assert!(!rules_out(&own, DvTarget::Removed));
        for target in [
            DvTarget::Keep,
            DvTarget::Mel,
            DvTarget::Profile81Mapped,
            DvTarget::Profile84,
        ] {
            assert!(rules_out(&own, target), "{target}");
        }

        let file = RpuSource::File("other.rpu.bin".into());
        assert!(rules_out(&file, DvTarget::Profile81));
        assert!(!rules_out(&file, DvTarget::Removed));
    }

    #[test]
    fn a_set_of_either_kind_names_its_encode() {
        let ac3 = AudioEncode {
            codec: AudioCodec::Ac3,
            bitrate_kbps: Some(640),
            downmix: None,
        };
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            quality: 25,
            preset: Some(Preset::SvtAv1(4)),
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        };
        let audio = Intents::of(TrackKind::Audio).with_audio_encode(Some(ac3));
        let video = Intents::Video(VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            encode: Some(av1),
            ..VideoIntents::default()
        });

        assert_eq!(audio.encode(), Some(Encode::Audio(ac3)));
        assert_eq!(video.encode(), Some(Encode::Video(av1)));
        assert_eq!(
            (audio.audio_encode(), audio.video_encode()),
            (Some(ac3), None)
        );
        assert_eq!(
            (video.audio_encode(), video.video_encode()),
            (None, Some(av1))
        );
        assert_eq!(Intents::of(TrackKind::Subtitle).encode(), None);

        let named = |encode: Encode| (encode.codec_id(), encode.probe_name());
        assert_eq!(named(Encode::Audio(ac3)), ("A_AC3", "ac3"));
        assert_eq!(named(Encode::Video(av1)), ("V_AV1", "av1"));

        // a set without its encode keeps its other intents
        let dropped = Intents::Video(VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..VideoIntents::default()
        });
        assert_eq!(video.without_encode(), dropped);
        assert!(audio.without_encode().is_empty());
    }

    #[test]
    fn an_rpu_files_targets_follow_its_first_rpu_and_the_transfer() {
        use DvTarget::*;

        let path = PathBuf::from("other.rpu.bin");
        let probe = file(|_| {});
        let Track::Video(dv) = &probe.tracks[0] else {
            unreachable!()
        };
        let mut pq = dv.clone();
        pq.color.transfer = Some("smpte2084".to_owned());
        let pq = &pq;
        let mut hlg = pq.clone();
        hlg.color.transfer = Some("arib-std-b67".to_owned());

        let holding = |profile, mapped| {
            let mut files = HdrMetadataFiles::new();
            files.insert(
                path.clone(),
                Ok(HdrMetadataFile::Rpu {
                    count: 10,
                    first: RpuInfo {
                        profile,
                        enhancement: None,
                        dm_version: 2,
                        active_area: None,
                        level6: None,
                        mapped,
                        el_units: false,
                        rpus_in_access_unit: 1,
                    },
                }),
            );
            files
        };
        let from_file =
            |video, files: &HdrMetadataFiles| targets(video, &RpuSource::File(path.clone()), files);

        assert_eq!(
            from_file(pq, &holding(7, true)),
            [Profile81, Profile81Mapped]
        );
        assert_eq!(from_file(&hlg, &holding(7, true)), [Profile84]);
        assert_eq!(from_file(pq, &holding(8, true)), [Profile81Mapped, Keep]);
        assert_eq!(from_file(pq, &holding(8, false)), [Keep]);
        assert_eq!(
            from_file(&hlg, &holding(8, false)),
            [Profile84],
            "an identity mapping would read the HLG picture as PQ"
        );
        assert_eq!(from_file(&hlg, &holding(8, true)), [Profile84, Keep]);
        assert!(
            from_file(dv, &holding(8, false)).is_empty(),
            "a picture neither PQ nor HLG takes no file"
        );
        assert!(
            from_file(pq, &holding(5, false)).is_empty(),
            "profile 5 describes another picture"
        );
        assert!(
            from_file(pq, &HdrMetadataFiles::new()).is_empty(),
            "a file nothing was read of allows nothing"
        );

        // the track's own RPUs and a generated one answer without a file
        let none = HdrMetadataFiles::new();
        assert_eq!(targets(pq, &RpuSource::Track, &none), track_targets(pq));
        let generated = RpuSource::Hdr10Plus {
            peak: PeakSource::MaxScl,
            file: None,
        };
        assert_eq!(targets(pq, &generated, &none), [Keep]);
    }

    #[test]
    fn the_output_carries_the_metadata_the_track_has_or_the_intents_bring() {
        let probe = file(|_| {});
        let Track::Video(dv) = &probe.tracks[0] else {
            unreachable!()
        };
        let plus = hdr10plus_track(true);
        let Track::Video(hdr10plus) = &plus.tracks[0] else {
            unreachable!()
        };
        let set = |dolby_vision, hdr10plus| VideoIntents {
            dolby_vision,
            hdr10plus,
            encode: None,
        };

        let matroska = &probe.container;
        assert!(carries_rpu(dv, None, matroska));
        assert!(!carries_rpu(hdr10plus, None, matroska));
        let removed = set(
            Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            None,
        );
        assert!(!carries_rpu(dv, Some(&removed), matroska));
        let from_file = set(
            Some(DolbyVision {
                source: RpuSource::File("other.rpu.bin".into()),
                ..DolbyVision::default()
            }),
            None,
        );
        assert!(carries_rpu(hdr10plus, Some(&from_file), matroska));

        assert!(carries_hdr10plus(hdr10plus, None, matroska));
        assert!(!carries_hdr10plus(dv, None, matroska));
        let dropped = set(None, Some(Hdr10Plus::Drop));
        assert!(!carries_hdr10plus(hdr10plus, Some(&dropped), matroska));
        let json = set(None, Some(Hdr10Plus::File("other.json".into())));
        assert!(carries_hdr10plus(dv, Some(&json), matroska));
    }

    #[test]
    fn an_encode_carries_dynamic_metadata_only_into_hevc_and_from_hevc_in_matroska() {
        let probe = file(|_| {});
        let Track::Video(dv) = &probe.tracks[0] else {
            unreachable!()
        };
        let plus = hdr10plus_track(true);
        let Track::Video(hdr10plus) = &plus.tracks[0] else {
            unreachable!()
        };
        let encoded_to = |codec: VideoCodec| VideoIntents {
            encode: Some(VideoEncode {
                codec,
                encoder: VideoEncoder::Cpu,
                quality: 20,
                preset: Some(VideoEncoder::Cpu.presets(codec)[0]),
                crop: None,
                scale: None,
                fel: None,
                parallelism: None,
            }),
            ..VideoIntents::default()
        };
        let (hevc, av1) = (encoded_to(VideoCodec::Hevc), encoded_to(VideoCodec::Av1));
        let matroska = &probe.container;

        assert!(carries_rpu(dv, Some(&hevc), matroska));
        assert!(carries_hdr10plus(hdr10plus, Some(&hevc), matroska));
        assert!(!carries_rpu(dv, Some(&av1), matroska));
        assert!(!carries_hdr10plus(hdr10plus, Some(&av1), matroska));
        // a file brings nothing into AV1 either
        let av1_from_file = VideoIntents {
            hdr10plus: Some(Hdr10Plus::File("other.json".into())),
            ..av1
        };
        assert!(!carries_hdr10plus(
            hdr10plus,
            Some(&av1_from_file),
            matroska
        ));

        // the pass reads no MP4 file. mkvmerge copies its frames as they are
        let mp4 = ContainerInfo {
            format: Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
            ..ContainerInfo::default()
        };
        assert!(!carries_hdr10plus(hdr10plus, Some(&hevc), &mp4));
        assert!(carries_hdr10plus(hdr10plus, None, &mp4));

        // the pass reads no track of another codec
        let mut av1_source = hdr10plus.clone();
        av1_source.common.codec = "av1".to_owned();
        av1_source.common.codec_id = Some("V_AV1".to_owned());
        assert!(!carries_hdr10plus(&av1_source, Some(&hevc), matroska));
    }
}
