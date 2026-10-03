use std::path::{Path, PathBuf};

use super::Step;
use super::graph::{Graph, Node};
use crate::backends::ffmpeg::{EncodeInput, EncodeOutput, EncodedTrack, encode_args};
use crate::probe::MediaInfo;
use crate::spec::{
    AudioEncode, Destination, Extraction, Intents, RemuxSpec, TrackRef, TrackSelection,
};

/// The file an encode run writes for the container step
pub(crate) struct Scratch {
    pub(crate) path: PathBuf,
    /// Each track of the file, in the file's order
    pub(crate) tracks: Vec<(TrackRef, AudioEncode)>,
}

/// Adds the encode run of mkvmerge file `source` to `graph`. One ffmpeg
/// reads the file once and makes every encode of its tracks. The encodes
/// the container keeps go into one scratch file, in the spec's track
/// order. That file is returned. Each encoded extraction goes to its own
/// path. A source without an encode gets no step
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    source: usize,
) -> Option<Scratch> {
    let probe = probes.get(source)?;
    let input = spec.source_path(source)?;
    let encoded = |track: TrackRef| {
        let encode = spec.transform(track).and_then(Intents::encode)?;
        let made = EncodedTrack {
            stream: track.id,
            encode,
            source: probe.audio(track.id)?,
        };

        Some((track, made))
    };

    // only a container written anew carries an encoded track
    let written_anew = matches!(spec.destination, Destination::NewFile { .. });
    let kept: Vec<(TrackRef, EncodedTrack)> = (spec.tracks.iter())
        .map(TrackSelection::track_ref)
        .filter(|track| written_anew && track.source == source)
        .filter_map(encoded)
        .collect();
    let extracted: Vec<(&Path, (TrackRef, EncodedTrack))> = (spec.extracts.iter())
        .filter_map(|e| match e {
            Extraction::Track { track, path } if track.source == source => {
                Some((path.as_path(), encoded(*track)?))
            }
            _ => None,
        })
        .collect();
    if kept.is_empty() && extracted.is_empty() {
        return None;
    }

    let scratch = (!kept.is_empty()).then(|| graph.scratch_path("mka"));
    let mut outputs = Vec::new();
    let mut tracks = Vec::new();
    if let Some(path) = &scratch {
        outputs.push(EncodeOutput::Scratch {
            path,
            start_secs: probe.container.start_secs,
            tracks: kept.iter().map(|(_, made)| *made).collect(),
        });
        tracks.push(kept.iter().map(|(track, _)| *track).collect());
    }
    for (path, (track, made)) in &extracted {
        outputs.push(EncodeOutput::Extraction { path, track: *made });
        tracks.push(vec![*track]);
    }

    let made = kept.iter().chain(extracted.iter().map(|(_, made)| made));
    let length = |(_, made): &(TrackRef, EncodedTrack)| {
        let own = made.source.common.duration_secs;
        own.or(probe.container.duration_secs)
    };
    let files = extracted.iter().map(|(path, _)| path.to_path_buf());
    graph.add(Node {
        step: Step::Encode {
            args: encode_args(&EncodeInput::File(input), &outputs),
            duration: made.filter_map(length).reduce(f64::max),
            tracks,
        },
        reads: vec![input.to_owned()],
        writes: scratch.iter().cloned().chain(files).collect(),
        rewrites: None,
    });

    Some(Scratch {
        path: scratch?,
        tracks: kept
            .into_iter()
            .map(|(track, made)| (track, made.encode))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;
    use crate::ops::tests::render;
    use crate::ops::{compile, graph};
    use crate::plan::{PlanContext, StepInfo, StepKind};
    use crate::probe::Track;
    use crate::spec::{
        AudioCodec, AudioIntents, DolbyVision, DvTarget, TrackSync, TrackTransform, VideoIntents,
    };
    use crate::testing::{audio, dolby_vision_7, matroska_info, plan_context, subtitle};

    /// A probed audio track of `codec`, with `secs` of `channels` channels
    fn sound(index: u32, codec: &str, channels: u32, layout: &str, secs: f64) -> Track {
        let Track::Audio(mut sound) = audio(index) else {
            unreachable!()
        };
        sound.common.codec = codec.to_owned();
        sound.common.language = Some("eng".to_owned());
        sound.common.duration_secs = Some(secs);
        sound.channels = Some(channels);
        sound.channel_layout = Some(layout.to_owned());
        sound.sample_rate = Some(48_000);

        Track::Audio(sound)
    }

    /// A Matroska film that starts 977 ms in: a profile 7 video, a TrueHD
    /// 7.1, an AC-3 5.1 with a dialnorm, and a subtitle
    fn film() -> MediaInfo {
        let truehd = sound(1, "truehd", 8, "7.1", 5400.0);
        let mut ac3 = sound(2, "ac3", 6, "5.1(side)", 5399.5);
        if let Track::Audio(ac3) = &mut ac3 {
            ac3.dialnorm = Some(-27);
        }
        let mut film = matroska_info(vec![dolby_vision_7(0), truehd, ac3, subtitle(3)]);
        film.container.start_secs = Some(0.977);

        film
    }

    fn encoding(track: TrackRef, codec: AudioCodec, bitrate_kbps: Option<u32>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps,
                    downmix: None,
                }),
                sync: None,
            }),
        }
    }

    /// The film kept whole in `out.mkv`, its TrueHD encoded to FLAC
    fn truehd_to_flac(probe: &MediaInfo) -> RemuxSpec {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
        spec.transforms = vec![encoding(TrackRef::input(1), AudioCodec::Flac, None)];
        spec
    }

    fn compiled(spec: &RemuxSpec, probe: &MediaInfo) -> Graph {
        compile(spec, &plan_context(probe), graph::anchor(spec))
    }

    #[test]
    fn a_kept_encode_feeds_the_remux_from_scratch() {
        let probe = film();
        let graph = compiled(&truehd_to_flac(&probe), &probe);
        let order = graph.order().unwrap();
        let &[encode, remux] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        let scratch = PathBuf::from("out.mkv.remuxkit-tmp.0.mka");
        assert_eq!(graph[encode].reads, [PathBuf::from("in.mkv")]);
        assert_eq!(graph[encode].writes, from_ref(&scratch));
        assert_eq!(
            graph[remux].reads,
            [PathBuf::from("in.mkv"), scratch.clone()]
        );
        assert_eq!(graph.freed_by(&order, 1), [scratch.as_path()]);
        assert_eq!(
            graph[encode].step.info(),
            StepInfo {
                title: "encode".to_owned(),
                verb: "encoding",
                engine: "ffmpeg",
                kind: StepKind::Transform,
                interruptible: true,
            }
        );
        let Step::Encode {
            duration, tracks, ..
        } = &graph[encode].step
        else {
            panic!("an encode");
        };
        assert_eq!(*duration, Some(5400.0));
        assert_eq!(*tracks, [[TrackRef::input(1)]]);
        insta::assert_snapshot!("kept", render(&graph));
    }

    #[test]
    fn an_encode_is_made_once_for_the_container_and_once_for_its_extraction() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "in.en.flac"),
            Extraction::track(TrackRef::input(2), "in.en.ac3"),
        ];
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[extract, encode, _] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };

        // mkvextract writes the AC-3 as it is, and ffmpeg the FLAC
        assert_eq!(graph[extract].writes, [PathBuf::from("in.en.ac3")]);
        let written = ["out.mkv.remuxkit-tmp.1.mka", "in.en.flac"].map(PathBuf::from);
        assert_eq!(graph[encode].writes, written);
        let Step::Encode { tracks, .. } = &graph[encode].step else {
            panic!("an encode");
        };
        assert_eq!(*tracks, [[TrackRef::input(1)], [TrackRef::input(1)]]);
        insta::assert_snapshot!("kept-and-extracted", render(&graph));

        // extracted alone, the container untouched: no scratch, and ffmpeg
        // is the only step that reads the TrueHD
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        let graph = compiled(&spec, &probe);
        assert_eq!(graph.order().unwrap().len(), 2);
        assert!(graph.scratch().is_empty());
        insta::assert_snapshot!("extracted-only", render(&graph));
    }

    #[test]
    fn one_run_makes_every_encode_of_a_source_in_the_specs_track_order() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        spec.transforms
            .push(encoding(TrackRef::input(2), AudioCodec::Opus, Some(256)));
        spec.select_tracks(&[0, 2, 1, 3].map(TrackRef::input))
            .unwrap();
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[encode, _] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        let Step::Encode {
            duration, tracks, ..
        } = &graph[encode].step
        else {
            panic!("an encode");
        };
        assert_eq!(*tracks, [[TrackRef::input(2), TrackRef::input(1)]]);
        assert_eq!(*duration, Some(5400.0), "the longer of the two");
        insta::assert_snapshot!("two-encodes", render(&graph));
    }

    #[test]
    fn each_source_has_a_run_and_a_scratch_of_its_own() {
        let probe = film();
        // a bare AC-3 file, whose track has no length of its own
        let mut extra = crate::testing::info(vec![sound(0, "ac3", 2, "stereo", 0.0)]);
        extra.tracks[0].common_mut().unwrap().duration_secs = None;
        extra.container.duration_secs = Some(5390.0);
        let mut spec = truehd_to_flac(&probe);
        let borrowed = spec.add_extra("extra.ac3".into(), &extra).unwrap();
        let borrowed = TrackRef {
            source: borrowed,
            id: 0,
        };
        spec.transforms
            .push(encoding(borrowed, AudioCodec::Opus, Some(128)));
        let context = PlanContext {
            sources: vec![probe, extra],
            ..PlanContext::default()
        };
        let graph = compile(&spec, &context, graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[input, extra, remux] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };

        let scratch = [0, 1].map(|k| PathBuf::from(format!("out.mkv.remuxkit-tmp.{k}.mka")));
        assert_eq!(graph[input].writes, scratch[..1]);
        assert_eq!(graph[extra].reads, [PathBuf::from("extra.ac3")]);
        assert_eq!(graph[extra].writes, scratch[1..]);
        let Step::Encode { duration, .. } = &graph[extra].step else {
            panic!("an encode");
        };
        assert_eq!(*duration, Some(5390.0), "the file's length");
        // the extra's only track is in its scratch, so mkvmerge never opens
        // the extra
        let [first, second] = scratch;
        assert_eq!(graph[remux].reads, [PathBuf::from("in.mkv"), first, second]);
        insta::assert_snapshot!("two-sources", render(&graph));
    }

    #[test]
    fn mkvmerge_syncs_the_encoded_track() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        if let Intents::Audio(audio) = &mut spec.transforms[0].intents {
            audio.sync = Some(TrackSync {
                shift_ms: -80,
                stretch: None,
            });
        }
        let graph = compiled(&spec, &probe);

        insta::assert_snapshot!("synced", render(&graph));
    }

    #[test]
    fn an_encode_runs_beside_a_dolby_vision_conversion() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
            }),
        });
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[encode, convert, remux] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };

        // each scratch is named after the step that writes it
        let scratch =
            ["0.mka", "1.hevc"].map(|k| PathBuf::from(format!("out.mkv.remuxkit-tmp.{k}")));
        assert_eq!(graph[encode].writes, scratch[..1]);
        assert_eq!(graph[convert].writes, scratch[1..]);
        let read = [
            PathBuf::from("in.mkv"),
            scratch[1].clone(),
            scratch[0].clone(),
        ];
        assert_eq!(graph[remux].reads, read);
        insta::assert_snapshot!("beside-dolby-vision", render(&graph));
    }

    #[test]
    fn an_in_place_job_encodes_its_extraction_before_the_edit() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        spec.destination = Destination::InPlace;
        spec.extracts = vec![Extraction::track(TrackRef::input(1), "in.en.flac")];
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[encode, edit] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        // the container keeps its TrueHD, so there is no scratch
        assert_eq!(graph[encode].writes, [PathBuf::from("in.en.flac")]);
        assert!(graph.scratch().is_empty());
        assert!(matches!(graph[edit].step, Step::EditInPlace { .. }));
    }
}
