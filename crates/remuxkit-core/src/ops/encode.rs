use std::path::{Path, PathBuf};

use super::Step;
use super::graph::{Graph, Node};
use super::mkvmerge_move::{
    encode_offset_micros, ffmpeg_first_frame_shift_nanos, unkept_encode_offset_micros,
};
use super::source_of_encode::level6_static_values;
use crate::backends::ffmpeg::{EncodeInput, EncodeOutput, EncodedTrack, encode_args};
use crate::dovi::{Failure, FfmpegIvf};
use crate::extract::{SourceContainer, SourceExtraction, TrackExtraction, TrackFile};
use crate::job::JobError;
use crate::probe::{ContainerInfo, MediaInfo, Mp4Answer, Mp4Feature, TrackCommon};
use crate::spec::{
    Destination, Encode, Extraction, RemuxSpec, TrackRef, TrackSelection, bakes_fel,
};
use crate::static_hdr10::StaticHdr10;

/// How far an encoded track's length may be from its source's, in seconds
pub(super) const LENGTH_SLACK_SECS: f64 = 1.0;

/// How far an encoded track's start may be from its source's, in seconds
pub(super) const START_SLACK_SECS: f64 = 0.05;

/// The file an encode run writes for the steps after it
pub(crate) struct Scratch {
    pub(crate) path: PathBuf,
    /// The `-output_ts_offset` the encode got, in whole microseconds
    /// (`encode_offset_micros`)
    pub(crate) offset_micros: i64,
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
                        first_frame_shift_nanos: ffmpeg_first_frame_shift_nanos(
                            &source.common,
                            &probe.container,
                        ),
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

    /// The encodes of the tracks that are not in `fed`, the tracks the mux
    /// feeds an encode. A derived track's encode is fed its source track
    fn not_fed(self, fed: &[TrackRef]) -> Encodes<'a> {
        let unfed = |track: &TrackRef| !fed.contains(&track.base());

        Encodes {
            kept: self.kept.into_iter().filter(|(t, _)| unfed(t)).collect(),
            extracted: (self.extracted.into_iter())
                .filter(|(_, t, _)| unfed(t))
                .collect(),
        }
    }
}

