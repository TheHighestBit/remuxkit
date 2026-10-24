use std::fmt;

use crate::cover::is_cover_name;
use crate::plan::PlanContext;
use crate::probe::display::format_duration;
use crate::probe::{DvProfile, HdrFormat, MediaInfo, SpatialAudio, TrackKind};
use crate::spec::{
    AudioCodec, AudioIntents, DvTarget, Intents, RemuxSpec, RpuSource, TrackRef, VideoCodec,
    attachment_name, encode_carries_dynamic_metadata, fel_expands_brightness, has_bakeable_layers,
    has_hdr10plus,
};

/// How far a borrowed track's length may stray from the input's before it
/// looks like another cut, or the wrong file
pub const DURATION_TOLERANCE_SECS: f64 = 5.0;

/// Something about the output worth a look; never blocks the job
#[derive(Debug, Clone, PartialEq)]
pub enum Warning {
    /// A borrowed video or audio track's length disagrees with the input's
    DurationGap {
        track: TrackRef,
        kind: TrackKind,
        secs: f64,
        input_secs: f64,
    },
    /// The input has a default audio track, and no kept audio track is the
    /// default
    NoDefaultAudio,
    /// A kept image attachment without one of the reserved cover names.
    /// Almost certainly not what the user intended.
    CoverNaming { id: u64, filename: String },
    /// Input has an attachment that is also being attached to the output
    /// under the same name
    NameClash { id: u64, filename: String },
    /// A lossy audio track encoded to a lossy codec, which lowers its
    /// quality further; `from` is its codec as ffprobe names it
    LossyAgain {
        track: TrackRef,
        from: String,
        to: AudioCodec,
    },
    /// An Atmos or DTS:X track encoded: ffmpeg decodes its channels and
    /// leaves the objects behind
    SpatialLost {
        track: TrackRef,
        spatial: SpatialAudio,
        to: AudioCodec,
    },
    /// An audio track with more channels than the encoder writes, which
    /// the encode mixes down to fit
    Downmixed {
        track: TrackRef,
        channels: u32,
        to: AudioCodec,
    },
    /// An AC-3 or E-AC-3 track that tells a receiver to play it quieter,
    /// encoded to a codec that cannot carry that information
    DialnormLost {
        track: TrackRef,
        dialnorm: i8,
        to: AudioCodec,
    },
    /// A video track with Dolby Vision or HDR10+ encoded where the pass
    /// cannot carry them across: to AV1, or from a track the pass does
    /// not read
    DynamicMetadataLost {
        track: TrackRef,
        lost: DynamicMetadata,
        to: VideoCodec,
    },
    /// A profile 7 track written without its FEL and with no encode to bake
    /// it in. The FEL makes the picture brighter than the base layer
    BrighterFelDropped {
        track: TrackRef,
        by: FelDroppedBy,
        /// Whether an HEVC encode of the track could bake the FEL in. A
        /// bake composes the layers by the track's own RPUs. It converts
        /// them to 8.1. False for other RPUs and for another target
        bakeable: bool,
    },
}

/// What leaves a track's FEL out of its output
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FelDroppedBy {
    /// A conversion of the track's RPUs to this target
    Conversion(DvTarget),
    /// RPUs from a file, or generated ones, in place of the track's own
    ReplacedRpus,
}

/// The dynamic HDR metadata a video track has
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicMetadata {
    pub dolby_vision: bool,
    /// Whether its Dolby Vision is profile 7, which has an enhancement
    /// layer
    pub enhancement_layer: bool,
    pub hdr10plus: bool,
}

impl DynamicMetadata {
    /// What the track has, in the order a warning names them
    fn names(self) -> Vec<&'static str> {
        let has = [
            (self.dolby_vision, "Dolby Vision"),
            (self.enhancement_layer, "enhancement layer"),
            (self.hdr10plus, "HDR10+"),
        ];

        (has.into_iter())
            .filter_map(|(present, name)| present.then_some(name))
            .collect()
    }
}

