use std::fmt;

use crate::cover::is_cover_name;
use crate::plan::PlanContext;
use crate::probe::display::format_duration;
use crate::probe::{MediaInfo, SpatialAudio, TrackKind};
use crate::spec::{AudioCodec, AudioIntents, Intents, RemuxSpec, TrackRef, attachment_name};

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
}

impl Warning {
    /// The track the warning is about
    pub fn track(&self) -> Option<TrackRef> {
        match self {
            Warning::DurationGap { track, .. }
            | Warning::LossyAgain { track, .. }
            | Warning::SpatialLost { track, .. }
            | Warning::Downmixed { track, .. }
            | Warning::DialnormLost { track, .. } => Some(*track),
            Warning::CoverNaming { .. } | Warning::NameClash { .. } => None,
        }
    }

    /// The input attachment the warning is about
    pub fn attachment(&self) -> Option<u64> {
        match self {
            Warning::DurationGap { .. }
            | Warning::LossyAgain { .. }
            | Warning::SpatialLost { .. }
            | Warning::Downmixed { .. }
            | Warning::DialnormLost { .. } => None,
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
            Warning::CoverNaming { .. } => {
                "not named cover.* or cover_land.*: players will not show it as cover art"
                    .to_owned()
            }
            Warning::NameClash { .. } => {
                "attached again under this name: the output will carry both".to_owned()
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
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::DurationGap { track, kind, .. } => {
                write!(f, "{kind} #{track} {}", self.detail())
            }
            Warning::CoverNaming { id, filename } | Warning::NameClash { id, filename } => {
                write!(f, "attachment #{id} · {filename} {}", self.detail())
            }
            Warning::LossyAgain { track, .. }
            | Warning::SpatialLost { track, .. }
            | Warning::Downmixed { track, .. }
            | Warning::DialnormLost { track, .. } => {
                write!(f, "{} #{track} {}", TrackKind::Audio, self.detail())
            }
        }
    }
}

/// All the warnings a spec produces
pub fn warnings(spec: &RemuxSpec, context: &PlanContext) -> Vec<Warning> {
    let probes = &context.sources;
    let mut out = duration_gaps(spec, probes);
    out.extend(encode_losses(spec, probes));
    // the attachment set only matters where a container is written
    if spec.destination.writes_container() {
        out.extend(cover_naming(spec, probes));
        out.extend(name_clashes(spec, probes));
    }

    out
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
                track: TrackRef { source: 1, id: 0 },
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
            "attachment #1 · cover.png attached again under this name: the output will carry both"
        );

        // excluding the input's copy settles it
        spec.attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(_)));
        assert!(warnings(&spec, &plan_context(&input)).is_empty());
    }
}