/// Adds the encode run of mkvmerge file `source` to `graph`. One ffmpeg
/// reads the file once and makes every encode of its tracks. The encodes
/// the container keeps go into one scratch file, in the spec's track order.
/// The encode of a video that a pass reads and the container does not keep
/// goes into a scratch file of its own, at an offset that starts it at 0 or
/// later (`unkept_encode_offset_micros`). Each scratch file is returned,
/// the kept encodes' first. A source without an encode gets no step.
///
/// An audio extraction is encoded on its own, to its own path. A video
/// track is encoded once. `read_by_a_pass` holds the video tracks whose
/// encodes a pass reads: a carry, or the pass of a GPU encode's patch. Such
/// a pass reads its track out of its scratch file, and writes the track's
/// extraction. The carry of a kept AV1 track writes a Matroska copy that
/// the extraction reads. The extraction writes a kept video track that no
/// pass reads out of the scratch file. ffmpeg writes the extraction of any
/// other video track. `carried` holds the tracks of `read_by_a_pass` whose
/// carry counts their frames. `fed` holds the tracks the mux feeds an
/// encode, whose encodes the mux runs itself
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    source: usize,
    read_by_a_pass: &[TrackRef],
    carried: &[TrackRef],
    fed: &[TrackRef],
) -> Vec<Scratch> {
    let (Some(probe), Some(input)) = (probes.get(source), spec.source_path(source)) else {
        return Vec::new();
    };
    let Encodes { kept, extracted } = Encodes::of(spec, probe, source).not_fed(fed);
    if kept.is_empty() && extracted.is_empty() {
        return Vec::new();
    }

    let is_video = |made: &EncodedTrack| matches!(made, EncodedTrack::Video { .. });
    let is_kept = |track: TrackRef| kept.iter().any(|(held, _)| *held == track);
    let mut read_alone = Vec::new();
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
            (false, true) => read_alone.push((track, made)),
            // the pass reads the kept encode, and writes the extraction.
            // The carry of a kept AV1 track leaves the extraction to the
            // extraction step
            (true, true) => {}
        }
    }

    // each scratch file: its path, its offset, and its encodes
    let mut scratch_runs = Vec::new();
    if !kept.is_empty() {
        let holds_video = kept.iter().any(|(_, made)| is_video(made));
        let extension = if holds_video { "mkv" } else { "mka" };
        let offset_micros = encode_offset_micros(spec, probe, source);
        scratch_runs.push((graph.scratch_path(extension), offset_micros, kept.clone()));
    }

    // the scratch files share the index of the encode's step. The track
    // tells a later one apart from the first
    for (track, made) in read_alone {
        let common = made.source_common();
        let offset_micros = unkept_encode_offset_micros(spec, probe, source, common);
        let path = match scratch_runs.is_empty() {
            true => graph.scratch_path("mkv"),
            false => graph.scratch_path(&format!("{track}.mkv")),
        };
        scratch_runs.push((path, offset_micros, vec![(track, made)]));
    }

    let mut outputs = Vec::new();
    let mut tracks = Vec::new();
    for (path, offset_micros, encodes) in &scratch_runs {
        outputs.push(EncodeOutput::Scratch {
            path,
            offset_micros: *offset_micros,
            tracks: encodes.iter().map(|(_, made)| *made).collect(),
        });
        tracks.push(encodes.iter().map(|(track, _)| *track).collect());
    }

    for (path, track, made) in &written_by_ffmpeg {
        outputs.push(EncodeOutput::Extraction { path, track: *made });
        tracks.push(vec![*track]);
    }

    let scratch_encodes = (scratch_runs.iter())
        .flat_map(|(_, _, encodes)| encodes.iter().map(|(track, made)| (*track, made)));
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
    let scratch_paths = scratch_runs.iter().map(|(path, ..)| path.clone());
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
            ivfs: (written_by_ffmpeg.iter())
                .filter_map(|(path, _, made)| made.ffmpeg_ivf(path))
                .collect(),
        },
        reads: vec![input.to_owned()],
        writes: scratch_paths.chain(files).collect(),
        rewrites: None,
    });

    let scratches: Vec<Scratch> = (scratch_runs.iter())
        .map(|(path, offset_micros, encodes)| Scratch {
            path: path.clone(),
            offset_micros: *offset_micros,
            tracks: (encodes.iter())
                .map(|(track, made)| (*track, made.encode()))
                .collect(),
        })
        .collect();
    // the extraction writes kept tracks, which the first scratch file holds
    if let Some(scratch) = scratches.first()
        && !taken_from_scratch.is_empty()
    {
        let tracks: Vec<TrackExtraction> = (taken_from_scratch.iter())
            .filter_map(|(path, track)| {
                Some(TrackExtraction {
                    number: scratch.number_of(*track)?,
                    label: track.to_string(),
                    path: path.to_path_buf(),
                    file: TrackFile::OfCodec,
                })
            })
            .collect();
        let writes = tracks.iter().map(|t| t.path.clone()).collect();
        let extraction = SourceExtraction {
            source: scratch.path.clone(),
            container: SourceContainer::Matroska,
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

    scratches
}

/// Gives the frames of each of `ivfs` the rate of their times, once the run
/// that wrote them has exited (`FfmpegIvf::retime`). Returns the files'
/// warnings. A failure names the file
pub(super) fn retime_ffmpeg_ivfs(ivfs: &[FfmpegIvf]) -> Result<Vec<String>, JobError> {
    let mut warnings = Vec::new();
    for ivf in ivfs {
        match ivf.retime() {
            Ok(warning) => warnings.extend(warning),
            Err(Failure::Cancelled) => return Err(JobError::Cancelled),
            Err(Failure::Io(error)) => return Err(JobError::EncodeIo(error)),
            Err(Failure::Stream(reason)) => {
                let name = ivf.path.file_name().unwrap_or_default().to_string_lossy();
                return Err(JobError::Encode {
                    errors: vec![format!("{name}: {reason}")],
                });
            }
        }
    }

    Ok(warnings)
}

/// The frames of `source`, a track of a file in `container`, that ffmpeg's
/// encode reads. ffmpeg leaves out an MP4 track's frames outside its edit
/// list (`mov_fix_index`). The probe counts the blocks mkvmerge keeps of
/// it. ffmpeg keeps every one of them where remuxkit's MP4 reader serves
/// the track for the carry. They are `None` for any other MP4 track
pub(crate) fn frames_ffmpeg_reads(source: &TrackCommon, container: &ContainerInfo) -> Option<u64> {
    let every_frame = match source.mp4_answer(container, Mp4Feature::Carry) {
        Some(answer) => answer == Mp4Answer::Served,
        None => !container.is_mp4(),
    };

    source.frames.filter(|_| every_frame)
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
        AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget, Edit, Intents, TrackSync,
        TrackTransform, VideoIntents,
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
    /// 7.1, an AC-3 5.1 with a dialnorm, and a subtitle. The subtitle's
    /// entry has neither a TrackNumber nor a UID. remuxkit's muxer takes no
    /// track without a TrackNumber, so the film goes through mkvmerge
    fn film() -> MediaInfo {
        let truehd = sound(1, "truehd", 8, "7.1", 5400.0);
        let mut ac3 = sound(2, "ac3", 6, "5.1(side)", 5399.5);
        if let Track::Audio(ac3) = &mut ac3 {
            ac3.dialnorm = Some(-27);
        }
        let mut film = matroska_info(vec![dolby_vision_7(0), truehd, ac3, subtitle(3)]);
        film.container.start_secs = Some(0.977);
        let subtitle = film.tracks[3].common_mut().unwrap();
        (subtitle.number, subtitle.uid) = (None, None);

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
    /// copy. ffmpeg writes no name into an encode. The track has no
    /// track_ID here, so the muxer does not take it and the job is
    /// mkvmerge's
    #[test]
    fn an_encoded_mp4_track_is_named_as_mkvmerge_names_its_copy() {
        let dir = tempfile::tempdir().unwrap();
        let sine = ["-f", "lavfi", "-i", "sine=duration=0.2", "-c:a", "aac"];
        let titled = ["-metadata:s:a:0", "title=Commentary"];
        let path = ffmpeg_to_file(dir.path(), "in.mp4", &[&sine[..], &titled].concat());
        let mut probe = crate::testing::probed(&path);
        probe.tracks[0].common_mut().unwrap().number = None;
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
}
