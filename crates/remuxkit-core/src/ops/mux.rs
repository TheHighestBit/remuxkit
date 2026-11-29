use std::collections::HashSet;
use std::path::Path;

use muxkit::AddedAttachment;

use super::graph::{Graph, Node};
use super::{Step, rewrite};
use crate::backends::mkvmerge;
use crate::changes::changes;
use crate::mux::{Mux, MuxedTrack};
use crate::plan::PlanContext;
use crate::probe::MediaInfo;
use crate::spec::{Destination, RemuxSpec, TrackRef, attachment_name};

/// Whether remuxkit's own muxer writes the output of `spec`. It does for a
/// new Matroska file that keeps tracks of a Matroska input alone, each as
/// the input has it. A converted, an encoded or a synced track, a track of
/// an extra and a WebM output keep the route they have
pub(crate) fn muxes(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    let (Destination::NewFile { path }, Some(input)) = (&spec.destination, probes.first()) else {
        return false;
    };
    if mkvmerge::wants_webm(path) || !input.container.is_matroska() {
        return false;
    }
    // the copy writes the file where it also converts or encodes for it
    if rewrite::copies(spec, probes) {
        return false;
    }

    // the muxer takes a track by the TrackNumber of its entry
    let numbered = |track: TrackRef| {
        let common = input.track(track.id).map(|(_, common)| common);
        track.source == 0 && !track.is_derived() && common.is_some_and(|c| c.number.is_some())
    };
    let as_it_is = |track: TrackRef| numbered(track) && spec.transform(track).is_none();

    spec.tracks.iter().all(|t| as_it_is(t.track_ref()))
}

