use std::collections::BTreeMap;

use remuxkit_core::changes::{Change, TransformChange, profile, profile_and_layer};
use remuxkit_core::probe::display::codec_label;
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::spec::Hdr10Plus;

use crate::jobs::plural;

/// What a job does to several tracks or files, of which only the number is
/// told. They are told in this order, whatever order a file has its tracks
/// in, so that files with the same edits read the same
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Counted {
    Drop,
    Add,
    AddEncoded,
    Encode,
    Sync,
    Rename,
    SetLanguage,
    DropAttachment,
    Attach,
    ExtractRpus,
    ExtractHdr10Plus,
    Extract,
    /// Chapters or an attachment
    ExtractOther,
}

impl Counted {
    fn words(self, count: usize) -> String {
        let (verb, noun) = match self {
            Counted::Drop => ("drops", "track"),
            Counted::Add => ("adds", "track"),
            Counted::AddEncoded => ("adds", "encoded track"),
            Counted::Encode => ("encodes", "audio track"),
            Counted::Sync => ("syncs", "track"),
            Counted::Rename => ("renames", "track"),
            Counted::SetLanguage => ("sets", "language"),
            Counted::DropAttachment => ("drops", "attachment"),
            Counted::Attach => ("adds", "attachment"),
            Counted::Extract => ("extracts", "track"),
            Counted::ExtractOther => ("extracts", "file"),
            Counted::ExtractRpus => return "extracts RPUs".to_owned(),
            Counted::ExtractHdr10Plus => return "extracts HDR10+".to_owned(),
        };

        format!("{verb} {}", plural(count, noun))
    }
}

/// What a job of `changes` does, in one line: `P7 MEL → P8.1 · drops 2
/// tracks · new title`. What becomes of the video comes first
pub fn summary(changes: &[Change]) -> String {
    let mut named: Vec<String> = Vec::new();
    let mut counts: BTreeMap<Counted, usize> = BTreeMap::new();
    let mut others: Vec<&str> = Vec::new();
    for change in changes {
        let Change::Transform { track, change, .. } = change else {
            let other = match change {
                Change::Title { to: Some(_), .. } => "new title",
                Change::Title { to: None, .. } => "no title",
                Change::Reorder => "new track order",
                Change::Default { .. } | Change::Flag { .. } => "changes flags",
                Change::Chapters(_) => "changes chapters",
                counted => {
                    let counted = match counted {
                        Change::Drop { .. } => Counted::Drop,
                        Change::DropAttachment { .. } => Counted::DropAttachment,
                        Change::Add { track, .. } if track.is_derived() => Counted::AddEncoded,
                        Change::Add { .. } => Counted::Add,
                        Change::Attach { .. } => Counted::Attach,
                        Change::Name { .. } => Counted::Rename,
                        Change::Language { .. } => Counted::SetLanguage,
                        Change::Extract { .. } => Counted::Extract,
                        Change::ExtractRpu { .. } => Counted::ExtractRpus,
                        Change::ExtractHdr10Plus { .. } => Counted::ExtractHdr10Plus,
                        _ => Counted::ExtractOther,
                    };
                    *counts.entry(counted).or_default() += 1;
                    continue;
                }
            };
            others.push(other);
            continue;
        };

        let name = match change {
            TransformChange::DolbyVision {
                from,
                from_layer,
                to,
                to_layer,
            } => dolby_vision((*from, *from_layer), (*to, *to_layer)),
            TransformChange::VideoEncode {
                from,
                to,
                cropped,
                scaled,
                ..
            } => {
                let size = scaled.or(*cropped);
                let size = size.map(|(width, height)| format!(" {width}×{height}"));
                let (from, to) = (codec_label(from), codec_label(to.codec.probe_name()));

                format!("{from} → {to}{}", size.unwrap_or_default())
            }
            TransformChange::Hdr10Plus(Hdr10Plus::Drop) => "drops HDR10+".to_owned(),
            TransformChange::Hdr10Plus(Hdr10Plus::Measured) => "measures HDR10+".to_owned(),
            TransformChange::Hdr10Plus(Hdr10Plus::File(_)) => "HDR10+ from a file".to_owned(),
            // told by the Dolby Vision it makes
            TransformChange::RpuSource(_) => continue,
            TransformChange::ActiveArea { .. }
            | TransformChange::Level6 { .. }
            | TransformChange::CmVersion { .. } => "edits RPUs".to_owned(),
            // told where the copy is added
            TransformChange::AudioEncode { .. } if track.is_derived() => continue,
            TransformChange::AudioEncode { .. } => {
                *counts.entry(Counted::Encode).or_default() += 1;
                continue;
            }
            TransformChange::TrackSync(_) => {
                *counts.entry(Counted::Sync).or_default() += 1;
                continue;
            }
        };
        // two video tracks that become the same are told once
        if !named.contains(&name) {
            named.push(name);
        }
    }

    let counts = counts.into_iter();
    named.extend(counts.map(|(counted, count)| counted.words(count)));
    // the flags of several tracks are told once
    for other in others {
        if !named.iter().any(|of| of == other) {
            named.push(other.to_owned());
        }
    }

    named.join(" · ")
}