impl Warning {
    /// The track the warning is about
    pub fn track(&self) -> Option<TrackRef> {
        match self {
            Warning::DurationGap { track, .. }
            | Warning::LossyAgain { track, .. }
            | Warning::SpatialLost { track, .. }
            | Warning::Downmixed { track, .. }
            | Warning::DialnormLost { track, .. }
            | Warning::DynamicMetadataLost { track, .. }
            | Warning::BrighterFelDropped { track, .. } => Some(*track),
            Warning::CoverNaming { .. } | Warning::NameClash { .. } | Warning::NoDefaultAudio => {
                None
            }
        }
    }

    /// The input attachment the warning is about
    pub fn attachment(&self) -> Option<u64> {
        match self {
            Warning::DurationGap { .. }
            | Warning::LossyAgain { .. }
            | Warning::SpatialLost { .. }
            | Warning::Downmixed { .. }
            | Warning::DialnormLost { .. }
            | Warning::DynamicMetadataLost { .. }
            | Warning::BrighterFelDropped { .. }
            | Warning::NoDefaultAudio => None,
            Warning::CoverNaming { id, .. } | Warning::NameClash { id, .. } => Some(*id),
        }
    }

    /// The warning without its subject
    pub fn detail(&self) -> String {
        match self {
            Warning::DurationGap {
                secs, input_secs, ..
            } => format!(
                "runs {}, the input {}",
                format_duration(*secs),
                format_duration(*input_secs)
            ),
            Warning::NoDefaultAudio => {
                "no kept track is the default, so a player picks one by its own rule".to_owned()
            }
            Warning::CoverNaming { .. } => {
                "not named cover.* or cover_land.*: players will not show it as cover art"
                    .to_owned()
            }
            Warning::NameClash { .. } => {
                "attached again under this name: the output carries both, or one when the files are the same".to_owned()
            }
            // both codecs in ffprobe's names
            Warning::LossyAgain { from, to, .. } => format!(
                "is already lossy {from}: encoding it to {} lowers its quality further",
                to.probe_name()
            ),
            Warning::SpatialLost { spatial, to, .. } => {
                let spatial = match spatial {
                    SpatialAudio::Atmos { .. } => "Dolby Atmos",
                    SpatialAudio::DtsX => "DTS:X",
                    SpatialAudio::None => "spatial audio",
                };
                format!(
                    "carries {spatial}: encoding it to {} drops the objects",
                    to.probe_name()
                )
            }
            Warning::Downmixed { channels, to, .. } => format!(
                "has {channels} channels: encoding it to {} downmixes it to {}",
                to.probe_name(),
                to.max_channels()
            ),
            Warning::DialnormLost { dialnorm, to, .. } => format!(
                "has a dialnorm of {dialnorm} dB: encoding it to {} plays it {} dB louder on a receiver that applies dialnorm",
                to.probe_name(),
                i16::from(*dialnorm) + 31
            ),
            Warning::DynamicMetadataLost { lost, to, .. } => {
                let names = lost.names();
                let list = match &names[..] {
                    [rest @ .., last] if !rest.is_empty() => {
                        format!("{} and {last}", rest.join(", "))
                    }
                    _ => names.concat(),
                };
                let reason = match (to.carries_dynamic_metadata(), names.len()) {
                    (true, 1) => {
                        "an encode carries it only from an HEVC track of a Matroska file".to_owned()
                    }
                    (true, _) => {
                        "an encode carries them only from an HEVC track of a Matroska file"
                            .to_owned()
                    }
                    (false, 1) => format!("{to} does not carry it here"),
                    (false, 2) => format!("{to} carries neither here"),
                    (false, _) => format!("{to} carries none of them here"),
                };

                format!("loses its {list}: {reason}")
            }
            Warning::BrighterFelDropped { by, bakeable, .. } => {
                let cause = match by {
                    FelDroppedBy::Conversion(target) => format!("converting it to {target}"),
                    FelDroppedBy::ReplacedRpus => "replacing its RPUs".to_owned(),
                };
                let bake = if *bakeable {
                    ". An encode bakes it in"
                } else {
                    ""
                };

                format!("loses the brightness its FEL adds: {cause} drops the FEL{bake}")
            }
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::DurationGap { track, kind, .. } => {
                write!(f, "{kind} #{track} {}", self.detail())
            }
            Warning::NoDefaultAudio => write!(f, "{}: {}", TrackKind::Audio, self.detail()),
            Warning::CoverNaming { id, filename } | Warning::NameClash { id, filename } => {
                write!(f, "attachment #{id} · {filename} {}", self.detail())
            }
            Warning::LossyAgain { track, .. }
            | Warning::SpatialLost { track, .. }
            | Warning::Downmixed { track, .. }
            | Warning::DialnormLost { track, .. } => {
                write!(f, "{} #{track} {}", TrackKind::Audio, self.detail())
            }
            Warning::DynamicMetadataLost { track, .. }
            | Warning::BrighterFelDropped { track, .. } => {
                write!(f, "{} #{track} {}", TrackKind::Video, self.detail())
            }
        }
    }
}

