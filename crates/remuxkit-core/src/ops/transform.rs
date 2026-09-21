use std::path::{Path, PathBuf};

use super::Step;
use super::graph::Node;
use crate::changes;
use crate::dovi::{Conversion, StreamFormat};
use crate::job::Divergence;
use crate::probe::{
    ContainerInfo, DoviInfo, DvProfile, Enhancement, HdrFormat, MediaInfo, Track, TrackCommon,
    VideoTrack,
};
use crate::spec::{
    DolbyVision, DvTarget, Edit, Extraction, Hdr10Plus, Intents, RemuxSpec, TrackFlag, TrackRef,
    TrackSelection, VideoIntents,
};

/// One track's conversion: the passes that make its stream what the spec
/// asks for. Each pass reads the previous pass's output
pub(crate) struct Chain {
    pub(crate) track: TrackRef,
    /// In the order the stream goes through them; never empty
    pub(crate) passes: Vec<Pass>,
    /// The track's own extraction, if the spec has one. The last pass
    /// writes that file
    pub(crate) extraction: Option<PathBuf>,
}

/// One pass over the stream
pub(crate) enum Pass {
    /// The in-process pass over the RPUs and the HDR10+ SEI messages
    Dovi {
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
    },
    // TODO: a pass of another engine follows it
}

impl Pass {
    /// The passes `intents` need, in the order the stream goes through
    /// them
    fn all(intents: &Intents) -> Vec<Pass> {
        match intents {
            Intents::Video(video) => {
                if video.dolby_vision.is_none() && video.hdr10plus.is_none() {
                    return Vec::new();
                }
                vec![Pass::Dovi {
                    dolby_vision: video.dolby_vision.clone(),
                    hdr10plus: video.hdr10plus.clone(),
                }]
            }
            // a sync is applied by the muxer, so the stream is untouched
            // and no pass reads it
            Intents::Audio(_) | Intents::Subtitle(_) => Vec::new(),
        }
    }

    /// The extension of the stream the pass writes. No pass changes the
    /// codec yet, so the stream it reads has the same
    pub(crate) fn extension(&self) -> &'static str {
        match self {
            Pass::Dovi { .. } => "hevc",
        }
    }

    fn step(&self, input: &Path, output: &Path, format: StreamFormat, track: Option<u64>) -> Step {
        match self {
            Pass::Dovi {
                dolby_vision,
                hdr10plus,
            } => Step::Convert(Box::new(Conversion {
                input: input.to_owned(),
                format,
                track,
                output: Some(output.to_owned()),
                dolby_vision: dolby_vision.clone(),
                hdr10plus: hdr10plus.clone(),
                // TODO: the RPU and HDR10+ files, the extractions and generate are planned here
                rpu_in: None,
                hdr10plus_in: None,
                rpu_out: None,
                hdr10plus_out: None,
                generate: None,
            })),
        }
    }
}