/// `P7 MEL → P8.1`. The layer is named, since a MEL and a FEL lose
/// different things
fn dolby_vision(
    (from, from_layer): (Option<DvProfile>, Option<Enhancement>),
    (to, to_layer): (Option<DvProfile>, Option<Enhancement>),
) -> String {
    match (from, to) {
        (Some(from), Some(to)) => format!(
            "{} → {}",
            profile_and_layer(from, from_layer),
            profile_and_layer(to, to_layer)
        ),
        (Some(from), None) => format!("removes {}", profile(from)),
        (None, Some(to)) => format!("adds {}", profile(to)),
        (None, None) => "Dolby Vision".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::plan::plan;
    use remuxkit_core::probe::TrackKind;
    use remuxkit_core::spec::{
        AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget, Edit, EncoderSettings,
        Intents, RemuxSpec, ScaleToFit, TrackRef, TrackSync, TrackTransform, VideoCodec,
        VideoEncode, VideoEncoder, VideoIntents,
    };
    use remuxkit_core::testing::{
        audio, dolby_vision_7, numbered_matroska_info, plan_context, subtitle,
    };

    use super::*;

    /// The summary of the job of a file with P7, two audio tracks and a
    /// subtitle track, after `edit`
    fn summary_after(edit: impl FnOnce(&mut RemuxSpec)) -> String {
        let tracks = vec![dolby_vision_7(0), audio(1), audio(2), subtitle(3)];
        let input = numbered_matroska_info(tracks);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        edit(&mut spec);

        summary(&plan(&spec, &plan_context(&input)).changes)
    }

    fn convert(spec: &mut RemuxSpec, target: DvTarget) {
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
    }

    fn drop(spec: &mut RemuxSpec, index: u64) {
        spec.tracks.retain(|kept| kept.id != index);
    }

    #[test]
    fn the_conversion_is_named_and_the_dropped_tracks_are_counted() {
        let line = summary_after(|spec| {
            convert(spec, DvTarget::Profile81);
            drop(spec, 3);
        });
        assert_eq!(line, "P7 FEL → P8.1 · drops 1 track");
    }

    #[test]
    fn dolby_vision_that_goes_away_is_named() {
        let line = summary_after(|spec| convert(spec, DvTarget::Removed));
        assert_eq!(line, "removes P7");
    }

    #[test]
    fn an_encode_is_told_with_the_size_it_makes() {
        let encode = |scale| {
            summary_after(|spec| {
                spec.transforms.push(TrackTransform {
                    track: TrackRef::input(0),
                    intents: Intents::Video(VideoIntents {
                        dolby_vision: None,
                        hdr10plus: None,
                        encode: Some(VideoEncode {
                            codec: VideoCodec::Av1,
                            encoder: VideoEncoder::Cpu,
                            settings: EncoderSettings::Simple {
                                quality: 30,
                                preset: None,
                                parallelism: None,
                            },
                            crop: None,
                            scale,
                            fel: None,
                        }),
                    }),
                });
            })
        };
        assert_eq!(encode(None), "test → AV1");

        let smaller = ScaleToFit {
            width: 1280,
            height: 720,
        };
        let told = encode(Some(smaller));
        assert_eq!(told, "test → AV1 1280×720");
    }

    #[test]
    fn an_encoded_copy_is_told_once() {
        let line = summary_after(|spec| {
            let mut copy = spec.tracks[1].clone();
            copy.derived = 1;
            for track in [copy.track_ref(), TrackRef::input(2)] {
                spec.transforms.push(TrackTransform {
                    track,
                    intents: Intents::Audio(AudioIntents {
                        encode: Some(AudioEncode {
                            codec: AudioCodec::Flac,
                            bitrate_kbps: None,
                            downmix: None,
                        }),
                        sync: None,
                    }),
                });
            }
            spec.tracks.insert(2, copy);
        });
        assert_eq!(line, "adds 1 encoded track · encodes 1 audio track");
    }

    #[test]
    fn the_same_edits_read_the_same_in_whatever_order_the_tracks_are() {
        let told = |renamed: u64, in_german: u64| {
            summary_after(|spec| {
                let mut tracks = spec.tracks.iter_mut();
                let track = tracks.find(|track| track.id == renamed).unwrap();
                track.name = Edit::Set("New".to_owned());
                let mut tracks = spec.tracks.iter_mut();
                let track = tracks.find(|track| track.id == in_german).unwrap();
                track.language = Some("de".to_owned());
            })
        };
        assert_eq!(told(1, 2), "renames 1 track · sets 1 language");
        assert_eq!(told(1, 2), told(2, 1));
    }

    #[test]
    fn what_becomes_of_the_tracks_comes_before_the_title() {
        let retitle = |spec: &mut RemuxSpec| spec.title = Edit::Set("New".to_owned());
        assert_eq!(summary_after(retitle), "new title");

        let line = summary_after(|spec| {
            retitle(spec);
            drop(spec, 2);
            drop(spec, 3);
        });
        assert_eq!(line, "drops 2 tracks · new title");
    }

    #[test]
    fn edits_of_what_is_said_of_the_tracks_are_told() {
        let line = summary_after(|spec| {
            for track in &mut spec.tracks[1..] {
                track.name = Edit::Set("New".to_owned());
                track.forced = Some(true);
            }
            spec.tracks[1].language = Some("de".to_owned());
            spec.transforms.push(TrackTransform {
                track: TrackRef::input(3),
                intents: Intents::of(TrackKind::Subtitle).with_sync(Some(TrackSync {
                    shift_ms: 250,
                    stretch: None,
                })),
            });
        });
        let told: Vec<&str> = line.split(" · ").collect();
        for part in [
            "renames 3 tracks",
            "sets 1 language",
            "syncs 1 track",
            "changes flags",
        ] {
            assert_eq!(told.iter().filter(|of| **of == part).count(), 1, "{line}");
        }
        assert_eq!(told.len(), 4, "{line}");
    }
}