/// All the warnings a spec produces
pub fn warnings(spec: &RemuxSpec, context: &PlanContext) -> Vec<Warning> {
    let probes = &context.sources;
    let mut out = duration_gaps(spec, probes);
    out.extend(encode_losses(spec, probes));
    out.extend(dynamic_metadata_losses(spec, probes));
    out.extend(brighter_fel_drops(spec, probes));
    // the attachment set only matters where a container is written
    if spec.destination.writes_container() {
        out.extend(no_default_audio(spec, probes));
        out.extend(cover_naming(spec, probes));
        out.extend(name_clashes(spec, probes));
    }

    out
}

/// The input's default audio track is not kept, and no other kept audio
/// track is made the default
fn no_default_audio(spec: &RemuxSpec, probes: &[MediaInfo]) -> Option<Warning> {
    let had = probes.first().is_some_and(|input| {
        (input.selectable()).any(|(kind, common)| kind == TrackKind::Audio && common.default)
    });
    let audio: Vec<_> = (spec.tracks.iter())
        .filter(|t| t.kind == TrackKind::Audio)
        .collect();
    let none = !audio.is_empty() && !audio.iter().any(|t| t.is_default(probes));

    (had && none).then_some(Warning::NoDefaultAudio)
}

/// A borrowed video or audio track's length disagrees with the input's length.
fn duration_gaps(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input_secs) = probes.first().and_then(|p| p.container.duration_secs) else {
        return Vec::new();
    };

    spec.tracks
        .iter()
        .filter(|t| t.source != 0 && matches!(t.kind, TrackKind::Video | TrackKind::Audio))
        .filter_map(|t| {
            let probe = probes.get(t.source)?;
            let (_, common) = probe.track(t.id)?;
            // a bare stream's length is its file's
            let secs = common.duration_secs.or(probe.container.duration_secs)?;

            ((secs - input_secs).abs() > DURATION_TOLERANCE_SECS).then(|| Warning::DurationGap {
                track: t.track_ref(),
                kind: t.kind,
                secs,
                input_secs,
            })
        })
        .collect()
}

/// What each audio encode loses: another generation of a lossy track, the
/// objects of a spatial one, the channels past what the encoder writes, or
/// the level a receiver plays it at
fn encode_losses(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for t in &spec.transforms {
        let Intents::Audio(AudioIntents {
            encode: Some(encode),
            ..
        }) = t.intents
        else {
            continue;
        };
        let Some(audio) = probes.get(t.track.source).and_then(|p| p.audio(t.track.id)) else {
            continue;
        };

        if !audio.is_lossless() && !encode.codec.is_lossless() {
            out.push(Warning::LossyAgain {
                track: t.track,
                from: audio.common.codec.clone(),
                to: encode.codec,
            });
        }
        if audio.spatial != SpatialAudio::None {
            out.push(Warning::SpatialLost {
                track: t.track,
                spatial: audio.spatial.clone(),
                to: encode.codec,
            });
        }
        if let (None, Some(_), Some(channels)) = (
            encode.downmix,
            encode.downmix_for(audio.channels),
            audio.channels,
        ) {
            out.push(Warning::Downmixed {
                track: t.track,
                channels,
                to: encode.codec,
            });
        }
        // AC-3 and E-AC-3 are written with the source's dialnorm
        let carried = matches!(encode.codec, AudioCodec::Eac3 | AudioCodec::Ac3);
        if let Some(dialnorm) = audio.dialnorm.filter(|level| (-30..=-1).contains(level))
            && !carried
        {
            out.push(Warning::DialnormLost {
                track: t.track,
                dialnorm,
                to: encode.codec,
            });
        }
    }

    out
}

