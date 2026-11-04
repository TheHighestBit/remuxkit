use std::path::{Path, PathBuf};

use super::Step;
use super::graph::{Graph, Node};
use super::source_of_encode::level6_static_values;
use crate::backends::ffmpeg::{EncodeInput, EncodeOutput, EncodedTrack, encode_args};
use crate::job::Divergence;
use crate::matroska::extract::{SourceExtraction, TrackExtraction};
use crate::probe::{AudioTrack, ContainerInfo, MediaInfo, TrackCommon};
use crate::spec::{
    AudioCodec, AudioEncode, Destination, Encode, Extraction, RemuxSpec, TrackRef, TrackSelection,
    bakes_fel,
};
use crate::static_hdr10::StaticHdr10;

/// How far an encoded track's length may be from its source's, in seconds
pub(super) const LENGTH_SLACK_SECS: f64 = 1.0;

/// How far an encoded track's start may be from its source's, in seconds
pub(super) const START_SLACK_SECS: f64 = 0.05;

/// How late an encoded track may start when its sync moves its start
/// before 0, in seconds. mkvmerge drops every frame that begins before 0.
/// The track then starts with the first frame that begins after 0, which
/// can be a whole frame late. The longest frame ffmpeg writes is a
/// FLAC's, at 105 ms
const CUT_START_SLACK_SECS: f64 = 0.15;

/// The file an encode run writes for the steps after it
pub(crate) struct Scratch {
    pub(crate) path: PathBuf,
    /// When the source file starts, in seconds. ffmpeg counted the file's
    /// times from there
    pub(crate) file_start_secs: f64,
    /// Each track of the file, in the file's order
    pub(crate) tracks: Vec<(TrackRef, Encode)>,
}

impl Scratch {
    /// The Matroska number of `track` in the file. ffmpeg numbers the
    /// tracks it writes from 1
    pub(crate) fn number_of(&self, track: TrackRef) -> Option<u64> {
        let at = self.tracks.iter().position(|(held, _)| *held == track)?;

        Some(at as u64 + 1)
    }
}

/// The encodes a spec asks of the tracks of one source file
pub(crate) struct Encodes<'a> {
    /// The encoded tracks the container keeps, in the spec's track order
    pub(crate) kept: Vec<(TrackRef, EncodedTrack<'a>)>,
    /// The encoded extractions, each with the path it is written to
    pub(crate) extracted: Vec<(&'a Path, TrackRef, EncodedTrack<'a>)>,
}

impl<'a> Encodes<'a> {
    /// The encodes `spec` asks of the tracks of mkvmerge file `source`.
    /// `probe` is the probe of that file. Each encode reads its track as
    /// the stream that an ffmpeg reading the whole file numbers by the
    /// track's id. A baked track has no encode here, since its bake runs
    /// its own
    pub(crate) fn of(spec: &'a RemuxSpec, probe: &'a MediaInfo, source: usize) -> Encodes<'a> {
        let encoded = |track: TrackRef| {
            let intents = spec.transform(track)?;
            let made = match intents.encode()? {
                Encode::Audio(encode) => EncodedTrack::Audio {
                    stream: track.id,
                    encode,
                    source: probe.audio(track.id)?,
                },
                Encode::Video(encode) => {
                    let source = probe.video(track.id)?;
                    // a bake runs its own encode
                    if bakes_fel(encode, source, &probe.container) {
                        return None;
                    }

                    let into_webm = spec.keeps_in_webm(track);
                    let from_level6 =
                        level6_static_values(intents, source, &probe.container, into_webm);
                    EncodedTrack::Video {
                        stream: track.id,
                        encode,
                        source,
                        written_hdr10: from_level6.map(StaticHdr10::from),
                    }
                }
            };

            Some((track, made))
        };

        // only a container written anew carries an encoded track
        let written_anew = matches!(spec.destination, Destination::NewFile { .. });
        let kept = (spec.tracks.iter())
            .map(TrackSelection::track_ref)
            .filter(|track| written_anew && track.source == source)
            .filter_map(encoded)
            .collect();
        let extracted = (spec.extracts.iter())
            .filter_map(|e| match e {
                Extraction::Track { track, path } if track.source == source => {
                    encoded(*track).map(|(track, made)| (path.as_path(), track, made))
                }
                _ => None,
            })
            .collect();

        Encodes { kept, extracted }
    }
}

