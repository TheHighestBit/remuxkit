use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use muxkit::EntryEdits;

use super::Step;
use super::graph::{Graph, Node};
use super::mux::MOST_HELD_BYTES;
use crate::backends::ffmpeg::bake::bake_args;
use crate::backends::mkvmerge;
use crate::dovi::{self, StreamFormat};
use crate::fel::bake::{Bake, BakeMeasurement, BakedIvf};
use crate::hdr10plus_measure::{MeasuredFiles, MeasuredPicture};
use crate::mux::{BareHevc, IvfFile, Mux, MuxedTrack, Source};
use crate::probe::{ContainerInfo, Hdr10Info, Level6, VideoTrack};
use crate::spec::{Edit, VideoCodec, VideoEncode, VideoIntents};
use crate::static_hdr10::StaticHdr10;

/// The Matroska number of the track that `BakeOutput::muxed` writes, its
/// file's only track
pub(crate) const MUXED_TRACK_NUMBER: u64 = 1;

/// The TrackUID that remuxkit's muxer gives the track `BakeOutput::muxed`
/// writes. Nothing reads that track by its UID
const MUXED_TRACK_UID: u64 = 1;

/// What a chain's bake needs of its track
pub(crate) struct Baked {
    /// The track as the probe describes it
    video: Box<VideoTrack>,
    /// How the track's file stores it
    source_format: StreamFormat,
    /// The nanoseconds added to the times of an MP4 track's blocks after its
    /// edit list (`Bake::moved_nanos`)
    moved_nanos: i64,
    encode: VideoEncode,
    /// The L6 the spec writes into the track's RPUs. `None` keeps their own
    written_level6: Option<Level6>,
    /// How the bake reads the codes of the picture whose HDR10+ it
    /// measures. `None` when it measures none
    measured: Option<MeasuredPicture>,
}

/// What reads the file of a bake's frame times
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameTimesReader {
    /// remuxkit's muxer. The file holds each time to the nanosecond
    Mux,
    /// mkvmerge, which takes the track's DefaultDuration from times on grids
    /// of the track's frames
    // TODO: goes with mkvmerge at step 14
    Mkvmerge,
}

/// Where a bake writes its stream, and what reads the file of its times
pub(crate) struct StreamTarget {
    pub(crate) path: PathBuf,
    /// Whether `path` is the track's own extraction, not scratch
    pub(crate) is_extraction: bool,
    pub(crate) times_reader: FrameTimesReader,
}

/// The files a bake writes
pub(crate) struct BakeOutput {
    /// The bare stream of the encode, in `Baked::stream_format`
    pub(crate) stream: PathBuf,
    /// The file of the stream's frame times
    pub(crate) timestamps: PathBuf,
    /// The HDR10+ JSON measured on the baked picture. `None` when the bake
    /// measures none
    pub(crate) hdr10plus: Option<PathBuf>,
    /// The stream as remuxkit's muxer reads it, at the times of its file.
    /// `None` where mkvmerge reads the stream
    read_by_the_muxer: Option<Source>,
}

impl Baked {
    /// The bake of `video`, a track of a file in `container`, that `encode`
    /// asks for. The bake adds `moved_nanos` to the times of an MP4 track's
    /// blocks (`bake_move_nanos`). `written_level6` is the L6 the spec
    /// writes into the track's RPUs. With `measured`, the bake measures the
    /// HDR10+ of the picture it encodes
    pub(crate) fn new(
        video: &VideoTrack,
        container: &ContainerInfo,
        moved_nanos: i64,
        encode: VideoEncode,
        written_level6: Option<Level6>,
        measured: Option<MeasuredPicture>,
    ) -> Baked {
        Baked {
            video: Box::new(video.clone()),
            // validate refuses a bake of any other file
            source_format: StreamFormat::of(container).unwrap_or(StreamFormat::Raw),
            moved_nanos,
            encode,
            written_level6,
            measured,
        }
    }

    /// The static HDR10 metadata of the baked track
    pub(crate) fn hdr10(&self) -> Hdr10Info {
        baked_hdr10(&self.video, self.written_level6)
    }

    /// How the bake's encode is stored: a bare HEVC stream, or AV1 in IVF
    pub(crate) fn stream_format(&self) -> StreamFormat {
        match self.encode.codec {
            VideoCodec::Hevc => StreamFormat::Raw,
            VideoCodec::Av1 => StreamFormat::Ivf,
        }
    }