/// The Dolby Vision and the HDR10+ each video encode leaves behind. The
/// pass carries them only into HEVC, and only from an HEVC track of a
/// Matroska file. The track's HDR format and its first frame say what it
/// has. The probe reads no RPU out of an MP4 file
fn dynamic_metadata_losses(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for t in &spec.transforms {
        let Some(set) = t.intents.video() else {
            continue;
        };
        let (Some(encode), Some(probe)) = (set.encode, probes.get(t.track.source)) else {
            continue;
        };
        let Some(video) = probe.video(t.track.id) else {
            continue;
        };
        if encode_carries_dynamic_metadata(video, Some(set), &probe.container) {
            continue;
        }

        let profile = video.hdr.dolby_vision_profile();
        let first_frame_has_rpu = video.bitstream.as_ref().is_some_and(|frame| frame.dv_rpu);
        let lost = DynamicMetadata {
            dolby_vision: profile.is_some() || video.rpu.is_some() || first_frame_has_rpu,
            enhancement_layer: profile == Some(DvProfile::P7)
                || video.rpu.is_some_and(|rpu| rpu.profile == 7),
            hdr10plus: video.hdr == HdrFormat::Hdr10Plus || has_hdr10plus(video),
        };
        if lost.dolby_vision || lost.hdr10plus {
            out.push(Warning::DynamicMetadataLost {
                track: t.track,
                lost,
                to: encode.codec,
            });
        }
    }

    out
}

/// The FELs the spec leaves out of the output where each makes its
/// track's picture brighter. A conversion to 8.1 or to a MEL leaves the
/// FEL out. RPUs that are not the track's own leave it out too. A track
/// with an encode gets no warning here. An HEVC encode of a track with
/// both layers bakes its FEL unless the user picks the base layer
fn brighter_fel_drops(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for t in &spec.transforms {
        let Some(set) = t.intents.video() else {
            continue;
        };
        let (None, Some(dolby_vision)) = (set.encode, &set.dolby_vision) else {
            continue;
        };
        let Some(probe) = probes.get(t.track.source) else {
            continue;
        };
        let Some(video) = probe.video(t.track.id) else {
            continue;
        };
        if !fel_expands_brightness(video) {
            continue;
        }

        let by = match dolby_vision.target {
            target @ (DvTarget::Profile81 | DvTarget::Profile81Mapped | DvTarget::Mel) => {
                FelDroppedBy::Conversion(target)
            }
            DvTarget::Keep if dolby_vision.source != RpuSource::Track => FelDroppedBy::ReplacedRpus,
            DvTarget::Keep | DvTarget::Profile84 | DvTarget::Removed => continue,
        };
        let bakeable = dolby_vision.target == DvTarget::Profile81
            && dolby_vision.source == RpuSource::Track
            && has_bakeable_layers(video, &probe.container);
        out.push(Warning::BrighterFelDropped {
            track: t.track,
            by,
            bakeable,
        });
    }

    out
}

/// Kept image attachments players will not find
fn cover_naming(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input) = probes.first() else {
        return Vec::new();
    };

    input
        .attachments
        .iter()
        .filter(|a| spec.kept_attachments().any(|id| id == a.id))
        .filter(|a| a.is_image())
        .filter_map(|a| {
            let filename = a.filename.clone()?;
            (!is_cover_name(&filename)).then_some(Warning::CoverNaming { id: a.id, filename })
        })
        .collect()
}

