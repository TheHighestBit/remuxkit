use std::fmt;

use super::spec::{RemuxSpec, TrackKind, TrackRef, selectable};
use crate::probe::MediaInfo;
use crate::probe::display::format_duration;

/// How far a borrowed track's length may stray from the input's before it
/// looks like another cut, or the wrong file
pub const DURATION_TOLERANCE_SECS: f64 = 5.0;

/// Something about a kept track worth a look; never blocks the job
#[derive(Debug, Clone, PartialEq)]
pub enum Warning {
    /// A borrowed video or audio track's length disagrees with the input's
    DurationGap {
        track: TrackRef,
        kind: TrackKind,
        secs: f64,
        input_secs: f64,
    },
}

impl Warning {
    pub fn track(&self) -> TrackRef {
        match self {
            Warning::DurationGap { track, .. } => *track,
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
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::DurationGap { track, kind, .. } => {
                write!(f, "{kind} #{track} {}", self.detail())
            }
        }
    }
}

/// All the warnings a spec produces, given the probes of its sources.
pub fn warnings(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input_secs) = probes.first().and_then(|p| p.container.duration_secs) else {
        return Vec::new();
    };

    spec.tracks
        .iter()
        .filter(|t| t.source != 0 && matches!(t.kind, TrackKind::Video | TrackKind::Audio))
        .filter_map(|t| {
            let probe = probes.get(t.source)?;
            let track = probe
                .tracks
                .iter()
                .find(|track| selectable(track).is_some_and(|(id, ..)| id == t.id))?;
            // a bare stream's length is its file's
            let secs = track
                .common()?
                .duration_secs
                .or(probe.container.duration_secs)?;

            ((secs - input_secs).abs() > DURATION_TOLERANCE_SECS).then(|| Warning::DurationGap {
                track: t.track_ref(),
                kind: t.kind,
                secs,
                input_secs,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Track;
    use crate::remux::testutil::{audio, info, subtitle, video};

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

        let found = warnings(&spec, &[input.clone(), extra.clone()]);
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

        let mut unknown = input.clone();
        unknown.container.duration_secs = None;
        assert!(
            warnings(&spec, &[unknown, extra]).is_empty(),
            "nothing to compare against"
        );

        // a bare stream's length comes from its file
        let mut bare = info(vec![audio(0)]);
        bare.container.duration_secs = Some(3600.0);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("x.ac3".into(), &bare), Some(1));
        assert_eq!(warnings(&spec, &[input, bare]).len(), 1);
    }
}