/// A TrackUID that `taken` does not hold: drawn at random, or the lowest
/// number that is free where the system gives no random bytes
fn draw_uid(taken: &dyn Fn(u64) -> bool) -> u64 {
    for _ in 0..64 {
        match getrandom::u64() {
            Ok(uid) if uid != 0 && !taken(uid) => return uid,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    (1..).find(|uid| !taken(*uid)).unwrap_or(u64::MAX)
}

/// The tracks the output of `spec` keeps of `input`, in its order, each
/// with the UID the output gives it. A track keeps its UID. One without a
/// UID, or with the UID of an earlier track of the output, gets one drawn
/// here, so that verify knows which to expect
fn tracks(spec: &RemuxSpec, context: &PlanContext) -> Vec<MuxedTrack> {
    let input = &context.sources[0];
    let mut entries = rewrite::entry_edits(&changes(spec, context));
    let of_input: HashSet<u64> = (input.tracks.iter())
        .filter_map(|track| track.common()?.uid)
        .collect();
    let mut given: HashSet<u64> = HashSet::new();

    let mut tracks = Vec::with_capacity(spec.tracks.len());
    for selection in &spec.tracks {
        let common = input.track(selection.id).map(|(_, common)| common);
        let Some((common, number)) = common.and_then(|c| Some((c, c.number?))) else {
            continue;
        };

        let own = common.uid.filter(|uid| *uid != 0 && !given.contains(uid));
        // a drawn UID is no other track's of the input, kept or not: a
        // tag or a chapter of the input names its tracks by theirs
        let uid =
            own.unwrap_or_else(|| draw_uid(&|uid| given.contains(&uid) || of_input.contains(&uid)));
        given.insert(uid);
        tracks.push(MuxedTrack {
            number,
            label: selection.track_ref().to_string(),
            uid,
            drawn: own.is_none(),
            entry: entries.remove(&selection.track_ref()).unwrap_or_default(),
        });
    }

    tracks
}

/// Adds to `graph` the mux of the input of `spec` into `output`
pub(crate) fn add(graph: &mut Graph, spec: &RemuxSpec, context: &PlanContext, output: &Path) {
    let mut reads = vec![spec.input.clone()];
    reads.extend(spec.attached_files().map(|(path, _)| path.to_owned()));
    let attached = spec.attached_files().map(|(path, name)| AddedAttachment {
        path: path.to_owned(),
        name: attachment_name(path, name),
    });

    let mux = Mux {
        input: spec.input.clone(),
        output: output.to_owned(),
        tracks: tracks(spec, context),
        title: rewrite::title_edit(&changes(spec, context)),
        keep_chapters: spec.keep_chapters,
        attached: attached.collect(),
        kept_attachments: spec.kept_attachments().collect(),
    };
    graph.add(Node {
        step: Step::Mux(Box::new(mux)),
        reads,
        writes: vec![output.to_owned()],
        rewrites: None,
    });
}

/// The TrackUID the plan drew for a track of the output, by the track's
/// place in it, where a mux is among `steps`. Verify expects each
pub(crate) fn drawn_uids<'a>(mut steps: impl Iterator<Item = &'a Step>) -> Vec<(usize, u64)> {
    let mux = steps.find_map(|step| match step {
        Step::Mux(mux) => Some(mux),
        _ => None,
    });
    let tracks = mux.iter().flat_map(|mux| mux.tracks.iter().enumerate());
    let drawn = tracks.filter(|(_, track)| track.drawn);

    drawn.map(|(place, track)| (place, track.uid)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::compile;
    use crate::ops::graph::anchor;
    use crate::spec::{
        AudioIntents, DolbyVision, DvTarget, Edit, Intents, TrackSelection, TrackSync,
        TrackTransform, VideoIntents,
    };
    use crate::testing::{
        audio, dolby_vision_7, info, matroska_info, plan_context, subtitle, video,
    };

    /// A video, two audio tracks and a subtitle track, numbered 1 to 4 with
    /// the UIDs 101 to 104
    fn film() -> MediaInfo {
        matroska_info(vec![dolby_vision_7(0), audio(1), audio(2), subtitle(3)])
    }

    fn synced(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                sync: Some(TrackSync {
                    shift_ms: 40,
                    stretch: None,
                }),
                encode: None,
            }),
        }
    }

    fn to_profile_81(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        }
    }

    /// The muxer writes a new Matroska file of a Matroska input's tracks
    /// as they are. Whatever else a job asks for keeps the route it has
    #[test]
    fn the_muxer_takes_a_new_matroska_file_of_the_input_s_tracks_as_they_are() {
        let probe = film();
        let plain = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let edited = |edit: &dyn Fn(&mut RemuxSpec)| {
            let mut spec = plain.clone();
            edit(&mut spec);
            spec
        };
        let taken = |spec: &RemuxSpec, probes: &[MediaInfo]| muxes(spec, probes);
        let probes = [probe.clone()];

        assert!(taken(&plain, &probes));
        let reordered = edited(&|s| {
            s.tracks.reverse();
            s.tracks.pop();
            s.title = Edit::Set("Film".to_owned());
            s.keep_chapters = false;
        });
        assert!(taken(&reordered, &probes), "drops, an order and edits");
        // a pass over a dropped track writes nothing into the file
        let dropped = edited(&|s| {
            s.tracks.remove(0);
            s.transforms.push(to_profile_81(TrackRef::input(0)));
        });
        assert!(taken(&dropped, &probes), "a transform of a dropped track");

        let webm = edited(&|s| s.destination = Destination::new_file("out.webm"));
        assert!(!taken(&webm, &probes), "a WebM output");
        let in_place = edited(&|s| s.destination = Destination::InPlace);
        assert!(!taken(&in_place, &probes), "an edit in place");
        let sync = edited(&|s| s.transforms.push(synced(TrackRef::input(1))));
        assert!(!taken(&sync, &probes), "a synced track");
        let converted = edited(&|s| s.transforms.push(to_profile_81(TrackRef::input(0))));
        assert!(!taken(&converted, &probes), "a converted track");

        let extra = info(vec![audio(0)]);
        let borrowed = edited(&|s| {
            s.extras.push("extra.mka".into());
            let track = TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap();
            s.tracks.push(track);
        });
        let with_extra = [probe.clone(), extra.clone()];
        assert!(!taken(&borrowed, &with_extra), "a track of an extra");

        let mut mp4 = film();
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        assert!(!taken(&plain, &[mp4]), "an MP4 input");
        // the muxer takes a track by its entry's TrackNumber
        let mut unnumbered = film();
        unnumbered.tracks[2].common_mut().unwrap().number = None;
        assert!(!taken(&plain, &[unnumbered]), "a track without an entry");
    }

    /// A track keeps its UID. One without a UID, or with the UID of an
    /// earlier track of the output, gets one drawn: not 0, and no track's
    /// of the input, since the input's tags and chapters name its tracks
    /// by theirs
    #[test]
    fn a_track_keeps_its_uid_and_one_that_cannot_gets_one_drawn() {
        let mut probe = matroska_info(vec![video(0), audio(1), audio(2), subtitle(3)]);
        probe.tracks[1].common_mut().unwrap().uid = None;
        probe.tracks[2].common_mut().unwrap().uid = Some(0);
        probe.tracks[3].common_mut().unwrap().uid = Some(101);
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

        let tracks = tracks(&spec, &plan_context(&probe));
        let numbers: Vec<u64> = tracks.iter().map(|track| track.number).collect();
        assert_eq!(numbers, [1, 2, 3, 4]);
        let drawn: Vec<bool> = tracks.iter().map(|track| track.drawn).collect();
        assert_eq!(drawn, [false, true, true, true]);
        assert_eq!(tracks[0].uid, 101);
        let uids: HashSet<u64> = tracks.iter().map(|track| track.uid).collect();
        assert_eq!(uids.len(), 4, "each track has a UID of its own");
        assert!(!uids.contains(&0));

        // the second of two tracks with one UID keeps it once the first
        // is dropped
        let mut alone = spec.clone();
        alone.tracks.remove(0);
        let tracks = super::tracks(&alone, &plan_context(&probe));
        assert_eq!((tracks[2].uid, tracks[2].drawn), (101, false));
    }

    /// Verify expects the UID the plan drew for a track, at the track's
    /// place in the output
    #[test]
    fn verify_expects_each_uid_the_plan_drew() {
        let mut probe = matroska_info(vec![video(0), audio(1)]);
        probe.tracks[1].common_mut().unwrap().uid = None;
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let context = plan_context(&probe);
        let graph = compile(&spec, &context, anchor(&spec));
        let steps: Vec<&Step> = (graph.order().unwrap().into_iter())
            .map(|ix| &graph[ix].step)
            .collect();
        let [Step::Mux(mux)] = &steps[..] else {
            panic!("a plain remux is one step of the muxer");
        };
        let drawn = drawn_uids(steps.iter().copied());
        assert_eq!(drawn, [(1, mux.tracks[1].uid)]);
        let verified =
            |output: &MediaInfo| crate::ops::remux::verify(&spec, &context, output, &drawn);

        let mut output = probe.clone();
        output.tracks[1].common_mut().unwrap().uid = Some(drawn[0].1);
        assert_eq!(verified(&output), Vec::new());

        output.tracks[1].common_mut().unwrap().uid = Some(drawn[0].1 ^ 1);
        let found = verified(&output);
        let [divergence] = &found[..] else {
            panic!("one divergence, got {found:?}");
        };
        assert_eq!(
            (divergence.track, divergence.field.as_str()),
            (Some(1), "uid")
        );
        assert_eq!(divergence.expected, drawn[0].1.to_string());
    }
}