/// Adds the encode run of mkvmerge file `source` to `graph`. One ffmpeg
/// reads the file once and makes every encode of its tracks. The encodes
/// the container keeps, and the encodes a pass reads, go into one scratch
/// file. The kept ones come first, in the spec's track order. That file
/// is returned. A source without an encode gets no step.
///
/// An audio extraction is encoded on its own, to its own path. A video
/// track is encoded once. `read_by_a_pass` holds the video tracks whose
/// encodes a pass reads: a carry, or the pass of a GPU encode's patch. Such
/// a pass reads its track out of the scratch file, and writes the track's
/// extraction. The carry of a kept AV1 track writes a Matroska copy that
/// the extraction reads. The extraction writes a kept video track that no
/// pass reads out of the scratch file. ffmpeg writes the extraction of any
/// other video track. `carried` holds the tracks of `read_by_a_pass` whose
/// carry counts their frames
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    source: usize,
    read_by_a_pass: &[TrackRef],
    carried: &[TrackRef],
) -> Option<Scratch> {
    let probe = probes.get(source)?;
    let input = spec.source_path(source)?;
    let Encodes { kept, extracted } = Encodes::of(spec, probe, source);
    if kept.is_empty() && extracted.is_empty() {
        return None;
    }

    let is_video = |made: &EncodedTrack| matches!(made, EncodedTrack::Video { .. });
    let is_kept = |track: TrackRef| kept.iter().any(|(held, _)| *held == track);
    let mut in_scratch = kept.clone();
    let mut written_by_ffmpeg = Vec::new();
    let mut taken_from_scratch = Vec::new();
    for &(path, track, made) in &extracted {
        if !is_video(&made) {
            written_by_ffmpeg.push((path, track, made));
            continue;
        }

        match (is_kept(track), read_by_a_pass.contains(&track)) {
            (false, false) => written_by_ffmpeg.push((path, track, made)),
            (true, false) => taken_from_scratch.push((path, track)),
            (false, true) => in_scratch.push((track, made)),
            // the pass reads the kept encode, and writes the extraction.
            // The carry of a kept AV1 track leaves the extraction to the
            // extraction step
            (true, true) => {}
        }
    }

    let holds_video = in_scratch.iter().any(|(_, made)| is_video(made));
    let extension = if holds_video { "mkv" } else { "mka" };
    let scratch = (!in_scratch.is_empty()).then(|| graph.scratch_path(extension));
    let mut outputs = Vec::new();
    let mut tracks = Vec::new();
    if let Some(path) = &scratch {
        // ffmpeg moves the file's times to start at 0. The scratch's times
        // go where mkvmerge puts the times of the file's kept tracks
        let start = probe.container.start_secs.unwrap_or(0.0);
        outputs.push(EncodeOutput::Scratch {
            path,
            start_secs: Some(start + mkvmerge_shift_secs(spec, probe, source)),
            tracks: in_scratch.iter().map(|(_, made)| *made).collect(),
        });
        tracks.push(in_scratch.iter().map(|(track, _)| *track).collect());
    }

    for (path, track, made) in &written_by_ffmpeg {
        outputs.push(EncodeOutput::Extraction { path, track: *made });
        tracks.push(vec![*track]);
    }

    let scratch_encodes = in_scratch.iter().map(|(track, made)| (*track, made));
    let extraction_encodes = (written_by_ffmpeg.iter()).map(|(_, track, made)| (*track, made));
    let made: Vec<(TrackRef, &EncodedTrack)> = scratch_encodes.chain(extraction_encodes).collect();
    let length = |made: &EncodedTrack| {
        let own = made.source_common().duration_secs;
        own.or(probe.container.duration_secs)
    };
    // ffmpeg's progress counts the frames of the run's first video
    // stream. A carry counts the frames of its own track
    let first_video = made.iter().find_map(|(track, made)| match made {
        EncodedTrack::Video { source, .. } => Some((*track, *source)),
        EncodedTrack::Audio { .. } => None,
    });
    let counted = first_video
        .filter(|(track, _)| !carried.contains(track))
        .and_then(|(track, source)| {
            let frames = frames_ffmpeg_reads(&source.common, &probe.container)?;
            Some((track, frames))
        });
    let video_encoders = made.iter().filter_map(|(_, made)| made.video_encoder());
    let videos = (made.iter()).filter_map(|(track, made)| Some((*track, made.decoded_stream()?)));
    let files = (written_by_ffmpeg.iter()).map(|(path, ..)| path.to_path_buf());
    graph.add(Node {
        step: Step::Encode {
            args: encode_args(&EncodeInput::File(input), &outputs),
            duration: (made.iter())
                .filter_map(|(_, made)| length(made))
                .reduce(f64::max),
            tracks,
            counted,
            encoders: video_encoders.collect(),
            videos: videos.collect(),
        },
        reads: vec![input.to_owned()],
        writes: scratch.iter().cloned().chain(files).collect(),
        rewrites: None,
    });

    let scratch = Scratch {
        path: scratch?,
        file_start_secs: probe.container.start_secs.unwrap_or(0.0),
        tracks: (in_scratch.iter())
            .map(|(track, made)| (*track, made.encode()))
            .collect(),
    };
    if !taken_from_scratch.is_empty() {
        let tracks: Vec<TrackExtraction> = (taken_from_scratch.iter())
            .filter_map(|(path, track)| {
                Some(TrackExtraction {
                    number: scratch.number_of(*track)?,
                    label: track.to_string(),
                    path: path.to_path_buf(),
                })
            })
            .collect();
        let writes = tracks.iter().map(|t| t.path.clone()).collect();
        let extraction = SourceExtraction {
            source: scratch.path.clone(),
            tracks,
            attachments: Vec::new(),
        };
        graph.add(Node {
            step: Step::Extract(Box::new(extraction)),
            reads: vec![scratch.path.clone()],
            writes,
            rewrites: None,
        });
    }

    Some(scratch)
}