/// The chains `spec` asks for
pub(crate) fn chains(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Chain> {
    spec.transforms
        .iter()
        .filter_map(|t| {
            let kind = t.intents.kind();
            let probe = probes.get(t.track.source)?;
            let (found, _) = probe.track(t.track.id)?;
            if found != kind {
                return None;
            }
            let passes = Pass::all(&t.intents);
            passes.first()?;
            let extraction = spec.extracts.iter().find_map(|e| match e {
                Extraction::Track { track, path } if *track == t.track => Some(path.clone()),
                _ => None,
            });

            Some(Chain {
                track: t.track,
                passes,
                extraction,
            })
        })
        .collect()
}

impl Chain {
    /// The node of one of the passes, `input` to `output`. `format` and
    /// `track` say where the input's stream is
    pub(crate) fn node(
        &self,
        pass: &Pass,
        input: PathBuf,
        output: PathBuf,
        format: StreamFormat,
        track: Option<u64>,
    ) -> Node {
        Node {
            step: pass.step(&input, &output, format, track),
            reads: vec![input],
            writes: vec![output],
            rewrites: None,
        }
    }
}

/// The spec the container step runs and its probes. Each converted track
/// moves to an extra of its own as track 0. Its `Keep` edits become the
/// source's values, since the bare stream has nothing to keep
pub(crate) fn lower(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    converted: &[(TrackRef, PathBuf)],
) -> (RemuxSpec, Vec<MediaInfo>) {
    let mut lowered = spec.clone();
    let mut probes = probes.to_vec();

    for (track, path) in converted {
        let video = probes
            .get(track.source)
            .and_then(|p| p.video(track.id))
            .cloned();
        let at = lowered.tracks.iter().position(|t| t.track_ref() == *track);
        let (Some(mut video), Some(at)) = (video, at) else {
            continue;
        };

        lowered.extras.push(path.clone());
        let selection = &mut lowered.tracks[at];
        selection.source = lowered.extras.len();
        selection.id = 0;
        selection.uid = None;
        resolve(selection, &video.common);

        video.common.index = 0;
        probes.push(MediaInfo {
            container: ContainerInfo {
                format: Some("hevc".to_owned()),
                ..ContainerInfo::default()
            },
            tracks: vec![Track::Video(Box::new(video))],
            attachments: Vec::new(),
        });
    }

    (lowered, probes)
}

/// Resolve user's edits with the source track's values
pub(crate) fn resolve(selection: &mut TrackSelection, source: &TrackCommon) {
    for flag in TrackFlag::ALL {
        let edit = selection.flag_mut(flag);
        if edit.is_none() {
            *edit = Some(flag.of(source));
        }
    }
    if selection.language.is_none() {
        selection.language = source
            .language_ietf
            .clone()
            .or_else(|| source.language.clone());
    }
    if selection.name == Edit::Keep {
        selection.name = source.title.clone().map_or(Edit::Keep, Edit::Set);
    }
}

/// The disagreements between `video`, a track a conversion wrote, and
/// what `intents` asked of `source`. `container` is the file the track
/// is in. A bare stream has no configuration record, so there only the
/// RPU speaks
pub(crate) fn check(
    intents: &Intents,
    source: &VideoTrack,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> Vec<Divergence> {
    let Intents::Video(VideoIntents {
        dolby_vision,
        hdr10plus,
    }) = intents
    else {
        // nothing to check for sync
        return Vec::new();
    };
    let mut out = Vec::new();
    let diverged = |field: &str, expected: String, actual: String| Divergence {
        track: None,
        field: field.to_owned(),
        expected,
        actual,
    };
    let none = || "(none)".to_owned();

    if let Some(dv) = dolby_vision {
        let from = match source.hdr {
            HdrFormat::DolbyVision(p) => Some(p),
            _ => None,
        };
        let expected = from.and_then(|p| dv.target.profile(p));
        let rpu = video.rpu;

        if !container.is_hevc_stream() {
            let actual = match video.hdr {
                HdrFormat::DolbyVision(p) => changes::profile(p),
                other => other.to_string(),
            };
            match expected {
                Some(profile) if video.hdr != HdrFormat::DolbyVision(profile) => {
                    out.push(diverged("Dolby Vision", changes::profile(profile), actual));
                }
                Some(_) => {
                    let layered = dv
                        .target
                        .enhancement(source.rpu.and_then(|r| r.enhancement))
                        .is_some();
                    if let Some(d) = &video.dovi
                        && (!d.rpu_present || d.el_present != layered)
                    {
                        let wanted = if layered { "BL+EL+RPU" } else { "BL+RPU" };
                        out.push(diverged(
                            "Dolby Vision layers",
                            wanted.to_owned(),
                            layers(d),
                        ));
                    }
                }
                None if matches!(video.hdr, HdrFormat::DolbyVision(_)) || video.dovi.is_some() => {
                    out.push(diverged("Dolby Vision", none(), actual));
                }
                None => {}
            }
        }

        match dv.target {
            DvTarget::Removed => {
                if rpu.is_some() {
                    out.push(diverged("RPU", none(), "present".to_owned()));
                }
            }
            target => {
                let number = expected.map(|p| match p {
                    DvProfile::P5 => 5,
                    DvProfile::P7 => 7,
                    DvProfile::P8 { .. } => 8,
                    DvProfile::Other(n) => n,
                });
                if let Some(number) = number
                    && rpu.map(|r| r.profile) != Some(number)
                {
                    let actual = rpu.map_or_else(none, |r| r.profile.to_string());
                    out.push(diverged("RPU profile", number.to_string(), actual));
                }
                let layer = rpu.and_then(|r| r.enhancement);
                if target == DvTarget::Mel && layer != Some(Enhancement::Mel) {
                    let actual = layer.map_or_else(none, |l| changes::enhancement(l).to_owned());
                    out.push(diverged("enhancement layer", "MEL".to_owned(), actual));
                }
                if let Some(area) = dv.active_area
                    && rpu.and_then(|r| r.active_area) != Some(area.offsets())
                {
                    let actual = rpu
                        .and_then(|r| r.active_area)
                        .map_or_else(none, changes::area);
                    out.push(diverged(
                        "active area",
                        changes::area(area.offsets()),
                        actual,
                    ));
                }
                if let Some(l6) = dv.level6
                    && rpu.and_then(|r| r.level6) != Some(l6)
                {
                    let actual = rpu
                        .and_then(|r| r.level6)
                        .map_or_else(none, |l| changes::level6(&l));
                    out.push(diverged("L6", changes::level6(&l6), actual));
                }
                if dv.cm_version.is_some() && rpu.map(|r| r.dm_version) != Some(1) {
                    let actual = rpu.map_or_else(none, |r| changes::cm(r.dm_version));
                    out.push(diverged("CM version", changes::cm(1), actual));
                }
            }
        }
    }

    if hdr10plus.is_some() && video.bitstream.as_ref().is_some_and(|b| b.hdr10plus) {
        out.push(diverged("HDR10+", none(), "present".to_owned()));
    }

    out
}

/// `BL+EL+RPU`: the layers the configuration record says are there
fn layers(d: &DoviInfo) -> String {
    let present = [
        ("BL", d.bl_present),
        ("EL", d.el_present),
        ("RPU", d.rpu_present),
    ];

    present
        .iter()
        .filter(|(_, present)| *present)
        .map(|(layer, _)| *layer)
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::slice::from_ref;

    use super::*;
    use crate::backends::mkvmerge;
    use crate::probe::{Level6, RpuInfo, TrackHeader};
    use crate::spec::{ActiveArea, CmVersion, TrackTransform};
    use crate::testing::{audio, dolby_vision_7, info, video};

    fn dolby_vision(track: TrackRef, dolby_vision: Option<DolbyVision>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision,
                hdr10plus: None,
            }),
        }
    }

    fn to81() -> Option<DolbyVision> {
        Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        })
    }

    #[test]
    fn every_video_transform_that_asks_for_something_is_a_chain_of_one_pass() {
        let probe = info(vec![audio(0), video(1), video(2)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::track(TrackRef::input(2), "second.hevc"));
        spec.transforms = vec![
            dolby_vision(TrackRef::input(1), to81()),
            dolby_vision(TrackRef::input(2), to81()),
            // nothing asked, an audio track, no track at all: none is a
            // chain, and validate reports the last two
            dolby_vision(TrackRef::input(1), None),
            dolby_vision(TrackRef::input(0), to81()),
            dolby_vision(TrackRef::input(9), to81()),
        ];

        let found = chains(&spec, &[probe]);
        let summary: Vec<(u64, usize, Option<&str>)> = found
            .iter()
            .map(|c| {
                (
                    c.track.id,
                    c.passes.len(),
                    c.extraction.as_deref().and_then(|p| p.to_str()),
                )
            })
            .collect();
        assert_eq!(summary, [(1, 1, None), (2, 1, Some("second.hevc"))]);

        // an HDR10+ drop alone is a pass too
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Video(VideoIntents {
                dolby_vision: None,
                hdr10plus: Some(Hdr10Plus::Drop),
            }),
        }];
        assert_eq!(chains(&spec, &[info(vec![audio(0), video(1)])]).len(), 1);
    }

    fn render(args: Vec<OsString>) -> String {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn lowering_moves_the_track_to_an_extra_that_declares_what_the_source_did() {
        let mut probe = info(vec![video(0), audio(1)]);
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.common.language = Some("eng".to_owned());
        v.common.language_ietf = Some("en".to_owned());
        v.common.title = Some("Main".to_owned());
        v.common.default = true;
        v.header = Some(TrackHeader {
            default_duration: Some(41_708_333),
            color_primaries: Some(9),
            color_transfer_characteristics: Some(16),
            color_matrix_coefficients: Some(9),
            color_range: Some(1),
            chroma_siting: Some("1,1".to_owned()),
            max_content_light: Some(1114),
            max_frame_light: Some(109),
            min_luminance: Some(0.005),
            max_luminance: Some(4000.0),
            chromaticity_coordinates: Some("0.68,0.32,0.265,0.69,0.15,0.06".to_owned()),
            white_color_coordinates: Some("0.3127,0.329".to_owned()),
        });
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let converted = [(
            TrackRef::input(0),
            PathBuf::from("out.mkv.remuxkit-tmp.0.hevc"),
        )];

        let (lowered, probes) = lower(&spec, from_ref(&probe), &converted);
        assert_eq!(
            lowered.extras,
            [PathBuf::from("out.mkv.remuxkit-tmp.0.hevc")]
        );
        let moved = &lowered.tracks[0];
        assert_eq!((moved.source, moved.id, moved.uid), (1, 0, None));
        assert_eq!(moved.language.as_deref(), Some("en"));
        assert_eq!(moved.name, Edit::Set("Main".to_owned()));
        assert_eq!((moved.default, moved.forced), (Some(true), Some(false)));
        assert!(probes[1].container.is_hevc_stream());
        insta::assert_snapshot!(
            "lowered-with-header",
            render(mkvmerge::args(&lowered, &probes))
        );

        // a source without a header has nothing to declare
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.header = None;
        let (lowered, probes) = lower(&spec, from_ref(&probe), &converted);
        insta::assert_snapshot!(
            "lowered-without-header",
            render(mkvmerge::args(&lowered, &probes))
        );
    }

    #[test]
    fn lowering_leaves_the_edits_the_spec_already_has() {
        let probe = info(vec![video(0)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.tracks[0].forced = Some(true);
        spec.tracks[0].language = Some("de".to_owned());
        spec.tracks[0].name = Edit::Clear;
        let converted = [(TrackRef::input(0), PathBuf::from("video.hevc"))];

        let (lowered, _) = lower(&spec, from_ref(&probe), &converted);
        let moved = &lowered.tracks[0];
        assert_eq!(moved.forced, Some(true));
        assert_eq!(moved.language.as_deref(), Some("de"));
        assert_eq!(moved.name, Edit::Clear);
        // only what was left alone comes from the source
        assert_eq!(moved.default, Some(false));
    }

    /// The lines of `check` on a bare stream whose RPU is `rpu`
    fn checked(dv: DolbyVision, rpu: Option<RpuInfo>) -> Vec<String> {
        let Track::Video(source) = dolby_vision_7(0) else {
            unreachable!()
        };
        let mut written = source.clone();
        written.rpu = rpu;
        written.hdr = HdrFormat::Hdr10;
        let bare = ContainerInfo {
            format: Some("hevc".to_owned()),
            ..ContainerInfo::default()
        };
        let intents = Intents::Video(VideoIntents {
            dolby_vision: Some(dv),
            hdr10plus: None,
        });
        check(&intents, &source, &written, &bare)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn each_target_and_edit_is_checked_against_the_rpu_written() {
        let Track::Video(source) = dolby_vision_7(0) else {
            unreachable!()
        };
        let fel = source.rpu.unwrap();
        let mel = RpuInfo {
            enhancement: Some(Enhancement::Mel),
            ..fel
        };
        let p81 = RpuInfo {
            profile: 8,
            enhancement: None,
            mapped: false,
            ..fel
        };
        let target = |target| DolbyVision {
            target,
            ..DolbyVision::default()
        };

        assert_eq!(
            checked(target(DvTarget::Mel), Some(mel)),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Mel), Some(fel)),
            ["enhancement layer: expected MEL, got FEL"]
        );
        assert_eq!(
            checked(target(DvTarget::Profile81), Some(p81)),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Profile81), Some(fel)),
            ["RPU profile: expected 8, got 7"]
        );
        assert_eq!(
            checked(target(DvTarget::Keep), Some(fel)),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Removed), None),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Removed), Some(p81)),
            ["RPU: expected (none), got present"]
        );

        let edited = DolbyVision {
            active_area: Some(ActiveArea::Crop),
            level6: Some(Level6 {
                max_display_mastering_luminance: 1000,
                min_display_mastering_luminance: 1,
                max_content_light_level: 900,
                max_frame_average_light_level: 300,
            }),
            cm_version: Some(CmVersion::V29),
            ..DolbyVision::default()
        };
        assert_eq!(
            checked(edited.clone(), Some(fel)),
            [
                "active area: expected 0/0/0/0, got 0/0/280/280",
                "L6: expected 1000/1/900/300, got 4000/50/5183/1180",
                "CM version: expected v2.9, got v4.0",
            ]
        );
        let applied = RpuInfo {
            active_area: Some([0; 4]),
            level6: edited.level6,
            dm_version: 1,
            ..fel
        };
        assert_eq!(checked(edited, Some(applied)), Vec::<String>::new());
    }
}
