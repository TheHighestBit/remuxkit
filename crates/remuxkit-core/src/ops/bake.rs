use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::Step;
use super::graph::{Graph, Node};
use crate::backends::ffmpeg::bake::bake_args;
use crate::backends::ffmpeg::known_siting;
use crate::backends::mkvmerge;
use crate::dovi;
use crate::fel::bake::{Bake, BakeMeasurement};
use crate::hdr10plus_measure::{MeasuredFiles, MeasuredPicture};
use crate::probe::{ContainerInfo, Hdr10Info, L6_MIN_LUMINANCE_STEPS_PER_NIT, Level6, VideoTrack};
use crate::spec::{Intents, VideoEncode, VideoIntents, bakes_fel};
use crate::static_hdr10::StaticHdr10;

/// The Matroska number of the track that `BakeOutput::muxed` writes, its
/// file's only track
pub(crate) const MUXED_TRACK_NUMBER: u64 = 1;

/// What a chain's bake needs of its track
pub(crate) struct Baked {
    /// The track as the probe describes it
    video: Box<VideoTrack>,
    encode: VideoEncode,
    /// The L6 the spec writes into the track's RPUs. `None` keeps their own
    written_level6: Option<Level6>,
    /// How the bake reads the codes of the picture whose HDR10+ it
    /// measures. `None` when it measures none
    measured: Option<MeasuredPicture>,
}

/// The files a bake writes
pub(crate) struct BakeOutput {
    /// The bare stream of the encode
    pub(crate) stream: PathBuf,
    /// The file of the stream's frame times, for mkvmerge
    pub(crate) timestamps: PathBuf,
    /// The HDR10+ JSON measured on the baked picture. `None` when the bake
    /// measures none
    pub(crate) hdr10plus: Option<PathBuf>,
}

impl Baked {
    /// The bake of `video` that `encode` asks for. `written_level6` is the
    /// L6 the spec writes into the track's RPUs. With `measured`, the bake
    /// measures the HDR10+ of the picture it encodes
    pub(crate) fn new(
        video: &VideoTrack,
        encode: VideoEncode,
        written_level6: Option<Level6>,
        measured: Option<MeasuredPicture>,
    ) -> Baked {
        Baked {
            video: Box::new(video.clone()),
            encode,
            written_level6,
            measured,
        }
    }

    /// The static HDR10 metadata of the baked track
    pub(crate) fn hdr10(&self) -> Hdr10Info {
        baked_hdr10(&self.video, self.written_level6)
    }

    /// Adds the bake of the track numbered `number` in `source` to `graph`.
    /// `name` is how a message names the track. The encode goes to
    /// `stream`. The file of its times and any HDR10+ JSON go to scratch
    pub(crate) fn add(
        &self,
        graph: &mut Graph,
        source: &Path,
        number: Option<u64>,
        name: String,
        stream: PathBuf,
    ) -> BakeOutput {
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
        let bake = Bake {
            input: source.to_owned(),
            track: number,
            name,
            size: (self.video.width as usize, self.video.height as usize),
            encode_args: bake_args(self.encode, &self.video, hdr10, measures, &stream),
            timestamps: timestamps.clone(),
            frame_duration: dovi::frame_nanos(&self.video),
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
    // 0 is the value for unknown
    let known = |value: u16| (value > 0).then_some(value);
    let min_nits = |steps: u16| f64::from(steps) / L6_MIN_LUMINANCE_STEPS_PER_NIT;

    Hdr10Info {
        max_cll: known(baked.max_content_light_level).map(u32::from),
        max_fall: known(baked.max_frame_average_light_level).map(u32::from),
        min_luminance: known(baked.min_display_mastering_luminance).map(min_nits),
        max_luminance: known(baked.max_display_mastering_luminance).map(f64::from),
        mastering_primaries: source.mastering_primaries(),
    }
}

/// Gives `video` the static HDR10 metadata of its bake, in the container's
/// record, in the frames' SEI and in mkvmerge's header. The first frame
/// also gets the chroma siting the source's container declares. The bake
/// gives its raw frames that siting. `written_level6` is the L6 the spec
/// writes into the track's RPUs. The header gets only the values it
/// already holds. The steps after a bake describe the baked track by
/// `video`. Verify checks the output's track against it. Plan no bake
/// from it. Its HDR10 metadata already holds the L6 values, so its FEL
/// no longer reads as brighter
fn describe_as_baked(video: &mut VideoTrack, written_level6: Option<Level6>) {
    let hdr10 = baked_hdr10(video, written_level6);
    video.hdr10 = Some(hdr10);
    let siting = known_siting(video).map(str::to_owned);
    if let Some(bitstream) = &mut video.bitstream {
        bitstream.hdr10 = Some(hdr10);
        if let Some(siting) = siting {
            bitstream.chroma_location = Some(siting);
        }
    }

    if let Some(header) = &mut video.header {
        // Matroska stores a luminance as a 32-bit float
        let stored = |nits: f64| f64::from(nits as f32);
        replace_if_set(&mut header.max_content_light, hdr10.max_cll.map(u64::from));
        replace_if_set(&mut header.max_frame_light, hdr10.max_fall.map(u64::from));
        replace_if_set(&mut header.min_luminance, hdr10.min_luminance.map(stored));
        replace_if_set(&mut header.max_luminance, hdr10.max_luminance.map(stored));
    }
}

/// Sets `field` to `value` when `field` holds a value
fn replace_if_set<T>(field: &mut Option<T>, value: Option<T>) {
    if field.is_some() {
        *field = value;
    }
}

/// The track the encode in `intents` starts from. It is `source` as its
/// bake describes it when `intents` bake the FEL, and `source` itself
/// otherwise. `container` is the file `source` is in
pub(crate) fn source_of_encode<'a>(
    intents: &Intents,
    source: &'a VideoTrack,
    container: &ContainerInfo,
) -> Cow<'a, VideoTrack> {
    match intents.video_encode() {
        Some(encode) if plans_fel_bake(encode, source, container) => {
            let mut baked = source.clone();
            describe_as_baked(&mut baked, intents.video().and_then(written_level6));
            Cow::Owned(baked)
        }
        _ => Cow::Borrowed(source),
    }
}

/// Whether `encode` of `video` is planned as a bake. It is when the encode
/// bakes the FEL into a codec that carries Dolby Vision. Validate refuses
/// a bake into any other codec, and such a spec plans a plain encode.
/// `container` is the file the track is in
pub(crate) fn plans_fel_bake(
    encode: VideoEncode,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> bool {
    encode.codec.carries_dynamic_metadata() && bakes_fel(encode, video, container)
}

/// The L6 that `set` writes into the track's RPUs, in place of their own
pub(crate) fn written_level6(set: &VideoIntents) -> Option<Level6> {
    set.dolby_vision.as_ref()?.level6
}