/// The frames of `source`, a track of a file in `container`, that ffmpeg's
/// encode reads. ffmpeg leaves out an MP4 track's frames outside its edit
/// list (`mov_fix_index`). The probe counts the blocks mkvmerge keeps of
/// it, so they are `None` for an MP4 track
// TODO: step 10 (the carry) counts them on the edits it takes, where ffmpeg keeps every frame
pub(crate) fn frames_ffmpeg_reads(source: &TrackCommon, container: &ContainerInfo) -> Option<u64> {
    source.frames.filter(|_| !container.is_mp4())
}

/// How far mkvmerge moves the times of the tracks `spec` selects from
/// file `source`, in seconds. `probe` is the probe of the file.
///
/// mkvmerge keeps a Matroska file's times. It moves an MP4's and an
/// MPEG-TS's so that the earliest track it reads starts at 0
pub(crate) fn mkvmerge_shift_secs(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> f64 {
    if probe.container.is_matroska() {
        return 0.0;
    }
    let kept = spec.tracks.iter().filter(|t| t.source == source);
    let starts = kept.filter_map(|t| probe.track(t.id)?.1.start_secs);
    let earliest = starts.reduce(f64::min).or(probe.container.start_secs);

    -earliest.unwrap_or(0.0)
}

/// What `check` needs to know of the output container to check an
/// encoded track's times in it
pub(crate) struct Placement {
    /// How far mkvmerge moves every time of the track, in seconds. That is
    /// the shift of the track's sync and the move of its file's times
    pub(crate) shift_secs: f64,
    /// When the first video track starts: in its source file, then in the
    /// output. `check` compares how long after the video the encoded
    /// track starts, in the source and in the output. `None` when either
    /// start is unknown. The track's start is then not checked
    pub(crate) video_starts: Option<(f64, f64)>,
}

/// What is wrong with `written`, the track ffmpeg made of `source` for
/// `encode`. The codec, the channels, the bit depth, the bitrate and the
/// length are checked. `placement` is given for a track in the container,
/// whose start is checked too. A file of its own has no start. A value
/// the probe does not know on either side is not checked
pub(crate) fn check(
    encode: &AudioEncode,
    source: &AudioTrack,
    written: &AudioTrack,
    placement: Option<&Placement>,
) -> Vec<Divergence> {
    let diverged = |field: &str, expected: String, actual: String| Divergence {
        track: None,
        field: field.to_owned(),
        expected,
        actual,
    };
    let codec = encode.codec;
    // a track of another codec is not the encode, and every other check
    // would only say so again
    if written.common.codec != codec.probe_name() {
        let expected = codec.probe_name().to_owned();
        return vec![diverged("codec", expected, written.common.codec.clone())];
    }

    let mut out = Vec::new();
    let channels = encode.encoded_channels(source.channels);
    if let (Some(expected), Some(actual)) = (channels, written.channels)
        && expected != actual
    {
        out.push(diverged(
            "channels",
            expected.to_string(),
            actual.to_string(),
        ));
    }

    // a lossless encode holds every bit of its source. It may hold more:
    // ffmpeg's FLAC is 16 or 24 bits wide
    if codec.is_lossless()
        && let (Some(expected), Some(actual)) = (source.bit_depth, written.bit_depth)
        && actual < expected
    {
        out.push(diverged(
            "bit depth",
            expected.to_string(),
            actual.to_string(),
        ));
    }

    // ffmpeg writes AC-3 and E-AC-3 at exactly the rate asked
    if matches!(codec, AudioCodec::Ac3 | AudioCodec::Eac3)
        && let (Some(kbps), Some(actual)) = (encode.bitrate_kbps, written.common.bit_rate)
    {
        let expected = u64::from(kbps) * 1000;
        if actual.abs_diff(expected) * 100 > expected {
            let actual = (actual + 500) / 1000;
            out.push(diverged(
                "bitrate",
                format!("{kbps} kbps"),
                format!("{actual} kbps"),
            ));
        }
    }

    // the start a track in the container is expected at: its source's,
    // moved by its sync
    let start = source.common.start_secs;
    let shifted = placement.zip(start).map(|(p, start)| start + p.shift_secs);
    // mkvmerge drops the audio a sync moves before 0, so the track is
    // that much shorter
    let dropped = shifted.map_or(0.0, |start| (-start).max(0.0));

    // an ADTS file stores no length. The probe guesses one from the
    // bitrate
    let stores_length = placement.is_some() || codec != AudioCodec::Aac;
    let length = written.common.duration_secs.map(|length| match placement {
        // the length of a track in the output is mkvmerge's tag, which
        // counts from the track's start
        Some(_) => length,
        // the length of a file of its own counts from 0. Only an Ogg
        // file starts later than that
        None => length - written.common.start_secs.unwrap_or(0.0).max(0.0),
    });
    if stores_length
        && let (Some((shortest, longest)), Some(actual)) = (length_bounds(&source.common), length)
    {
        let (shortest, longest) = (shortest - dropped, longest - dropped);
        if actual < shortest - LENGTH_SLACK_SECS || actual > longest + LENGTH_SLACK_SECS {
            out.push(diverged(
                "length",
                format!("{longest:.1} s"),
                format!("{actual:.1} s"),
            ));
        }
    }

    let video_starts = placement.and_then(|p| p.video_starts);
    if let (Some(shifted), Some(actual), Some((in_source, in_output))) =
        (shifted, written.common.start_secs, video_starts)
    {
        let expected = shifted.max(0.0) - in_source;
        let actual = actual - in_output;
        let late_by = if dropped > 0.0 {
            CUT_START_SLACK_SECS
        } else {
            START_SLACK_SECS
        };
        if actual < expected - START_SLACK_SECS || actual > expected + late_by {
            out.push(diverged(
                "start",
                format!("{expected:.3} s"),
                format!("{actual:.3} s"),
            ));
        }
    }

    out
}

/// The shortest and the longest a source track can be, going by its
/// probe. The length a probe reports for a Matroska track is a tag. It
/// counts from the track's start when mkvmerge wrote the file, and from 0
/// when ffmpeg did. The probe does not say which. So a track that starts
/// late is only known to be between the two
pub(super) fn length_bounds(source: &TrackCommon) -> Option<(f64, f64)> {
    let length = source.duration_secs?;
    let start = source.start_secs.unwrap_or(0.0).max(0.0);

    Some((length - start, length))
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;
    use crate::changes::{Change, changes};
    use crate::ops::tests::render;
    use crate::ops::{compile, graph};
    use crate::plan::{PlanContext, StepInfo, StepKind};
    use crate::probe::{Track, TrackKind};
    use crate::spec::{
        AudioCodec, AudioIntents, DolbyVision, DvTarget, Edit, Intents, TrackSync, TrackTransform,
        VideoIntents,
    };
    use crate::testing::{
        audio, dolby_vision_7, ffmpeg_to_file, matroska_info, plan_context, subtitle, video,
    };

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
    /// 7.1, an AC-3 5.1 with a dialnorm, and a subtitle. The subtitle has
    /// no UID, so the copy leaves the film to mkvmerge
    fn film() -> MediaInfo {
        let truehd = sound(1, "truehd", 8, "7.1", 5400.0);
        let mut ac3 = sound(2, "ac3", 6, "5.1(side)", 5399.5);
        if let Track::Audio(ac3) = &mut ac3 {
            ac3.dialnorm = Some(-27);
        }
        let mut film = matroska_info(vec![dolby_vision_7(0), truehd, ac3, subtitle(3)]);
        film.container.start_secs = Some(0.977);
        film.tracks[3].common_mut().unwrap().uid = None;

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
    fn an_mp4_s_tracks_keep_their_distance_when_the_earliest_is_encoded() {
        // mkvmerge starts an MP4 at the earliest track it reads. With the
        // AAC encoded, it reads the video alone
        let mut probe = matroska_info(vec![video(0), sound(1, "aac", 2, "stereo", 60.0)]);
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        probe.container.start_secs = Some(0.5);
        probe.tracks[0].common_mut().unwrap().start_secs = Some(0.583);
        probe.tracks[1].common_mut().unwrap().start_secs = Some(0.5);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
        spec.transforms = vec![encoding(TrackRef::input(1), AudioCodec::Flac, None)];

        let rendered = render(&compiled(&spec, &probe));
        assert!(!rendered.contains("-output_ts_offset"), "{rendered}");
        assert!(rendered.contains("--sync 0:83"), "{rendered}");
    }

    /// An MP4 track's name is its `udta/name`, which mkvmerge gives its
    /// copy. ffmpeg writes no name into an encode
    #[test]
    fn an_encoded_mp4_track_is_named_as_mkvmerge_names_its_copy() {
        let dir = tempfile::tempdir().unwrap();
        let sine = ["-f", "lavfi", "-i", "sine=duration=0.2", "-c:a", "aac"];
        let titled = ["-metadata:s:a:0", "title=Commentary"];
        let path = ffmpeg_to_file(dir.path(), "in.mp4", &[&sine[..], &titled].concat());
        let probe = crate::testing::probed(&path);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
        spec.transforms = vec![encoding(TrackRef::input(0), AudioCodec::Flac, None)];

        let rendered = render(&compiled(&spec, &probe));
        assert!(rendered.contains("--track-name 0:Commentary"), "{rendered}");

        // the name a clear takes off is the copy's
        spec.tracks[0].name = Edit::Clear;
        let cleared = Change::Name {
            track: TrackRef::input(0),
            kind: TrackKind::Audio,
            from: Some("Commentary".to_owned()),
            to: None,
        };
        assert!(changes(&spec, &plan_context(&probe)).contains(&cleared));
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

        // the extraction writes the AC-3 as it is, and ffmpeg the FLAC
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
    fn a_derived_track_is_made_beside_its_source_track() {
        let probe = film();
        let derived = TrackRef::input(1).nth_derived(1);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.keep_derived(derived, from_ref(&probe)).unwrap();
        spec.transforms = vec![encoding(derived, AudioCodec::Ac3, Some(640))];
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[encode, _] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        let Step::Encode { tracks, .. } = &graph[encode].step else {
            panic!("an encode");
        };
        assert_eq!(*tracks, [[derived]]);
        insta::assert_snapshot!("derived", render(&graph));

        // both extracted: the extraction writes the TrueHD, and ffmpeg the
        // AC-3 it makes of it
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "in.en.thd"),
            Extraction::track(derived, "in.en.ac3"),
        ];
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[extract, encode, _] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };
        assert_eq!(graph[extract].writes, [PathBuf::from("in.en.thd")]);
        let written = ["out.mkv.remuxkit-tmp.1.mka", "in.en.ac3"].map(PathBuf::from);
        assert_eq!(graph[encode].writes, written);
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
        let borrowed = TrackRef::new(borrowed, 0);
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
                encode: None,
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

    /// A probed track of `codec` that starts at `start`. Its probe gives
    /// it a length of `secs`
    fn probed(codec: &str, channels: u32, start: f64, secs: f64) -> AudioTrack {
        let Track::Audio(mut probed) = sound(1, codec, channels, "5.1", secs) else {
            unreachable!()
        };
        probed.common.start_secs = Some(start);

        probed
    }

    fn encode(codec: AudioCodec, bitrate_kbps: Option<u32>) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        }
    }

    /// A track in a container whose video starts at 0, as its source's does
    fn placed(shift_secs: f64) -> Placement {
        Placement {
            shift_secs,
            video_starts: Some((0.0, 0.0)),
        }
    }

    fn lines(
        encode: AudioEncode,
        source: &AudioTrack,
        written: &AudioTrack,
        placement: Option<&Placement>,
    ) -> Vec<String> {
        let found = check(&encode, source, written, placement);
        found.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn an_encode_is_checked_by_its_codec_channels_depth_and_rate() {
        let none = Vec::<String>::new();
        let at_0 = placed(0.0);
        let mut truehd = probed("truehd", 8, 0.0, 5400.0);
        truehd.bit_depth = Some(24);
        let flac = encode(AudioCodec::Flac, None);
        let mut made = probed("flac", 8, 0.0, 5400.02);
        made.bit_depth = Some(24);
        assert_eq!(lines(flac, &truehd, &made, Some(&at_0)), none);

        // the track as it was: only the codec is named
        assert_eq!(
            lines(flac, &truehd, &truehd, Some(&at_0)),
            ["codec: expected flac, got truehd"]
        );

        // a FLAC holds every bit of its source, and may hold more
        made.bit_depth = Some(16);
        assert_eq!(
            lines(flac, &truehd, &made, Some(&at_0)),
            ["bit depth: expected 24, got 16"]
        );
        truehd.bit_depth = Some(20);
        made.bit_depth = Some(24);
        assert_eq!(lines(flac, &truehd, &made, Some(&at_0)), none);
        truehd.bit_depth = None;
        made.bit_depth = Some(16);
        assert_eq!(lines(flac, &truehd, &made, Some(&at_0)), none, "unknown");

        // AC-3 writes six channels at most, at exactly its rate
        let ac3 = encode(AudioCodec::Ac3, Some(640));
        let mut made = probed("ac3", 6, 0.0, 5400.0);
        made.common.bit_rate = Some(639_000);
        assert_eq!(lines(ac3, &truehd, &made, Some(&at_0)), none);
        made.channels = Some(8);
        made.common.bit_rate = Some(448_000);
        assert_eq!(
            lines(ac3, &truehd, &made, Some(&at_0)),
            [
                "channels: expected 6, got 8",
                "bitrate: expected 640 kbps, got 448 kbps"
            ]
        );

        // a downmix that was asked for
        let stereo = AudioEncode {
            downmix: Some(crate::spec::Downmix::Stereo),
            ..encode(AudioCodec::Opus, Some(128))
        };
        let made = probed("opus", 6, 0.0, 5400.0);
        assert_eq!(
            lines(stereo, &truehd, &made, Some(&at_0)),
            ["channels: expected 2, got 6"]
        );
    }

    #[test]
    fn an_encoded_tracks_times_follow_its_source_and_its_sync() {
        let none = Vec::<String>::new();
        // an AC-3 that starts a second in and runs for three, as mkvmerge
        // tags it. The times below are the shipped tools' own
        let source = probed("ac3", 6, 1.0, 3.008);
        let opus = encode(AudioCodec::Opus, Some(256));
        let made = |start, secs| probed("opus", 6, start, secs);

        let unsynced = placed(0.0);
        let clean = made(1.001, 3.009);
        assert_eq!(lines(opus, &source, &clean, Some(&unsynced)), none);
        assert_eq!(
            lines(opus, &source, &made(1.2, 3.009), Some(&unsynced)),
            ["start: expected 1.000 s, got 1.200 s"]
        );
        assert_eq!(
            lines(opus, &source, &made(1.001, 0.5), Some(&unsynced)),
            ["length: expected 3.0 s, got 0.5 s"]
        );

        // a second and a half later
        let later = placed(1.5);
        assert_eq!(
            lines(opus, &source, &made(2.501, 3.009), Some(&later)),
            none
        );
        assert_eq!(
            lines(opus, &source, &clean, Some(&later)),
            ["start: expected 2.500 s, got 1.001 s"]
        );

        // a second and a half earlier: mkvmerge drops the half second that
        // falls before 0, in whole frames. A FLAC's first kept frame
        // started 76 ms in
        let earlier = placed(-1.5);
        assert_eq!(
            lines(opus, &source, &made(0.001, 2.509), Some(&earlier)),
            none
        );
        let flac = encode(AudioCodec::Flac, None);
        let cut = probed("flac", 6, 0.076, 2.427);
        assert_eq!(lines(flac, &source, &cut, Some(&earlier)), none);
        assert_eq!(
            lines(opus, &source, &clean, Some(&earlier)),
            ["start: expected 0.000 s, got 1.001 s"]
        );
        assert_eq!(
            lines(opus, &source, &made(0.001, 0.2), Some(&earlier)),
            ["length: expected 2.5 s, got 0.2 s"]
        );

        // a file cut from a longer one: every track starts 977 ms later,
        // in the source and in the output
        let cut_source = probed("ac3", 6, 1.977, 3.008);
        let in_cut = Placement {
            shift_secs: 0.0,
            video_starts: Some((0.977, 0.977)),
        };
        let kept = made(1.978, 3.009);
        assert_eq!(lines(opus, &cut_source, &kept, Some(&in_cut)), none);
        // the output's video moved to 0 and the audio stayed
        let video_moved = Placement {
            shift_secs: 0.0,
            video_starts: Some((0.977, 0.0)),
        };
        assert_eq!(
            lines(opus, &cut_source, &kept, Some(&video_moved)),
            ["start: expected 1.000 s, got 1.978 s"]
        );

        // a video start the probe does not know leaves the start unchecked
        let unknown = Placement {
            shift_secs: 0.0,
            video_starts: None,
        };
        assert_eq!(
            lines(opus, &source, &made(2.0, 3.009), Some(&unknown)),
            none
        );
    }

    #[test]
    fn a_late_tracks_length_may_count_from_0_or_from_its_start() {
        let none = Vec::<String>::new();
        let flac = encode(AudioCodec::Flac, None);
        let at_0 = placed(0.0);
        // ten minutes of audio that start half a minute in. ffmpeg tags
        // the track with its end, and mkvmerge with its length
        let by_ffmpeg = probed("ac3", 6, 30.0, 630.0);
        let by_mkvmerge = probed("ac3", 6, 30.0, 600.0);
        let made = probed("flac", 6, 30.0, 600.0);
        let half = probed("flac", 6, 30.0, 300.0);

        assert_eq!(lines(flac, &by_ffmpeg, &made, Some(&at_0)), none);
        assert_eq!(lines(flac, &by_mkvmerge, &made, Some(&at_0)), none);
        assert_eq!(
            lines(flac, &by_ffmpeg, &half, Some(&at_0)),
            ["length: expected 630.0 s, got 300.0 s"]
        );
        assert_eq!(
            lines(flac, &by_mkvmerge, &half, Some(&at_0)),
            ["length: expected 600.0 s, got 300.0 s"]
        );

        // an Ogg file keeps the start and stores the end
        let opus = encode(AudioCodec::Opus, Some(256));
        let ogg = probed("opus", 6, 30.0, 630.0);
        assert_eq!(lines(opus, &by_mkvmerge, &ogg, None), none);
        assert_eq!(lines(opus, &by_ffmpeg, &ogg, None), none);
        assert_eq!(
            lines(opus, &by_mkvmerge, &probed("opus", 6, 30.0, 330.0), None),
            ["length: expected 600.0 s, got 300.0 s"]
        );
    }

    #[test]
    fn a_file_of_its_own_has_no_start_and_an_adts_file_no_length() {
        let none = Vec::<String>::new();
        let source = probed("ac3", 6, 1.0, 3.008);

        // a bare FLAC starts at 0 wherever its track did
        let flac = encode(AudioCodec::Flac, None);
        let bare = probed("flac", 6, 0.0, 3.003);
        assert_eq!(lines(flac, &source, &bare, None), none);
        assert_eq!(
            lines(flac, &source, &probed("flac", 6, 0.0, 0.5), None),
            ["length: expected 3.0 s, got 0.5 s"]
        );

        // the probe guesses an ADTS file's length from its bitrate
        let aac = encode(AudioCodec::Aac, Some(256));
        let guessed = probed("aac", 6, 0.0, 9.9);
        assert_eq!(lines(aac, &source, &guessed, None), none);
        // a Matroska track of AAC has its length stored
        let kept = probed("aac", 6, 1.0, 9.9);
        assert_eq!(
            lines(aac, &source, &kept, Some(&placed(0.0))),
            ["length: expected 3.0 s, got 9.9 s"]
        );
    }
}
