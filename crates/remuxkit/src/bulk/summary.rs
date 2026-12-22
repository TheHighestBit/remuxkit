use remuxkit_core::changes::{Change, TransformChange, profile, profile_and_layer};
use remuxkit_core::probe::display::codec_label;
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::spec::Hdr10Plus;

use crate::jobs::plural;

/// What a job of `changes` does, in one line: `P7 MEL → P8.1 · drops 2
/// tracks · 1 other change`. The changes a season is edited for are named,
/// and the others are counted
pub fn summary(changes: &[Change]) -> String {
    let mut named: Vec<String> = Vec::new();
    let (mut encoded, mut dropped, mut added) = (0, 0, 0);
    let (mut extracted, mut others) = (0, 0);
    for change in changes {
        let Change::Transform { change, .. } = change else {
            match change {
                Change::Drop { .. } => dropped += 1,
                Change::Add { .. } => added += 1,
                Change::Extract { .. }
                | Change::ExtractAttachment { .. }
                | Change::ExtractRpu { .. }
                | Change::ExtractHdr10Plus { .. }
                | Change::ExtractChapters { .. } => extracted += 1,
                _ => others += 1,
            }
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
            TransformChange::AudioEncode { .. } => {
                encoded += 1;
                continue;
            }
            _ => {
                others += 1;
                continue;
            }
        };
        // two video tracks that become the same are told once
        if !named.contains(&name) {
            named.push(name);
        }
    }

    let counted = [
        ("encodes", encoded, "audio track"),
        ("drops", dropped, "track"),
        ("adds", added, "track"),
        ("extracts", extracted, "file"),
    ];
    let counted = counted.into_iter().filter(|(_, count, _)| *count > 0);
    named.extend(counted.map(|(verb, count, noun)| format!("{verb} {}", plural(count, noun))));
    if others > 0 {
        let noun = if named.is_empty() {
            "change"
        } else {
            "other change"
        };
        named.push(plural(others, noun));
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
    use remuxkit_core::spec::{
        DolbyVision, DvTarget, Edit, EncoderSettings, Intents, RemuxSpec, ScaleToFit, TrackRef,
        TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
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
    fn a_change_without_a_name_of_its_own_is_counted() {
        let retitle = |spec: &mut RemuxSpec| spec.title = Edit::Set("New".to_owned());
        assert_eq!(summary_after(retitle), "1 change");

        let line = summary_after(|spec| {
            retitle(spec);
            drop(spec, 2);
            drop(spec, 3);
        });
        assert_eq!(line, "drops 2 tracks · 1 other change");
    }
}
