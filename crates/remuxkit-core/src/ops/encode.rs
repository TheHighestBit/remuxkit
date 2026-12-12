use std::path::{Path, PathBuf};

use super::Step;
use super::graph::{Graph, Node};
use super::output_move::{ffmpeg_first_frame_shift_nanos, unkept_encode_offset_micros};
use super::source_of_encode::level6_static_values;
use crate::backends::ffmpeg::{EncodeInput, EncodeOutput, EncodedTrack, encode_args};
use crate::dovi::{Failure, FfmpegIvf};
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
    /// (`unkept_encode_offset_micros`)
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
    /// The encodes `spec` asks of the tracks of file `source`.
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
                    if bakes_fel(&encode, source, &probe.container) {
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

    /// The extracted encodes of the tracks that are not in `fed`, the
    /// tracks the mux feeds an encode. A derived track's encode is fed its
    /// source track
    fn extracted_and_not_fed(
        self,
        fed: &[TrackRef],
    ) -> Vec<(&'a Path, TrackRef, EncodedTrack<'a>)> {
        (self.extracted.into_iter())
            .filter(|(_, track, _)| !fed.contains(&track.base()))
            .collect()
    }
}

/// Adds the encode run of file `source` to `graph`. One ffmpeg reads the
/// file once and makes every encode of its tracks that the job extracts.
/// The mux runs the encodes the output keeps. The encode of a video that a
/// pass reads goes into a scratch file of its own, at an offset that starts
/// it at 0 or later (`unkept_encode_offset_micros`). Each scratch file is
/// returned. A source without such an encode gets no step.
///
/// An audio extraction is encoded on its own, to its own path. A video
/// track is encoded once. `read_by_a_pass` holds the video tracks whose
/// encodes a pass reads: a carry, or the pass of a GPU encode's patch. Such
/// a pass reads its track out of its scratch file, and writes the track's
/// extraction. ffmpeg writes the extraction of any other video track.
/// `carried` holds the tracks of `read_by_a_pass` whose carry counts their
/// frames. `fed` holds the tracks the mux feeds an encode, whose encodes
/// the mux runs itself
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
    let extracted = Encodes::of(spec, probe, source).extracted_and_not_fed(fed);
    if extracted.is_empty() {
        return Vec::new();
    }

    let is_video = |made: &EncodedTrack| matches!(made, EncodedTrack::Video { .. });
    let mut read_alone = Vec::new();
    let mut written_by_ffmpeg = Vec::new();
    for (path, track, made) in extracted {
        match is_video(&made) && read_by_a_pass.contains(&track) {
            true => read_alone.push((track, made)),
            false => written_by_ffmpeg.push((path, track, made)),
        }
    }

    // each scratch file: its path, its offset, and its encodes. The scratch
    // files share the index of the encode's step. The track tells a later
    // one apart from the first
    let mut scratch_runs = Vec::new();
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
            tracks: encodes.iter().map(|(_, made)| made.clone()).collect(),
        });
        tracks.push(encodes.iter().map(|(track, _)| *track).collect());
    }

    for (path, track, made) in &written_by_ffmpeg {
        outputs.push(EncodeOutput::Extraction {
            path,
            track: made.clone(),
        });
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

    (scratch_runs.iter())
        .map(|(path, offset_micros, encodes)| Scratch {
            path: path.clone(),
            offset_micros: *offset_micros,
            tracks: (encodes.iter())
                .map(|(track, made)| (*track, made.encode()))
                .collect(),
        })
        .collect()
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
    use super::*;
    use crate::ops::tests::render;
    use crate::ops::{compile, graph};
    use crate::plan::{StepInfo, StepKind};
    use crate::probe::Track;
    use crate::spec::{AudioCodec, AudioEncode, AudioIntents, Intents, TrackTransform};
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
        compile(spec, &plan_context(probe), graph::anchor(spec)).unwrap()
    }

    #[test]
    fn an_extracted_encode_of_an_untouched_container_writes_no_scratch() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "in.en.flac"),
            Extraction::track(TrackRef::input(2), "in.en.ac3"),
        ];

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
        assert_eq!(
            graph[encode].step.info(),
            StepInfo {
                title: "encode".to_owned(),
                verb: "encoding",
                kind: StepKind::Transform,
                interruptible: true,
            }
        );
    }

    /// One run of ffmpeg makes every encode that a job extracts of a file.
    /// The run is as long as the longest of its tracks. Its outputs name
    /// their tracks in the order of the extractions
    #[test]
    fn one_run_makes_every_extracted_encode_of_a_file() {
        let probe = film();
        let mut spec = truehd_to_flac(&probe);
        let (truehd, ac3) = (TrackRef::input(1), TrackRef::input(2));
        spec.transforms
            .push(encoding(ac3, AudioCodec::Aac, Some(256)));
        spec.extracts = vec![
            Extraction::track(ac3, "in.en.m4a"),
            Extraction::track(truehd, "in.en.flac"),
        ];
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        let graph = compiled(&spec, &probe);
        let order = graph.order().unwrap();
        let &[encode] = order.as_slice() else {
            panic!("one step, got {}", order.len());
        };

        let Step::Encode {
            duration, tracks, ..
        } = &graph[encode].step
        else {
            panic!("an encode");
        };
        assert_eq!(*tracks, [[ac3], [truehd]]);
        assert_eq!(*duration, Some(5400.0), "the longer of the two");
    }
}
