use std::path::{Path, PathBuf};

use super::Step;
use super::graph::Node;
use crate::backends::dovi_tool;
use crate::changes;
use crate::job::Divergence;
use crate::probe::{
    ContainerInfo, DoviInfo, DvProfile, HdrFormat, MediaInfo, Track, TrackCommon, TrackKind,
    VideoTrack,
};
use crate::spec::{
    DolbyVision, Edit, Extraction, Intents, RemuxSpec, TrackFlag, TrackRef, TrackSelection,
    VideoIntents,
};

/// One track's conversion: the tool passes that make its stream what
/// the spec asks for. Each pass reads the previous pass's output
pub(crate) struct Conversion {
    pub(crate) track: TrackRef,
    pub(crate) kind: TrackKind,
    /// In the order the stream goes through them; never empty
    pub(crate) passes: Vec<Pass>,
    /// Whether the first pass reads the source file itself. A tool that
    /// reads Matroska takes the file's first track of the kind and no
    /// other, so any later track is extracted to a raw stream first
    pub(crate) direct: bool,
    /// The track's own extraction, if the spec has one. The last pass
    /// writes that file
    pub(crate) extraction: Option<PathBuf>,
}

/// One tool run over the stream
pub(crate) enum Pass {
    /// dovi_tool rewrites the RPUs for another profile
    DolbyVision(DolbyVision),
    // TODO: an HDR10+ drop rides on the same dovi_tool run; a pass of
    // another tool follows it
}

impl Pass {
    /// The passes `intents` need, in the order the stream goes through
    /// them.
    fn all(intents: &Intents) -> Vec<Pass> {
        match intents {
            Intents::Video(video) => video
                .dolby_vision
                .into_iter()
                .map(Pass::DolbyVision)
                .collect(),
        }
    }

    /// Whether the tool reads a Matroska file, taking its first track
    /// of the kind
    fn reads_matroska(&self) -> bool {
        match self {
            Pass::DolbyVision(_) => dovi_tool::READS_MATROSKA,
        }
    }

    /// The extension of the stream the pass writes. No pass changes the
    /// codec yet, so the stream it reads has the same
    pub(crate) fn extension(&self) -> &'static str {
        match self {
            Pass::DolbyVision(_) => dovi_tool::EXTENSION,
        }
    }

    fn step(&self, input: &Path, output: &Path) -> Step {
        match self {
            Pass::DolbyVision(DolbyVision::Profile81) => Step::Transform {
                args: dovi_tool::args(input, output),
            },
        }
    }
}

/// The conversions `spec` asks for
pub(crate) fn conversions(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Conversion> {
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
            let first_pass = passes.first()?;

            let first_of_kind = probe
                .selectable()
                .find(|(k, _)| *k == kind)
                .map(|(_, c)| u64::from(c.index));
            // a bare stream is the track itself, so any tool reads it
            let direct = probe.container.is_hevc_stream()
                || (first_pass.reads_matroska() && first_of_kind == Some(t.track.id));
            let extraction = spec.extracts.iter().find_map(|e| match e {
                Extraction::Track { track, path } if *track == t.track => Some(path.clone()),
                _ => None,
            });

            Some(Conversion {
                track: t.track,
                kind,
                passes,
                direct,
                extraction,
            })
        })
        .collect()
}

impl Conversion {
    /// The node of one of the passes, `input` to `output`
    pub(crate) fn node(&self, pass: &Pass, input: PathBuf, output: PathBuf) -> Node {
        Node {
            step: pass.step(&input, &output),
            reads: vec![input],
            writes: vec![output],
            rewrites: None,
            track: Some((self.track, self.kind)),
        }
    }
}

/// Internal state used to pass forward the ContainerInfo with a bare track.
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

/// The first disagreement between `video`, a track a conversion wrote,
/// and what `intents` asked for. `container` is the file the track is
/// in. A bare stream has no configuration record, so there only the RPU
/// names the profile
pub(crate) fn check(
    intents: &Intents,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> Option<Divergence> {
    let Intents::Video(VideoIntents {
        dolby_vision: Some(DolbyVision::Profile81),
    }) = intents
    else {
        return None;
    };
    let diverged = |field: &str, expected: String, actual: String| Divergence {
        track: None,
        field: field.to_owned(),
        expected,
        actual,
    };

    if !container.is_hevc_stream() {
        let expected = DvProfile::P8 { compat_id: 1 };
        if video.hdr != HdrFormat::DolbyVision(expected) {
            let actual = match video.hdr {
                HdrFormat::DolbyVision(p) => changes::profile(p),
                other => other.to_string(),
            };
            return Some(diverged("Dolby Vision", changes::profile(expected), actual));
        }
        if let Some(d) = &video.dovi
            && (!d.rpu_present || d.el_present)
        {
            return Some(diverged(
                "Dolby Vision layers",
                "BL+RPU".to_owned(),
                layers(d),
            ));
        }
    }
    let profile = video.rpu.map(|r| r.profile);
    (profile != Some(8)).then(|| {
        let actual = profile.map_or_else(|| "(none)".to_owned(), |p| p.to_string());
        diverged("RPU profile", "8".to_owned(), actual)
    })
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
    use crate::probe::TrackHeader;
    use crate::spec::TrackTransform;
    use crate::testing::{audio, info, video};

    fn dolby_vision(track: TrackRef, dolby_vision: Option<DolbyVision>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents { dolby_vision }),
        }
    }

    #[test]
    fn the_first_video_track_is_direct_and_a_later_one_is_not() {
        let probe = info(vec![audio(0), video(1), video(2)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::track(TrackRef::input(2), "second.hevc"));
        spec.transforms = vec![
            dolby_vision(TrackRef::input(1), Some(DolbyVision::Profile81)),
            dolby_vision(TrackRef::input(2), Some(DolbyVision::Profile81)),
            // nothing asked, an audio track, no track at all: none is a
            // conversion, and validate reports the last two
            dolby_vision(TrackRef::input(1), None),
            dolby_vision(TrackRef::input(0), Some(DolbyVision::Profile81)),
            dolby_vision(TrackRef::input(9), Some(DolbyVision::Profile81)),
        ];

        let found = conversions(&spec, &[probe]);
        let summary: Vec<(u64, usize, bool, Option<&str>)> = found
            .iter()
            .map(|t| {
                (
                    t.track.id,
                    t.passes.len(),
                    t.direct,
                    t.extraction.as_deref().and_then(|p| p.to_str()),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [(1, 1, true, None), (2, 1, false, Some("second.hevc"))]
        );
        assert!(found.iter().all(|t| t.kind == TrackKind::Video));
    }

    #[test]
    fn a_bare_stream_is_read_directly() {
        let mut probe = info(vec![video(0)]);
        probe.container.format = Some("hevc".to_owned());
        let mut spec = RemuxSpec::keeping_all(&probe, "in.hevc", "out.mkv");
        spec.transforms.push(dolby_vision(
            TrackRef::input(0),
            Some(DolbyVision::Profile81),
        ));

        assert!(conversions(&spec, &[probe])[0].direct);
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
}
