use std::path::{Path, PathBuf};

use super::Step;
use super::graph::{Graph, Node};
use crate::backends::ffmpeg::bake::bake_args;
use crate::backends::mkvmerge;
use crate::dovi::{self, StreamFormat};
use crate::fel::bake::{Bake, BakeMeasurement, BakedIvf};
use crate::hdr10plus_measure::{MeasuredFiles, MeasuredPicture};
use crate::probe::{ContainerInfo, Hdr10Info, Level6, VideoTrack};
use crate::spec::{VideoCodec, VideoEncode, VideoIntents};
use crate::static_hdr10::StaticHdr10;

/// The Matroska number of the track that `BakeOutput::muxed` writes, its
/// file's only track
pub(crate) const MUXED_TRACK_NUMBER: u64 = 1;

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
    /// of the track's frames. A bake whose times nothing reads writes them
    /// so too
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
        let ivf = (self.stream_format() == StreamFormat::Ivf).then(|| BakedIvf {
            path: stream.clone(),
            declared_rate: dovi::frame_rate_fraction(&self.video),
            is_extraction,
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
        }
    }
}

impl BakeOutput {
    /// Adds the step that muxes the baked stream into a scratch Matroska
    /// file, with the frames at their times, and returns that file. The
    /// carry reads it, since it matches the encoded frames to the source
    /// frames by time
    pub(crate) fn muxed(&self, graph: &mut Graph) -> PathBuf {
        let path = graph.scratch_path("mkv");
        graph.add(Node {
            step: Step::Remux {
                args: mkvmerge::timed_stream_args(&self.stream, &self.timestamps, &path),
            },
            reads: vec![self.stream.clone(), self.timestamps.clone()],
            writes: vec![path.clone()],
            rewrites: None,
        });

        path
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
