use std::path::{Path, PathBuf};

use super::Step;
use super::graph::Node;
use crate::backends::dovi_tool;
use crate::probe::{MediaInfo, TrackKind};
use crate::spec::{DolbyVision, Extraction, Intents, RemuxSpec, TrackRef};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{TrackTransform, VideoIntents};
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
}