    /// Adds the bake of the track numbered `number` in `source` to `graph`.
    /// `name` is how a message names the track. The encode goes to
    /// `target`. The file of its times and any HDR10+ JSON go to scratch
    pub(crate) fn add(
        &self,
        graph: &mut Graph,
        source: &Path,
        number: Option<u64>,
        name: String,
        target: StreamTarget,
    ) -> BakeOutput {
        let StreamTarget {
            path: stream,
            is_extraction,
            times_reader,
        } = target;
        let timestamps = graph.scratch_path("txt");
        let measurement = self.measured.map(|picture| BakeMeasurement {
            picture,
            files: MeasuredFiles {
                json: graph.scratch_path("json"),
                level1: None,
            },
        });
        let hdr10 = StaticHdr10::from(self.hdr10());
        let measures = measurement.is_some();
        let hdr10plus = measurement.as_ref().map(|m| m.files.json.clone());
        let declared_rate = dovi::frame_rate_fraction(&self.video);
        let ivf = (self.stream_format() == StreamFormat::Ivf).then(|| BakedIvf {
            path: stream.clone(),
            declared_rate,
            is_extraction,
        });
        let read_by_the_muxer = (times_reader == FrameTimesReader::Mux).then(|| {
            let (path, times) = (stream.clone(), Some(timestamps.clone()));
            match self.stream_format() {
                StreamFormat::Ivf => Source::Ivf(IvfFile {
                    path,
                    frame_rate: declared_rate,
                    mappings: Vec::new(),
                    times,
                }),
                // the bake writes no RPU
                StreamFormat::Raw | StreamFormat::Matroska | StreamFormat::Mp4 => {
                    Source::BareHevc(BareHevc {
                        path,
                        dolby_vision_records: BTreeMap::new(),
                        times,
                    })
                }
            }
        });
        let frame_duration = match times_reader {
            FrameTimesReader::Mux => None,
            FrameTimesReader::Mkvmerge => dovi::frame_nanos(&self.video),
        };
        let bake = Bake {
            input: source.to_owned(),
            format: self.source_format,
            track: number,
            moved_nanos: self.moved_nanos,
            name,
            size: (self.video.width as usize, self.video.height as usize),
            encode_args: bake_args(self.encode, &self.video, hdr10, measures, &stream),
            timestamps: timestamps.clone(),
            frame_duration,
            ivf,
            hdr10plus_measurement: measurement,
            encoder: self.encode.codec_encoder(),
        };
        graph.add(Node {
            step: Step::Bake(Box::new(bake)),
            reads: vec![source.to_owned()],
            writes: [stream.clone(), timestamps.clone()]
                .into_iter()
                .chain(hdr10plus.clone())
                .collect(),
            rewrites: None,
        });

        BakeOutput {
            stream,
            timestamps,
            hdr10plus,
            read_by_the_muxer,
        }
    }
}

impl BakeOutput {
    /// Adds the step that muxes the baked stream into a scratch Matroska
    /// file, with the frames at their times, and returns that file. The
    /// carry reads it, since it matches the encoded frames to the source
    /// frames by time. The file's one track is numbered
    /// `MUXED_TRACK_NUMBER`. remuxkit's muxer writes the file where the bake
    /// wrote its times for it, and mkvmerge otherwise. `label` is how a
    /// message of the muxer names the baked track
    pub(crate) fn muxed(&self, graph: &mut Graph, label: String) -> PathBuf {
        let path = graph.scratch_path("mkv");
        let step = match &self.read_by_the_muxer {
            Some(source) => Step::Mux(Box::new(one_track_mux(source.clone(), &path, label))),
            None => Step::Remux {
                args: mkvmerge::timed_stream_args(&self.stream, &self.timestamps, &path),
            },
        };
        graph.add(Node {
            step,
            reads: vec![self.stream.clone(), self.timestamps.clone()],
            writes: vec![path.clone()],
            rewrites: None,
        });

        path
    }
}

/// The mux of `source`, a file of one track, into the Matroska file
/// `output`. `label` is how a message names the track
fn one_track_mux(source: Source, output: &Path, label: String) -> Mux {
    let track = MuxedTrack {
        source: 0,
        // the mux takes the track of a file of one track by the number 0
        number: 0,
        label,
        uid: MUXED_TRACK_UID,
        named: None,
        entry: EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
        conversion: None,
    };

    Mux {
        sources: vec![source],
        output: output.to_owned(),
        webm: false,
        tracks: vec![track],
        title: Edit::Keep,
        keep_chapters: false,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: MOST_HELD_BYTES,
    }
}

/// The static HDR10 metadata of `source` once it is baked. Each luminance
/// and light level is an L6 value. L6 describes the master, which the bake
/// composes. `written_level6` is the L6 the spec writes into the track's
/// RPUs. Without it, the first RPU's L6 counts. A value L6 leaves out is
/// the track's own. The primaries are the track's own, since L6 has none
pub(crate) fn baked_hdr10(source: &VideoTrack, written_level6: Option<Level6>) -> Hdr10Info {
    let first_rpu_level6 = source.rpu.and_then(|rpu| rpu.level6);
    let master = written_level6.or(first_rpu_level6).unwrap_or_default();
    let baked = master.filled_from(source.partial_level6());

    baked.static_values(source.mastering_primaries())
}

/// The L6 that `set` writes into the track's RPUs, in place of their own
pub(crate) fn written_level6(set: &VideoIntents) -> Option<Level6> {
    set.dolby_vision.as_ref()?.level6
}