/// Kept attachments an attached file will be stored beside under the
/// same name
fn name_clashes(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input) = probes.first() else {
        return Vec::new();
    };
    let attached: Vec<String> = spec
        .attached_files()
        .map(|(path, name)| attachment_name(path, name))
        .collect();

    input
        .attachments
        .iter()
        .filter(|a| spec.kept_attachments().any(|id| id == a.id))
        .filter_map(|a| {
            let filename = a.filename.clone()?;
            attached
                .contains(&filename)
                .then_some(Warning::NameClash { id: a.id, filename })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{Attachment, Track};
    use crate::spec::{AttachmentSelection, Downmix};
    use crate::testing::{attachment, audio, info, plan_context, subtitle, video};

    #[test]
    fn leaving_out_the_default_audio_track_is_warned_of() {
        let mut main = audio(1);
        main.common_mut().unwrap().default = true;
        let probe = info(vec![video(0), main, audio(2)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let warned = |spec: &RemuxSpec| {
            warnings(spec, &plan_context(&probe)).contains(&Warning::NoDefaultAudio)
        };

        assert!(!warned(&spec));
        spec.tracks.retain(|t| t.id != 1);
        assert!(warned(&spec));
        spec.tracks[1].default = Some(true);
        assert!(!warned(&spec), "another track is made the default");
    }

    fn lasting(track: Track, secs: f64) -> Track {
        match track {
            Track::Audio(mut a) => {
                a.common.duration_secs = Some(secs);
                Track::Audio(a)
            }
            Track::Subtitle(mut s) => {
                s.common.duration_secs = Some(secs);
                Track::Subtitle(s)
            }
            other => other,
        }
    }

    #[test]
    fn a_borrowed_track_far_from_the_input_is_flagged() {
        let mut input = info(vec![video(0), audio(1)]);
        input.container.duration_secs = Some(7200.0);
        let extra = info(vec![
            lasting(audio(0), 6900.0),
            lasting(audio(1), 7203.0),
            lasting(subtitle(2), 100.0),
        ]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("other.mkv".into(), &extra), Some(1));

        let found = warnings(
            &spec,
            &PlanContext {
                sources: vec![input.clone(), extra.clone()],
                ..PlanContext::default()
            },
        );
        assert_eq!(
            found,
            [Warning::DurationGap {
                track: TrackRef::new(1, 0),
                kind: TrackKind::Audio,
                secs: 6900.0,
                input_secs: 7200.0,
            }],
            "within the tolerance passes; subtitles are not checked"
        );
        assert_eq!(
            found[0].to_string(),
            "audio #A0 runs 1:55:00, the input 2:00:00"
        );
        assert_eq!(found[0].attachment(), None);

        let mut unknown = input.clone();
        unknown.container.duration_secs = None;
        assert!(
            warnings(
                &spec,
                &PlanContext {
                    sources: vec![unknown, extra],
                    ..PlanContext::default()
                }
            )
            .is_empty(),
            "nothing to compare against"
        );

        // a bare stream's length comes from its file
        let mut bare = info(vec![audio(0)]);
        bare.container.duration_secs = Some(3600.0);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("x.ac3".into(), &bare), Some(1));
        assert_eq!(
            warnings(
                &spec,
                &PlanContext {
                    sources: vec![input, bare],
                    ..PlanContext::default()
                }
            )
            .len(),
            1
        );
    }

    #[test]
    fn an_encode_is_warned_of_what_it_loses() {
        use crate::spec::{AudioEncode, TrackTransform};
        // TrueHD Atmos 7.1 #1, then AC-3 5.1 #2 and stereo #3, as recorded
        let probe = crate::testing::fixture("green-mile");
        let encode = |id, codec, bitrate_kbps| TrackTransform {
            track: TrackRef::input(id),
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps,
                    downmix: None,
                }),
                ..AudioIntents::default()
            }),
        };
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms = vec![
            encode(1, AudioCodec::Eac3, Some(1024)),
            encode(2, AudioCodec::Aac, Some(192)),
            encode(3, AudioCodec::Flac, None),
        ];

        let found = |spec: &RemuxSpec| -> Vec<Warning> {
            warnings(spec, &plan_context(&probe))
                .into_iter()
                .filter(|w| w.track().is_some_and(|t| t.source == 0))
                .collect()
        };
        let lines: Vec<String> = found(&spec).iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "audio #1 carries Dolby Atmos: encoding it to eac3 drops the objects",
                "audio #1 has 8 channels: encoding it to eac3 downmixes it to 6",
                "audio #2 is already lossy ac3: encoding it to aac lowers its quality further",
            ],
            "TrueHD is lossless, and FLAC loses nothing more"
        );
        assert_eq!(
            found(&spec)[0].track(),
            Some(TrackRef::input(1)),
            "its row shows it"
        );

        // Opus writes all eight channels
        spec.transforms = vec![encode(1, AudioCodec::Opus, Some(512))];
        let downmixed = |spec: &RemuxSpec| {
            let found = found(spec);
            found.iter().any(|w| matches!(w, Warning::Downmixed { .. }))
        };
        assert!(!downmixed(&spec));

        // a downmix that was asked for is no surprise
        let mut asked = encode(1, AudioCodec::Eac3, Some(1024));
        if let Intents::Audio(audio) = &mut asked.intents {
            audio.encode.as_mut().unwrap().downmix = Some(Downmix::Surround51);
        }
        spec.transforms = vec![asked];
        assert!(!downmixed(&spec));
    }

    #[test]
    fn a_video_encode_is_warned_of_the_dynamic_metadata_it_leaves_behind() {
        use crate::probe::BitstreamInfo;
        use crate::spec::{
            Preset, TrackTransform, VideoEncode, VideoEncoder, VideoIntents, X265Preset,
        };
        use crate::testing::{dolby_vision_7, hdr10, matroska_info};
        let encoded_to = |codec| {
            let preset = match codec {
                VideoCodec::Hevc => Preset::X265(X265Preset::Slow),
                VideoCodec::Av1 => Preset::SvtAv1(4),
            };
            let encode = VideoEncode {
                codec,
                encoder: VideoEncoder::Cpu,
                quality: 20,
                preset: Some(preset),
                crop: None,
                scale: None,
                fel: None,
                parallelism: None,
            };
            TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(VideoIntents {
                    encode: Some(encode),
                    ..VideoIntents::default()
                }),
            }
        };
        let lines = |probe: &MediaInfo, codec| -> Vec<String> {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            spec.transforms = vec![encoded_to(codec)];
            let found = warnings(&spec, &plan_context(probe));
            found.iter().map(ToString::to_string).collect()
        };
        let with_hdr10plus = |mut track: Track| {
            if let Track::Video(video) = &mut track {
                video.bitstream = Some(BitstreamInfo {
                    hdr10plus: true,
                    ..BitstreamInfo::default()
                });
            }
            track
        };

        // the pass carries HDR10+ into HEVC
        let plus = matroska_info(vec![with_hdr10plus(hdr10(0))]);
        assert!(lines(&plus, VideoCodec::Hevc).is_empty());
        assert_eq!(
            lines(&plus, VideoCodec::Av1),
            ["video #0 loses its HDR10+: AV1 does not carry it here"]
        );
        let p7 = matroska_info(vec![dolby_vision_7(0)]);
        assert_eq!(
            lines(&p7, VideoCodec::Av1),
            ["video #0 loses its Dolby Vision and enhancement layer: AV1 carries neither here"]
        );
        let all = matroska_info(vec![with_hdr10plus(dolby_vision_7(0))]);
        assert_eq!(
            lines(&all, VideoCodec::Av1),
            [
                "video #0 loses its Dolby Vision, enhancement layer and HDR10+: AV1 carries none of them here"
            ]
        );
        // a picture without dynamic metadata loses nothing
        assert!(lines(&matroska_info(vec![hdr10(0)]), VideoCodec::Av1).is_empty());

        // nothing reads them out of an MP4 file
        let mut mp4 = plus;
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        assert_eq!(
            lines(&mp4, VideoCodec::Hevc),
            [
                "video #0 loses its HDR10+: an encode carries it only from an HEVC track of a Matroska file"
            ]
        );
        let mut spec = RemuxSpec::keeping_all(&mp4, "in.mp4", "out.mkv");
        spec.transforms = vec![encoded_to(VideoCodec::Hevc)];
        let found = warnings(&spec, &plan_context(&mp4));
        assert_eq!(
            found[0].track(),
            Some(TrackRef::input(0)),
            "its row shows it"
        );
    }

    #[test]
    fn a_brighter_fel_left_out_without_a_bake_is_warned_of() {
        use crate::spec::{
            DolbyVision, FelUse, PeakSource, TrackTransform, VideoEncode, VideoIntents,
        };
        use crate::testing::{brighter_fel, matroska_info, x265_encode};

        let lines = |probe: &MediaInfo, set: VideoIntents| -> Vec<String> {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(set),
            }];
            let found = warnings(&spec, &plan_context(probe));
            found.iter().map(ToString::to_string).collect()
        };
        let dv_pass = |target, source| VideoIntents {
            dolby_vision: Some(DolbyVision {
                target,
                source,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        };
        let to = |target| dv_pass(target, RpuSource::Track);
        let fel = matroska_info(vec![brighter_fel(0)]);

        let dropped = "video #0 loses the brightness its FEL adds";
        assert_eq!(
            lines(&fel, to(DvTarget::Profile81)),
            [format!(
                "{dropped}: converting it to P8.1 drops the FEL. An encode bakes it in"
            )]
        );
        // a bake writes 8.1 alone, from the track's own RPUs
        assert_eq!(
            lines(&fel, to(DvTarget::Profile81Mapped)),
            [format!(
                "{dropped}: converting it to P8.1 mapped drops the FEL"
            )]
        );
        assert_eq!(
            lines(&fel, to(DvTarget::Mel)),
            [format!("{dropped}: converting it to P7 MEL drops the FEL")]
        );
        let file = RpuSource::File("scenes.bin".into());
        assert_eq!(
            lines(&fel, dv_pass(DvTarget::Profile81, file)),
            [format!("{dropped}: converting it to P8.1 drops the FEL")]
        );

        // RPUs that are not the track's own leave its FEL out too. The line
        // offers no bake
        let from_file = dv_pass(DvTarget::Keep, RpuSource::File("scenes.bin".into()));
        let replaced = format!("{dropped}: replacing its RPUs drops the FEL");
        assert_eq!(lines(&fel, from_file), [replaced.as_str()]);
        let generated = RpuSource::Hdr10Plus {
            peak: PeakSource::default(),
            file: None,
        };
        assert_eq!(lines(&fel, dv_pass(DvTarget::Keep, generated)), [replaced]);

        // only an HEVC track of a Matroska file is baked
        let mut bare = fel.clone();
        bare.container.format = Some("hevc".to_owned());
        assert_eq!(
            lines(&bare, to(DvTarget::Profile81)),
            [format!("{dropped}: converting it to P8.1 drops the FEL")]
        );

        // the FEL stays, or the user dropped Dolby Vision
        assert!(lines(&fel, to(DvTarget::Keep)).is_empty());
        assert!(lines(&fel, to(DvTarget::Removed)).is_empty());

        // an encode bakes the FEL, or encodes the base layer by the user's
        // choice
        let encoded = |fel_use| VideoIntents {
            encode: Some(VideoEncode {
                fel: fel_use,
                ..x265_encode()
            }),
            ..to(DvTarget::Profile81)
        };
        assert!(lines(&fel, encoded(None)).is_empty());
        assert!(lines(&fel, encoded(Some(FelUse::BaseLayer))).is_empty());

        // a FEL that only adds precision. The HDR10 metadata gives its L6
        // values
        let mut precise = fel.clone();
        if let Track::Video(video) = &mut precise.tracks[0] {
            let hdr10 = video.hdr10.as_mut().unwrap();
            (hdr10.max_cll, hdr10.max_fall) = (Some(5183), Some(1180));
            hdr10.max_luminance = Some(4000.0);
        }
        assert!(lines(&precise, to(DvTarget::Profile81)).is_empty());
        // a profile 8 track has no FEL
        let mut profile_8 = fel;
        if let Track::Video(video) = &mut profile_8.tracks[0] {
            let rpu = video.rpu.as_mut().unwrap();
            (rpu.profile, rpu.enhancement) = (8, None);
        }
        assert!(lines(&profile_8, to(DvTarget::Profile81)).is_empty());
    }

    #[test]
    fn an_encode_that_drops_a_dialnorm_is_warned_of() {
        use crate::spec::{AudioEncode, TrackTransform};
        let lines = |dialnorm: Option<i8>, codec: AudioCodec| -> Vec<String> {
            let mut eac3 = audio(1);
            if let Track::Audio(a) = &mut eac3 {
                a.common.codec = "eac3".to_owned();
                a.dialnorm = dialnorm;
            }
            let probe = info(vec![video(0), eac3]);
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::Audio(AudioIntents {
                    encode: Some(AudioEncode {
                        codec,
                        bitrate_kbps: None,
                        downmix: None,
                    }),
                    ..AudioIntents::default()
                }),
            }];
            let found = warnings(&spec, &plan_context(&probe));
            let lost = |w: &&Warning| matches!(w, Warning::DialnormLost { .. });
            found.iter().filter(lost).map(ToString::to_string).collect()
        };

        assert_eq!(
            lines(Some(-22), AudioCodec::Flac),
            [
                "audio #1 has a dialnorm of -22 dB: encoding it to flac plays it 9 dB louder on a receiver that applies dialnorm"
            ]
        );
        // AC-3 and E-AC-3 are written with it, and -31 changes nothing
        assert!(lines(Some(-22), AudioCodec::Ac3).is_empty());
        assert!(lines(Some(-22), AudioCodec::Eac3).is_empty());
        assert!(lines(Some(-31), AudioCodec::Flac).is_empty());
        assert!(lines(None, AudioCodec::Flac).is_empty());
    }

    fn named(id: u64, filename: &str, mimetype: &str) -> Attachment {
        let mut a = attachment(id);
        a.filename = Some(filename.to_owned());
        a.mimetype = Some(mimetype.to_owned());
        a
    }

    #[test]
    fn a_kept_image_off_the_cover_names_is_flagged() {
        let mut input = info(vec![video(0)]);
        input.attachments = vec![
            named(1, "poster.jpg", "image/jpeg"),
            named(2, "cover.png", "image/png"),
            named(3, "a.ttf", "font/ttf"),
        ];
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");

        let found = warnings(&spec, &plan_context(&input));
        assert_eq!(
            found,
            [Warning::CoverNaming {
                id: 1,
                filename: "poster.jpg".to_owned()
            }],
            "reserved names and non-images pass; no duration needed"
        );
        assert_eq!(found[0].track(), None);
        assert_eq!(found[0].attachment(), Some(1));
        assert_eq!(
            found[0].to_string(),
            "attachment #1 · poster.jpg not named cover.* or cover_land.*: players will not show it as cover art"
        );

        // a job that leaves the container alone carries no cover art
        let mut alone = spec.clone();
        alone.destination = crate::spec::Destination::Untouched;
        assert!(warnings(&alone, &plan_context(&input)).is_empty());

        // dropping it settles the matter
        spec.attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(1)));
        assert!(warnings(&spec, &plan_context(&input)).is_empty());
    }

    #[test]
    fn an_attached_name_a_kept_attachment_carries_is_flagged() {
        let mut input = info(vec![video(0)]);
        input.attachments = vec![
            named(1, "cover.png", "image/png"),
            named(2, "a.ttf", "font/ttf"),
        ];
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.attachments.extend([
            AttachmentSelection::Attach {
                path: "art.png".into(),
                name: Some("cover.png".to_owned()),
            },
            AttachmentSelection::Attach {
                path: "fonts/a.ttf".into(),
                name: None,
            },
        ]);

        let found = warnings(&spec, &plan_context(&input));
        assert_eq!(
            found,
            [
                Warning::NameClash {
                    id: 1,
                    filename: "cover.png".to_owned()
                },
                Warning::NameClash {
                    id: 2,
                    filename: "a.ttf".to_owned()
                },
            ],
            "the stored name counts, whether given or the file's own"
        );
        assert_eq!(found[0].attachment(), Some(1));
        assert_eq!(
            found[0].to_string(),
            "attachment #1 · cover.png attached again under this name: the output carries both, or one when the files are the same"
        );

        // excluding the input's copy settles it
        spec.attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(_)));
        assert!(warnings(&spec, &plan_context(&input)).is_empty());
    }
}
