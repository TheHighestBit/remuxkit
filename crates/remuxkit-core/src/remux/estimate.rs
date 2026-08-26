use super::spec::{RemuxSpec, selectable};
use crate::probe::MediaInfo;

/// Estimate of the output size
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Estimate {
    pub input_bytes: Option<u64>,
    pub output_bytes: Option<u64>,
}

impl Estimate {
    /// Bytes the remux sheds; `None` when either side is unknown
    pub fn saves(&self) -> Option<u64> {
        Some(self.input_bytes?.saturating_sub(self.output_bytes?))
    }
}

/// Container size minus every dropped track. Attachments have no size in
/// the probe, so dropping them does not count.
///
/// An in-place edit writes no new file, so its estimate is empty and the
/// frontends have nothing to show
pub fn estimate(spec: &RemuxSpec, probes: &[MediaInfo]) -> Estimate {
    if spec.in_place() {
        return Estimate {
            input_bytes: None,
            output_bytes: None,
        };
    }

    let probe = &probes[0];
    let input_bytes = probe.container.size_bytes;

    let dropped = probe.tracks.iter().filter_map(|t| {
        let (id, ..) = selectable(t)?;
        let kept = spec.tracks.iter().any(|s| s.id == id);
        (!kept).then(|| t.common()?.size_estimate())
    });
    // summing Options: None as soon as one is None
    let shed: Option<u64> = dropped.sum();

    Estimate {
        input_bytes,
        output_bytes: input_bytes
            .zip(shed)
            .map(|(input, shed)| input.saturating_sub(shed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remux::TrackRef;
    use crate::remux::spec::Destination;
    use crate::remux::testutil::{attachment, audio, info, video};
    use std::slice::from_ref;

    /// Video 0 (2 GB), audio 1 (100 MB), audio 2 (unknown), attachment 3
    fn probe() -> MediaInfo {
        let mut v = video(0);
        v.common_mut().unwrap().size_bytes = Some(2_000_000_000);
        let mut a1 = audio(1);
        a1.common_mut().unwrap().size_bytes = Some(100_000_000);
        let mut probe = info(vec![v, a1, audio(2), attachment(3)]);
        probe.container.size_bytes = Some(2_150_000_000);
        probe
    }

    #[test]
    fn in_place_estimates_nothing() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.destination = Destination::InPlace;
        assert_eq!(
            estimate(&spec, from_ref(&probe)),
            Estimate {
                input_bytes: None,
                output_bytes: None
            }
        );
    }

    #[test]
    fn keeping_everything_costs_the_input() {
        let probe = probe();
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let e = estimate(&spec, from_ref(&probe));
        assert_eq!(e.input_bytes, Some(2_150_000_000));
        assert_eq!(e.output_bytes, Some(2_150_000_000));
        assert_eq!(e.saves(), Some(0));
    }

    #[test]
    fn dropped_tracks_come_off_the_input() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[0, 2].map(TrackRef::input)).unwrap();
        spec.keep_attachments = false; // no size, does not count
        let e = estimate(&spec, from_ref(&probe));
        assert_eq!(e.output_bytes, Some(2_050_000_000));
        assert_eq!(e.saves(), Some(100_000_000));
    }

    #[test]
    fn an_unknown_dropped_track_makes_the_output_unknown() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[0, 1].map(TrackRef::input)).unwrap();
        let e = estimate(&spec, from_ref(&probe));
        assert_eq!(e.input_bytes, Some(2_150_000_000));
        assert_eq!(e.output_bytes, None);
        assert_eq!(e.saves(), None);

        let mut blind = probe;
        blind.container.size_bytes = None;
        let spec = RemuxSpec::keeping_all(&blind, "in.mkv", "out.mkv");
        assert_eq!(
            estimate(&spec, from_ref(&blind)),
            Estimate {
                input_bytes: None,
                output_bytes: None
            }
        );
    }
}
