use super::{TrackRef, validate};
use crate::probe::{
    DvProfile, Enhancement, HdrFormat, MediaInfo, SpatialAudio, TrackKind, VideoTrack,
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
            Intents::Video(video) => video.dolby_vision.is_none() && video.hdr10plus.is_none(),
            Intents::Audio(audio) => audio.sync.is_none() && audio.encode.is_none(),
            Intents::Subtitle(subtitle) => subtitle.sync.is_none(),
        }
    }

    /// The video set, when the track is a video track
    pub fn video(&self) -> Option<VideoIntents> {
        match self {
            Intents::Video(video) => Some(*video),
            Intents::Audio(_) | Intents::Subtitle(_) => None,
        }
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

impl AudioCodec {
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

    /// The most channels ffmpeg's encoder writes. A track with more is
    /// downmixed to fit: E-AC-3 carries 7.1, but ffmpeg writes 5.1 at most
    pub fn max_channels(self) -> u32 {
        match self {
            AudioCodec::Eac3 | AudioCodec::Ac3 => 6,
            AudioCodec::Flac | AudioCodec::Opus | AudioCodec::Aac => 8,
        }
    }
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
    /// halves positive.
    pub fn stretch_is_valid(&self) -> bool {
        self.stretch.is_none_or(|r| r.num > 0 && r.den > 0)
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VideoIntents {
    #[serde(default)]
    pub dolby_vision: Option<DolbyVision>,
    #[serde(default)]
    pub hdr10plus: Option<Hdr10Plus>,
    // TODO: encode, crop, scale
}

/// One pass over the RPUs. The target says what the track becomes. The
/// other fields edit metadata on the way. A set, like the intents
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DolbyVision {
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
    /// Whether the pass would change nothing: `Keep` with no edit
    pub fn asks_nothing(&self) -> bool {
        self.target == DvTarget::Keep
            && self.active_area.is_none()
            && self.level6.is_none()
            && self.cm_version.is_none()
    }

    /// Whether a field besides the target is set
    pub fn has_edit(&self) -> bool {
        self.active_area.is_some() || self.level6.is_some() || self.cm_version.is_some()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hdr10Plus {
    /// The ST 2094-40 SEI messages dropped. dovi_tool `--drop-hdr10plus`
    Drop,
}

/// A transform the probe allows for a track, with what it can produce
#[derive(Debug, Clone, PartialEq)]
pub enum Offer {
    /// The track is Dolby Vision `from` and can become any of `targets`
    DolbyVision {
        from: DvProfile,
        enhancement: Option<Enhancement>,
        /// `Keep` last
        targets: Vec<DvTarget>,
        /// The L5 offsets of the first RPU
        active_area: Option<[u16; 4]>,
        level6: Option<Level6>,
        /// Whether the RPU is CM v4.0, so `CmVersion::V29` has blocks to remove
        cm_v40: bool,
    },
    /// The frames carry ST 2094-40 metadata
    Hdr10Plus,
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
    // TODO: encode, crop, scale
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
                spatial: audio.spatial,
            },
            Offer::TrackSync {
                kind: TrackKind::Audio,
            },
        ];
    }
    if let Some((kind @ TrackKind::Subtitle, _)) = probe.track(track.id) {
        return vec![Offer::TrackSync { kind }];
    }

    let mut out = Vec::new();
    let container = &probe.container;
    if !container.is_matroska() && !container.is_hevc_stream() {
        return out;
    }
    let Some(video) = probe.video(track.id) else {
        return out;
    };

    if let HdrFormat::DolbyVision(from) = video.hdr
        && let Some(rpu) = video.rpu
        && validate::dolby_vision_blocker(track, probe).is_none()
    {
        out.push(Offer::DolbyVision {
            from,
            enhancement: rpu.enhancement,
            targets: targets(video),
            active_area: rpu.active_area,
            level6: rpu.level6,
            cm_v40: rpu.dm_version == 2,
        });
    }
    if video.bitstream.as_ref().is_some_and(|b| b.hdr10plus) {
        out.push(Offer::Hdr10Plus);
    }

    out
}

/// The targets the track's RPU and transfer allow, `Keep` last
pub(crate) fn targets(video: &VideoTrack) -> Vec<DvTarget> {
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

/// Whether the base layer's transfer is HLG, by the header or the
/// decoded frame
fn is_hlg(video: &VideoTrack) -> bool {
    let header = video
        .header
        .as_ref()
        .is_some_and(|h| h.color_transfer_characteristics == Some(18));
    let declared = video.color.transfer.as_deref() == Some("arib-std-b67");
    let decoded = video
        .bitstream
        .as_ref()
        .is_some_and(|b| b.color.transfer.as_deref() == Some("arib-std-b67"));
    header || declared || decoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{RpuInfo, Track};
    use crate::testing::{dolby_vision_7, info};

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
        let with_extra = [TrackRef::input(3), TrackRef { source: 1, id: 0 }];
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
            a.spatial = SpatialAudio::Atmos { objects: Some(11) };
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
                    spatial: SpatialAudio::Atmos { objects: Some(11) },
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
        };
        assert_eq!(set.encode, Some(eac3));
        assert!(!Intents::Audio(set).is_empty(), "an encode alone asks");
        let flac: AudioEncode = serde_json::from_str(r#"{"codec": "flac"}"#).unwrap();
        assert_eq!((flac.codec, flac.bitrate_kbps), (AudioCodec::Flac, None));
        assert!(flac.codec.is_lossless() && !eac3.codec.is_lossless());
        assert_eq!(eac3.codec.to_string(), "E-AC-3");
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

    fn offered(probe: &MediaInfo) -> Vec<DvTarget> {
        match offers(TrackRef::input(0), probe).into_iter().next() {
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
        let offer = offers(TrackRef::input(0), &fel).remove(0);
        assert!(matches!(
            offer,
            Offer::DolbyVision {
                from: DvProfile::P7,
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
        let mut plus = info(vec![crate::testing::video(0)]);
        plus.container.format = Some("matroska,webm".to_owned());
        let Track::Video(video) = &mut plus.tracks[0] else {
            unreachable!()
        };
        video.bitstream = Some(crate::probe::BitstreamInfo {
            hdr10plus: true,
            ..Default::default()
        });
        assert_eq!(offers(TrackRef::input(0), &plus), [Offer::Hdr10Plus]);
        assert!(offers(TrackRef::input(1), &plus).is_empty());
    }
}
