use std::borrow::Cow;
use std::path::{Path, PathBuf};

use muxkit::{BlockAdditionMapping, MappingEdits};

use super::bake::{Baked, FrameTimesReader, MUXED_TRACK_NUMBER, StreamTarget, written_level6};
use super::graph::{Graph, Node};
use super::mkvmerge_mislabels::{
    RelabelledTrack, clear_names_mkvmerge_would_borrow, disabled_in_scratch, left_out_by_mkvmerge,
    read_relabelled_from_scratch,
};
use super::mkvmerge_move::{
    bake_move_nanos, file_start_micros, mkvmerge_move_nanos, move_from_0_nanos,
};
use super::mp4_video_inputs::read_mp4_videos_alone;
use super::source_of_encode::{level6_static_values, source_of_encode};
use super::video_encode_check::{FRAME_RATE_SLACK, display_aspect_of_encode};
use super::{Step, bare_hevc, encode, mux, patch_gpu_stream};
use crate::backends::{ffmpeg, mkvmerge};
use crate::changes;
use crate::dovi::{
    self, Carry, Conversion, Generate, GpuStreamPass, Mp4SourceClock, MuxedIvf, PictureChange,
    ShotPeakSource, StreamFormat,
};
use crate::gpu_stream::{GpuStreamPatch, gpu_stream_patch};
use crate::hdr10plus_measure::{ChromaSiting, MeasuredFiles, MeasuredPicture, Measurement};
use crate::job::Divergence;
use crate::plan::PlanContext;
use crate::probe::{
    ContainerInfo, DoviInfo, DvProfile, Enhancement, Hdr10Info, HdrFormat, Level6, MediaInfo,
    RpuInfo, Track, TrackCommon, TrackHeader, VideoTrack,
};
use crate::spec::{
    CmVersion, DolbyVision, DvTarget, Edit, Encode, ExtractRef, Hdr10Plus, HdrMetadataFiles,
    Intents, PeakSource, PictureCrop, RemuxSpec, RpuSource, TrackFlag, TrackRef, TrackSelection,
    TrackTransform, VideoCodec, VideoEncode, VideoIntents, bakes_fel, carries_hdr10plus,
    carries_rpu_or_hdr10plus, drops_own_rpus_for_webm, encode_carries_own_hdr10plus, has_hdr10plus,
    implied_dolby_vision, kept_values, output_codec, starting_rpu,
};
use crate::static_hdr10::StaticHdr10;

/// One track's conversion: the passes that make its stream what the spec
/// asks for. Each pass reads the previous pass's output
pub(crate) struct Chain {
    pub(crate) track: TrackRef,
    /// What the step that measures the track's HDR10+ needs of its
    /// picture. A chain has it when the output's HDR10+ or its generated
    /// RPUs come from the measurement, and the track is not baked
    pub(crate) hdr10plus_measure: Option<Hdr10PlusMeasure>,
    /// The bake that encodes the track. When the chain measures the track's
    /// HDR10+, the bake measures it on the picture it encodes
    pub(crate) bake: Option<Baked>,
    /// Where the RPUs come from when the Dolby Vision pass takes them from
    /// HDR10+ metadata. A step before the passes writes them to a file, and
    /// the pass reads that file
    pub(crate) generate: Option<Generated>,
    /// In the order the stream goes through them. Empty for a chain whose
    /// one product is a measured HDR10+ extraction, and for a bake that
    /// carries no metadata
    pub(crate) passes: Vec<Pass>,
    /// The track's own extraction, when the chain changes the stream. The
    /// last pass writes that file. A bake writes it when the chain has no
    /// pass
    pub(crate) extraction: Option<PathBuf>,
    /// The track's RPU extraction. The last pass writes it
    pub(crate) rpu_out: Option<PathBuf>,
    /// The track's HDR10+ extraction. The last pass writes it. A chain with
    /// no pass has its measuring step write it
    pub(crate) hdr10plus_out: Option<PathBuf>,
    /// Whether the passes only add metadata the track lacks
    pub(crate) injects: bool,
    /// Whether the track is an AV1 track of an IVF file that a container
    /// written anew keeps without an encode, and mkvmerge writes the
    /// container. Its pass writes it for the remux, changed or not
    /// (`ivf_muxed_by_mkvmerge`)
    pub(crate) kept_ivf: bool,
    /// The nanoseconds the job's move adds to the times of an MP4 track's
    /// blocks: mkvmerge's move of the file's kept tracks
    /// (`mkvmerge_move_nanos`). A pass that reads the MP4 writes its
    /// stream at those times, where mkvmerge would put its copy of the
    /// track. 0 for a track of another file
    pub(crate) moved_nanos: i64,
}

/// RPUs generated from HDR10+ metadata
pub(crate) struct Generated {
    pub(crate) origin: Hdr10PlusOrigin,
    pub(crate) peak: PeakSource,
    pub(crate) level6: Level6,
    pub(crate) cm_version: Option<CmVersion>,
}

/// The source of the HDR10+ metadata that RPUs are generated from
pub(crate) enum Hdr10PlusOrigin {
    /// The track's own HDR10+ metadata
    Track,
    /// A picked JSON
    File(PathBuf),
    /// The JSON the chain's measuring step writes
    Measured,
}

/// What the measuring step needs of a chain's picture. `chain` takes it
/// from the probe
pub(crate) struct Hdr10PlusMeasure {
    /// The codec the track's decoder is picked for. Validation lets HEVC and
    /// AV1 alone be measured
    pub(crate) codec: VideoCodec,
    /// ffmpeg's filters on the decoded picture. An encoded track gets the
    /// encode's crop and scale
    pub(crate) filters: Vec<String>,
    /// The track's width and height. `None` when the container crops the
    /// track
    pub(crate) size: Option<(usize, usize)>,
    pub(crate) picture: MeasuredPicture,
}

impl Hdr10PlusMeasure {
    /// What measuring the picture of `video`, a track of a file in
    /// `container`, needs. `encode` is the track's encode. Its crop and
    /// scale make the picture the output shows
    fn of(
        video: &VideoTrack,
        container: &ContainerInfo,
        encode: Option<VideoEncode>,
    ) -> Hdr10PlusMeasure {
        let size = (video.width as usize, video.height as usize);

        Hdr10PlusMeasure {
            codec: ffmpeg::decoder_pick_codec(video),
            filters: ffmpeg::measure_filters(encode, video, container),
            size: video.cropping.is_none().then_some(size),
            picture: measured_picture(video),
        }
    }
}

/// How a measurement reads the codes of the picture of `video`
fn measured_picture(video: &VideoTrack) -> MeasuredPicture {
    MeasuredPicture {
        full_range: ffmpeg::decodes_full_range(video),
        siting: ChromaSiting::from_ffprobe(video.chroma_location.as_deref()),
    }
}

/// What the Matroska copy or the mux makes of a kept track's chain
pub(crate) enum Rewritten {
    /// The copy converts the track's frames as it copies them
    Conversion(Box<Conversion>),
    /// The mux or the copy carries the track's metadata across the track's
    /// encode
    Carry(Box<Carry>),
    /// The mux or the copy writes a patch into the frames of the track's
    /// GPU encode. The encode carries nothing dynamic
    GpuStreamPatch {
        /// The track's number in the input
        track: u64,
        patch: GpuStreamPatch,
    },
}

impl Rewritten {
    /// The metadata files it reads, then the ones it writes
    pub(crate) fn metadata_files(&self) -> ([&Option<PathBuf>; 2], [&Option<PathBuf>; 2]) {
        match self {
            Rewritten::Conversion(c) => {
                ([&c.rpu_in, &c.hdr10plus_in], [&c.rpu_out, &c.hdr10plus_out])
            }
            Rewritten::Carry(c) => ([&c.rpu_in, &c.hdr10plus_in], [&c.rpu_out, &c.hdr10plus_out]),
            Rewritten::GpuStreamPatch { .. } => ([&None, &None], [&None, &None]),
        }
    }
}

/// One pass over the stream
pub(crate) enum Pass {
    /// The in-process pass over the RPUs and the HDR10+ metadata of the
    /// track's frames
    Dovi {
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
        /// The codec of the track, which the pass keeps
        codec: VideoCodec,
        /// What the pass makes of the block addition mappings of the
        /// track's entry, where a Matroska copy writes it
        mappings: MappingEdits,
        /// The track's frame rate, as `dovi::frame_rate_fraction` gives it
        frame_rate: Option<(u32, u32)>,
        /// The track's picture size, as the probe reads it from the stream
        picture: (u32, u32),
    },
    /// The pass that writes into the encoded frames the RPUs and the
    /// HDR10+ metadata the output carries. The encode itself is not a
    /// pass: the source's encode run, the mux or the copy makes it
    Carry {
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
        /// The codec of the source track
        source_codec: VideoCodec,
        /// The codec the encode writes
        codec: VideoCodec,
        /// What the encode does to the picture
        picture: PictureChange,
        /// The nanoseconds one frame of the source track lasts
        frame_duration: Option<u64>,
        /// The source track's frame rate, as `dovi::frame_rate_fraction`
        /// gives it
        frame_rate: Option<(u32, u32)>,
        /// The block addition mappings of the encoded track: the Dolby
        /// Vision record of the RPUs the pass writes
        mappings: Vec<BlockAdditionMapping>,
        /// What is written into a GPU encode's frames beside the metadata
        gpu_stream_patch: Option<GpuStreamPatch>,
        /// How the carry reads and pairs the frames of a track of an MP4
        /// file. `None` for a track of a Matroska file
        mp4: Option<Mp4SourceClock>,
    },
    /// The pass that writes its patch into the frames of a GPU encode that
    /// carries nothing dynamic. It reads the encode alone
    PatchGpuStream {
        patch: GpuStreamPatch,
        /// The codec the encode writes
        codec: VideoCodec,
        /// The nanoseconds one frame of the source track lasts
        frame_duration: Option<u64>,
        /// The source track's frame rate, as `dovi::frame_rate_fraction`
        /// gives it
        frame_rate: Option<(u32, u32)>,
    },
}

/// The metadata files that the steps before a chain's passes write
struct MadeBefore {
    /// The RPU file generated from HDR10+ metadata
    generated: Option<PathBuf>,
    /// The HDR10+ JSON measured from the picture
    measured: Option<PathBuf>,
}

/// A track's encode in a scratch Matroska file
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScratchEncode<'a> {
    pub(crate) path: &'a Path,
    /// The encode's Matroska number in the file
    pub(crate) number: u64,
    /// Where the encode put the source file's start, in nanoseconds
    pub(crate) file_start: i64,
}

impl Pass {
    /// The carry of `video` across `encode`, with the Dolby Vision and
    /// HDR10+ intents of `set`. `gpu_stream_patch` is written into a GPU
    /// encode's frames beside the carried metadata. `files` holds what the
    /// intents' metadata files hold. `into_webm` says whether the output is
    /// a WebM file that keeps the track. `mp4` is the clock of a track of an
    /// MP4 file
    fn carry(
        set: &VideoIntents,
        encode: VideoEncode,
        video: &VideoTrack,
        gpu_stream_patch: Option<GpuStreamPatch>,
        files: &HdrMetadataFiles,
        into_webm: bool,
        mp4: Option<Mp4SourceClock>,
    ) -> Pass {
        // an L5 offset counts from the edge of the coded picture. The
        // container's crop moves it, and so does the encode's
        let container_crop = video.cropping.unwrap_or_default();
        let crop = encode.crop.map_or([0; 4], PictureCrop::offsets);
        let [left, right, top, bottom] = crop.map(u32::from);
        let (shown_width, shown_height) = video.shown_size();
        let encoded = encode.picture_size(shown_width, shown_height);
        let dolby_vision = match drops_own_rpus_for_webm(set, into_webm) {
            true => Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            false => set.dolby_vision.clone(),
        };
        // every shown frame of AV1 has HDR10+ or none does (HDR10+ AV1
        // 2.2.2). A frame repeats the HDR10+ of the frame before it, so the
        // track's own goes in only from a first frame that has it at version
        // 1, the one version the pass reads
        let hdr10plus = match &set.hdr10plus {
            None if encode.codec == VideoCodec::Av1 && !encode_carries_own_hdr10plus(video) => {
                Some(Hdr10Plus::Drop)
            }
            hdr10plus => hdr10plus.clone(),
        };
        let mappings =
            dovi::carried_mappings(dolby_vision.as_ref(), video, encode.codec, encoded, files);

        Pass::Carry {
            dolby_vision,
            hdr10plus,
            // the gate (`encode_carries_dynamic_metadata`) lets no other
            // codec reach the carry
            source_codec: VideoCodec::of(video).unwrap_or(VideoCodec::Hevc),
            codec: encode.codec,
            picture: PictureChange {
                cut: [
                    container_crop.left + left,
                    container_crop.right + right,
                    container_crop.top + top,
                    container_crop.bottom + bottom,
                ],
                source: (video.width, video.height),
                encoded,
            },
            frame_duration: dovi::frame_nanos(video),
            frame_rate: dovi::frame_rate_fraction(video),
            // validate refuses an RPU file whose profile is unknown
            mappings: mappings.unwrap_or_default(),
            gpu_stream_patch,
            mp4,
        }
    }

    /// The pass that writes `patch` alone into the frames of the GPU
    /// encode of `video` into `codec`
    fn patch_gpu_stream(patch: GpuStreamPatch, video: &VideoTrack, codec: VideoCodec) -> Pass {
        Pass::PatchGpuStream {
            patch,
            codec,
            frame_duration: dovi::frame_nanos(video),
            frame_rate: dovi::frame_rate_fraction(video),
        }
    }

    /// The passes `set` needs of `video`, a track that is not encoded, in
    /// the order the stream goes through them. `container` is the file the
    /// track is in. `files` holds what the intents' metadata files hold
    fn all(
        set: &VideoIntents,
        video: &VideoTrack,
        container: &ContainerInfo,
        files: &HdrMetadataFiles,
    ) -> Vec<Pass> {
        if !set.asks_metadata_pass() {
            return Vec::new();
        }

        let (dolby_vision, hdr10plus) = (set.dolby_vision.clone(), set.hdr10plus.clone());
        vec![Pass::dovi(dolby_vision, hdr10plus, video, container, files)]
    }

    /// The pass over the frames of `video` with `dolby_vision` and
    /// `hdr10plus`. `container` is the file the track is in. `files` holds
    /// what the intents' metadata files hold
    fn dovi(
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
        video: &VideoTrack,
        container: &ContainerInfo,
        files: &HdrMetadataFiles,
    ) -> Pass {
        // mkvmerge's mux of an IVF file has a record made from the first
        // unit's RPU. mkvmerge misreads an RPU of 512 bytes, so the record
        // of the RPUs the pass keeps replaces it
        let recorded = match &dolby_vision {
            None if container.is_ivf() && video.rpu.is_some() => Some(DolbyVision::default()),
            dolby_vision => dolby_vision.clone(),
        };
        // the record's level counts a bare stream's frames by the duration
        // the framer times them by, as the record of its plain remux does
        let framed = (container.is_hevc_stream()).then(|| bare_hevc::timed_as_framed(video));
        let video = framed.as_ref().unwrap_or(video);
        // VideoCodec::of names HEVC and AV1 alone, and validate refuses a
        // conversion of any other codec. An RPU file not read has no
        // profile, and validate refuses it
        let codec = VideoCodec::of(video);
        let edits = |codec| {
            let (dolby_vision, hdr10plus) = (recorded.as_ref(), hdr10plus.as_ref());
            dovi::mapping_edits(dolby_vision, hdr10plus, video, codec, files)
        };

        Pass::Dovi {
            mappings: codec.and_then(edits).unwrap_or_default(),
            codec: codec.unwrap_or(VideoCodec::Hevc),
            dolby_vision,
            hdr10plus,
            frame_rate: dovi::frame_rate_fraction(video),
            picture: (video.width, video.height),
        }
    }

    /// How the stream the pass writes is stored. `kept` says whether the
    /// container keeps the track. A pass over an AV1 track, and a carry into
    /// AV1, write a Matroska copy of the track for the remux: mkvmerge would
    /// move a bare stream's first metadata into the av1C. They write IVF for
    /// an extraction alone. The pass of a GPU's AV1 patch writes IVF. Its
    /// units hold no dynamic metadata. mkvmerge copies the first unit's
    /// static values into the av1C. Every unit with a sequence header holds
    /// those values. Every other pass writes a bare HEVC stream
    pub(crate) fn written_format(&self, kept: bool) -> StreamFormat {
        match self {
            Pass::Dovi {
                codec: VideoCodec::Av1,
                ..
            }
            | Pass::Carry {
                codec: VideoCodec::Av1,
                ..
            } => match kept {
                true => StreamFormat::Matroska,
                false => StreamFormat::Ivf,
            },
            Pass::PatchGpuStream {
                codec: VideoCodec::Av1,
                ..
            } => StreamFormat::Ivf,
            Pass::Dovi { .. } | Pass::Carry { .. } | Pass::PatchGpuStream { .. } => {
                StreamFormat::Raw
            }
        }
    }

    /// Whether the pass rewrites the stream. The pass of a metadata
    /// extraction alone only reads it
    fn changes_stream(&self) -> bool {
        match self {
            Pass::Dovi {
                dolby_vision,
                hdr10plus,
                ..
            } => dolby_vision.is_some() || hdr10plus.is_some(),
            Pass::Carry { .. } | Pass::PatchGpuStream { .. } => true,
        }
    }

    /// The carry of the track numbered `track` in `source`. `None` for a
    /// pass that is not a carry.
    ///
    /// `name` is how a message names the track. `made_before` holds the
    /// metadata files that the steps before the passes write. The carry
    /// reads no encode, writes no file, writes its frames into the Matroska
    /// output of the mux or the copy, and is not marked as injecting. The
    /// caller sets those fields
    fn carry_of(
        &self,
        name: String,
        source: PathBuf,
        track: u64,
        made_before: &MadeBefore,
    ) -> Option<Carry> {
        let Pass::Carry {
            dolby_vision,
            hdr10plus,
            source_codec,
            codec,
            picture,
            frame_duration,
            frame_rate,
            mappings,
            gpu_stream_patch,
            mp4,
        } = self
        else {
            return None;
        };
        let (rpu_in, hdr10plus_in) = self.metadata_files_read(made_before);

        Some(Carry {
            source,
            track,
            mp4: *mp4,
            source_codec: *source_codec,
            name,
            frame_duration: *frame_duration,
            frame_rate: *frame_rate,
            encoded: None,
            file_start: 0,
            output: None,
            output_format: StreamFormat::Matroska,
            timestamps: None,
            extraction: None,
            dolby_vision: dolby_vision.clone(),
            hdr10plus: hdr10plus.clone(),
            codec: *codec,
            mappings: mappings.clone(),
            rpu_in,
            hdr10plus_in,
            rpu_out: None,
            hdr10plus_out: None,
            picture: *picture,
            injects: false,
            baked: false,
            gpu_stream_patch: *gpu_stream_patch,
        })
    }

    /// The Dolby Vision and the HDR10+ intents of the pass
    fn intents(&self) -> (&Option<DolbyVision>, &Option<Hdr10Plus>) {
        match self {
            Pass::Dovi {
                dolby_vision,
                hdr10plus,
                ..
            }
            | Pass::Carry {
                dolby_vision,
                hdr10plus,
                ..
            } => (dolby_vision, hdr10plus),
            Pass::PatchGpuStream { .. } => (&None, &None),
        }
    }

    /// The Dolby Vision pass from `input` to `output`, with the intents
    /// of this pass and the metadata files it writes into the frames. It
    /// writes its frames into a Matroska copy, as on the copy's route. It
    /// reads no IVF file beside its input, writes no extraction and no
    /// metadata file, and is not marked as injecting. The caller sets those
    /// fields for a stream it writes. `name` is how a message names the
    /// track. `made_before` holds the metadata files that the steps before
    /// the passes write
    fn conversion(
        &self,
        input: PathBuf,
        format: StreamFormat,
        track: Option<u64>,
        name: String,
        output: Option<PathBuf>,
        made_before: &MadeBefore,
    ) -> Conversion {
        let (dolby_vision, hdr10plus) = self.intents();
        let (rpu_in, hdr10plus_in) = self.metadata_files_read(made_before);
        let (mappings, frame_rate, picture) = match self {
            Pass::Dovi {
                mappings,
                frame_rate,
                picture,
                ..
            } => (mappings.clone(), *frame_rate, Some(*picture)),
            Pass::Carry { .. } | Pass::PatchGpuStream { .. } => {
                (MappingEdits::default(), None, None)
            }
        };

        Conversion {
            input,
            format,
            track,
            moved_nanos: 0,
            name,
            output,
            output_format: StreamFormat::Matroska,
            mappings,
            frame_rate,
            picture,
            muxed_ivf: None,
            timestamps: None,
            extraction: None,
            dolby_vision: dolby_vision.clone(),
            hdr10plus: hdr10plus.clone(),
            rpu_in,
            hdr10plus_in,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
            injects: false,
        }
    }

    /// The RPU file and the HDR10+ JSON the pass writes into the frames.
    /// `made_before` holds the metadata files that the steps before the
    /// passes write
    fn metadata_files_read(&self, made_before: &MadeBefore) -> (Option<PathBuf>, Option<PathBuf>) {
        let (dolby_vision, hdr10plus) = self.intents();
        let rpus = dolby_vision.as_ref().and_then(|dv| match &dv.source {
            RpuSource::Track => None,
            RpuSource::File(path) => Some(path.as_path()),
            RpuSource::Hdr10Plus { .. } | RpuSource::MeasuredHdr10Plus { .. } => {
                made_before.generated.as_deref()
            }
        });
        let json = hdr10plus.as_ref().and_then(|hdr10plus| match hdr10plus {
            Hdr10Plus::Drop => None,
            Hdr10Plus::File(path) => Some(path.as_path()),
            Hdr10Plus::Measured => made_before.measured.as_deref(),
        });

        (rpus.map(Path::to_owned), json.map(Path::to_owned))
    }
}

/// The chains `spec` asks for: one per video track it transforms or
/// extracts HDR metadata from, and one per AV1 track of an IVF file that
/// mkvmerge muxes for a container written anew (`ivf_muxed_by_mkvmerge`).
/// `context` holds the probe of each source, and what the metadata files
/// hold
pub(crate) fn chains(spec: &RemuxSpec, context: &PlanContext) -> Vec<Chain> {
    let transformed = spec.transforms.iter().map(|t| t.track);
    let extracted = spec.extracts.iter().filter_map(|e| match e.subject() {
        ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => Some(track),
        ExtractRef::Track(_) | ExtractRef::Attachment(_) => None,
    });
    let kept_ivf = (spec.tracks.iter().map(TrackSelection::track_ref))
        .filter(|&track| ivf_muxed_by_mkvmerge(spec, context, track));
    let mut tracks: Vec<TrackRef> = Vec::new();
    for track in transformed.chain(extracted).chain(kept_ivf) {
        if !tracks.contains(&track) {
            tracks.push(track);
        }
    }

    tracks
        .into_iter()
        .filter_map(|track| chain(spec, context, track))
        .collect()
}

/// Whether a pass of the job of `spec` reads the encode of `track` out of
/// its scratch file (`Chain::reads_its_encode`). `context` holds the probe
/// of each source, and what the metadata files hold
pub(crate) fn pass_reads_encode(spec: &RemuxSpec, context: &PlanContext, track: TrackRef) -> bool {
    chain(spec, context, track).is_some_and(|chain| chain.reads_its_encode())
}

/// Whether `track`, a track of the file `probe` describes, is an AV1 track
/// of an IVF file that a container written anew keeps without an encode.
/// mkvmerge's own mux of such a file copies the first unit's RPU and HDR10+
/// into the av1C. HDR10+ AV1 keeps HDR10+ out of it. The mux numbers the
/// frames at the header's rate, and leaves out their times. ffmpeg's IVF of
/// a Matroska track has a header of 1000/1. So where mkvmerge writes the
/// output, such a track goes through the IVF file's mux at the track's
/// frame rate and a pass, as a converted one does. A track without that
/// metadata needs the pass for its times alone. Verify checks each such
/// track's frame rate and av1C (`muxed_ivf_check`), whoever writes the
/// output
pub(crate) fn keeps_av1_of_ivf(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let av1 =
        (probe.video(track.id)).is_some_and(|video| VideoCodec::of(video) == Some(VideoCodec::Av1));
    let encoded = (spec.transform(track)).is_some_and(|intents| intents.video_encode().is_some());

    av1 && !encoded && probe.container.is_ivf() && !track.is_derived() && spec.new_file_keeps(track)
}

/// Whether `track` is an AV1 track of an IVF file that mkvmerge muxes into
/// scratch Matroska and a pass writes for the remux (`keeps_av1_of_ivf`).
/// remuxkit's muxer reads the file itself where it writes the output.
/// `context` holds the probe of each source
fn ivf_muxed_by_mkvmerge(spec: &RemuxSpec, context: &PlanContext, track: TrackRef) -> bool {
    let probe = context.sources.get(track.source);
    let kept = probe.is_some_and(|probe| keeps_av1_of_ivf(spec, probe, track));

    kept && !mux::muxes(spec, &context.sources)
}

/// The chain of `track`. A track whose metadata is extracted but whose
/// stream stays as it is gets a pass that only reads. A kept AV1 track of an
/// IVF file that mkvmerge muxes gets a pass that writes it, changed or not.
/// A track whose measured HDR10+ alone is extracted gets no pass
fn chain(spec: &RemuxSpec, context: &PlanContext, track: TrackRef) -> Option<Chain> {
    let probe = context.sources.get(track.source)?;
    let video = probe.video(track.id)?;
    let set = match spec.transform(track) {
        Some(Intents::Video(set)) => Some(set),
        Some(Intents::Audio(_) | Intents::Subtitle(_)) => return None,
        None => None,
    };
    let extracted = |subject: ExtractRef| {
        spec.extracts
            .iter()
            .find(|e| e.subject() == subject)
            .map(|e| e.path().to_owned())
    };
    let rpu_out = extracted(ExtractRef::Rpu(track));
    let hdr10plus_out = extracted(ExtractRef::Hdr10Plus(track));
    let track_out = extracted(ExtractRef::Track(track));

    let container = &probe.container;
    let moved_nanos = match container.is_mp4() {
        true => mkvmerge_move_nanos(spec, probe, track.source),
        false => 0,
    };
    let encode = set.and_then(|set| set.encode);
    let dolby_vision = set.and_then(|set| set.dolby_vision.as_ref());
    let measures_hdr10plus = set.is_some_and(|set| set.hdr10plus == Some(Hdr10Plus::Measured));
    let into_webm = spec.keeps_in_webm(track);
    let drops_own_rpus =
        video.rpu.is_some() && set.is_some_and(|set| drops_own_rpus_for_webm(set, into_webm));
    let injects = set.is_some_and(|set| only_adds_metadata(video, set)) && !drops_own_rpus;
    let generates_from_measurement =
        dolby_vision.is_some_and(|dv| matches!(dv.source, RpuSource::MeasuredHdr10Plus { .. }));
    let measures = measures_hdr10plus || generates_from_measurement;
    // a bake measures the picture it encodes, in its own pass
    let baked = encode.filter(|&encode| bakes_fel(encode, video, container));
    let bake_moved_nanos =
        baked.map(|_| bake_move_nanos(spec, &context.sources, track.source, &video.common));
    let bake = baked.zip(bake_moved_nanos).map(|(encode, moved_nanos)| {
        let written_level6 = set.and_then(written_level6);
        let measured = measures.then(|| measured_picture(video));
        Baked::new(
            video,
            container,
            moved_nanos,
            encode,
            written_level6,
            measured,
        )
    });
    let hdr10plus_measure =
        (measures && bake.is_none()).then(|| Hdr10PlusMeasure::of(video, container, encode));
    // nothing but the measured HDR10+ is extracted: the measuring step
    // writes it, and no pass reads the stream
    let measured_only = measures_hdr10plus
        && hdr10plus_out.is_some()
        && dolby_vision.is_none()
        && rpu_out.is_none()
        && !spec.new_file_keeps(track)
        && track_out.is_none()
        && encode.is_none();
    if measured_only {
        return Some(Chain {
            track,
            hdr10plus_measure,
            bake: None,
            generate: None,
            passes: Vec::new(),
            extraction: None,
            rpu_out: None,
            hdr10plus_out,
            injects,
            kept_ivf: false,
            moved_nanos,
        });
    }

    let carried = carries_rpu_or_hdr10plus(video, set, container, into_webm);
    // a bake's stream declares the static values of the composed picture,
    // and an encode that takes a display from L6 declares those. The frames
    // the encoder reads carry neither
    let written_values = match &bake {
        Some(bake) => Some(bake.hdr10()),
        None => (spec.transform(track))
            .and_then(|intents| level6_static_values(intents, video, container, into_webm)),
    };
    let gpu_stream_patch =
        encode.and_then(|encode| gpu_stream_patch(video, encode, written_values));
    let mut passes = match (set, encode) {
        (Some(set), Some(encode)) if carried => {
            let files = &context.files;
            // the carry of a bake reads the track at the bake's move
            let carried_moved_nanos = bake_moved_nanos.unwrap_or(moved_nanos);
            let mp4 = mp4_source_clock(video, container, carried_moved_nanos);
            let carry = Pass::carry(set, encode, video, gpu_stream_patch, files, into_webm, mp4);
            vec![carry]
        }
        // a bake with nothing to carry writes the track's stream itself. A
        // pass writes a GPU bake's patch into it
        (_, Some(encode)) if bake.is_some() => (gpu_stream_patch.into_iter())
            .map(|patch| Pass::patch_gpu_stream(patch, video, encode.codec))
            .collect(),
        // nothing dynamic is carried across the encode. A pass of its own
        // writes a GPU encode's patch. Without one, the encode run alone
        // makes the track
        (_, Some(encode)) => vec![Pass::patch_gpu_stream(
            gpu_stream_patch?,
            video,
            encode.codec,
        )],
        (set, None) => {
            let all = |set| Pass::all(set, video, container, &context.files);
            set.map(all).unwrap_or_default()
        }
    };
    let kept_ivf = ivf_muxed_by_mkvmerge(spec, context, track);
    let extraction = if passes.is_empty() && bake.is_none() {
        if !kept_ivf && rpu_out.is_none() && hdr10plus_out.is_none() {
            return None;
        }

        // a pass without an intent writes a kept IVF file's track for the
        // remux, and the track's own extraction out of its copy. Otherwise
        // it only reads the metadata, and the extraction step writes the
        // track's own file
        passes.push(Pass::dovi(None, None, video, container, &context.files));
        track_out.filter(|_| kept_ivf)
    } else {
        track_out
    };

    // validate refuses a bake of generated RPUs. A baking chain plans no
    // generate
    let generate = dolby_vision.filter(|_| bake.is_none()).and_then(|dv| {
        let (origin, peak) = match &dv.source {
            RpuSource::Hdr10Plus { peak, file: None } => (Hdr10PlusOrigin::Track, *peak),
            RpuSource::Hdr10Plus {
                peak,
                file: Some(file),
            } => (Hdr10PlusOrigin::File(file.clone()), *peak),
            RpuSource::MeasuredHdr10Plus { peak } => (Hdr10PlusOrigin::Measured, *peak),
            RpuSource::Track | RpuSource::File(_) => return None,
        };

        Some(Generated {
            origin,
            peak,
            // validate refuses a generated RPU without L6 values, so such a
            // spec is planned but never run
            level6: dv.level6.or_else(|| video.level6()).unwrap_or_default(),
            cm_version: dv.cm_version,
        })
    });

    Some(Chain {
        track,
        hdr10plus_measure,
        bake,
        generate,
        passes,
        extraction,
        rpu_out,
        hdr10plus_out,
        injects,
        kept_ivf,
        moved_nanos,
    })
}

/// The clock the carry reads `video` at, a track of a file in `container`,
/// whose blocks the job moves by `moved_nanos`. `None` for a file that is
/// no MP4.
///
/// The carry writes the frames at the job's move, where mkvmerge would put
/// its copy of the track. A track the output keeps is at 0 or later there.
/// A track the output does not keep can start before 0. The move is then
/// made longer to start it at 0 (`move_from_0_nanos`), as its encode's
/// offset is (`unkept_encode_offset_micros`)
fn mp4_source_clock(
    video: &VideoTrack,
    container: &ContainerInfo,
    moved_nanos: i64,
) -> Option<Mp4SourceClock> {
    if !container.is_mp4() {
        return None;
    }

    Some(Mp4SourceClock {
        moved_nanos: move_from_0_nanos(moved_nanos, &video.common, container),
        ffprobe_start_micros: file_start_micros(container),
    })
}

/// Whether the output of `spec` takes `track`, a video track of the MP4
/// file `probe` describes, from the stream a pass writes of it. mkvmerge
/// reads that stream at the times the pass gives it, where it would put its
/// own copy of the track
pub(crate) fn converts_mp4_video(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let converted = spec
        .transform(track)
        .and_then(Intents::video)
        .is_some_and(|set| set.encode.is_none() && set.asks_metadata_pass());

    converted && probe.container.is_mp4() && spec.new_file_keeps(track)
}

/// Whether the output of `spec` takes `track`, a video track of the MP4
/// file `probe` describes, from the stream its bake writes. The bake reads
/// the track at the times remuxkit's MP4 reader gives it, moved as the
/// output moves the file's kept tracks (`bake_move_nanos`)
pub(crate) fn bakes_mp4_video(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let encode = spec.transform(track).and_then(Intents::video_encode);
    let video = probe.video(track.id);
    let baked = encode
        .zip(video)
        .is_some_and(|(encode, video)| bakes_fel(encode, video, &probe.container));

    baked && probe.container.is_mp4() && spec.new_file_keeps(track)
}

/// Whether the passes that `set` asks of `video` only add metadata it
/// lacks: RPUs to a track without them, or HDR10+ to one without it. They
/// then change none of the track's own metadata
fn only_adds_metadata(video: &VideoTrack, set: &VideoIntents) -> bool {
    let (has_rpus, has_hdr10plus) = (video.rpu.is_some(), has_hdr10plus(video));
    let dolby_vision = set.dolby_vision.as_ref();
    let changes_rpus = has_rpus && dolby_vision.is_some_and(|dv| !dv.asks_nothing());
    let adds_rpus = !has_rpus
        && dolby_vision
            .is_some_and(|dv| dv.source != RpuSource::Track && dv.target != DvTarget::Removed);
    let changes_hdr10plus = has_hdr10plus && set.hdr10plus.is_some();
    let adds_hdr10plus = !has_hdr10plus
        && matches!(
            set.hdr10plus,
            Some(Hdr10Plus::File(_) | Hdr10Plus::Measured)
        );

    (adds_rpus || adds_hdr10plus) && !changes_rpus && !changes_hdr10plus
}

/// The stream a chain wrote for the remux
pub(crate) struct Converted {
    pub(crate) track: TrackRef,
    pub(crate) stream: PathBuf,
    /// How the stream is stored: a bare HEVC stream, a bake's AV1 in IVF,
    /// or a Matroska copy with the track alone of an AV1 encode, of a
    /// converted AV1 track, or of a kept IVF file's track
    pub(crate) format: StreamFormat,
    /// The file of the times of the stream's frames, when the stream is an
    /// encode's, the copy of an IVF file's track, or the bare stream of an
    /// MP4 track. mkvmerge counts the times of a bare stream from 0 without
    /// one. It numbers the AV1 frames of IVF at one rate
    pub(crate) timestamps: Option<PathBuf>,
}

impl Chain {
    /// Whether a bake or a pass rewrites the stream. A chain that only
    /// reads leaves the track as its source has it. A kept AV1 track of an
    /// IVF file is written anew, changed or not
    pub(crate) fn changes_stream(&self) -> bool {
        self.bake.is_some() || self.kept_ivf || self.passes.iter().any(Pass::changes_stream)
    }

    /// Whether the chain is the carry of an encoded track
    pub(crate) fn carries(&self) -> bool {
        matches!(self.passes[..], [Pass::Carry { .. }])
    }

    /// Whether a pass reads the encode of the chain's track: the carry, or
    /// the pass that writes a GPU encode's patch alone
    pub(crate) fn reads_its_encode(&self) -> bool {
        matches!(
            self.passes[..],
            [Pass::Carry { .. } | Pass::PatchGpuStream { .. }]
        )
    }

    /// Whether a bake or a pass writes the stream of the track's encode.
    /// Either writes an AV1 encode's IVF at one frame per step
    pub(crate) fn writes_its_encode(&self) -> bool {
        self.bake.is_some() || self.reads_its_encode()
    }

    /// Adds the chain's steps to `graph` and returns the stream the last
    /// pass writes. The first pass reads the track out of `source`, whose
    /// `format` numbers the track `number`. The last pass writes the
    /// track's own extraction, scratch for the remux when the container
    /// keeps the track, and no stream otherwise. It also writes the
    /// metadata extractions. A kept AV1 track, carried or converted, is
    /// written to scratch for the remux. The pass writes the track's own
    /// extraction beside it, as the IVF it writes of the track extracted
    /// alone. mkvmerge muxes a kept IVF file into Matroska before the pass
    /// reads it. The pass writes the times of the IVF file's frames for the
    /// remux.
    ///
    /// A carry also reads the track's encode out of the scratch file
    /// ffmpeg wrote, `encoded`. So does the pass that writes the static
    /// HDR10 values alone. A baked track's carry reads the bake's encode
    /// instead. A bake without a carry writes the track's stream itself
    pub(crate) fn add(
        &self,
        graph: &mut Graph,
        source: &Path,
        format: StreamFormat,
        number: Option<u64>,
        kept: bool,
        encoded: Option<ScratchEncode<'_>>,
    ) -> Option<Converted> {
        let mut made_before = self.made_before(graph, source, format, number);
        let mut muxed_bake = None;
        let for_mkvmerge = |path, is_extraction| StreamTarget {
            path,
            is_extraction,
            times_reader: FrameTimesReader::Mkvmerge,
        };
        match &self.bake {
            Some(bake) if self.passes.is_empty() => {
                let baked_format = bake.stream_format();
                let stream = self.stream_output(graph, kept, baked_format)?;
                // a bare stream goes to the extraction
                let extracted = self.extraction.is_some();
                let target = for_mkvmerge(stream, extracted);
                let baked = bake.add(graph, source, number, self.name(), target);
                return kept.then_some(Converted {
                    track: self.track,
                    stream: baked.stream,
                    format: baked_format,
                    timestamps: Some(baked.timestamps),
                });
            }
            Some(bake) => {
                let stream = graph.scratch_path(bake.stream_format().extension());
                let target = for_mkvmerge(stream, false);
                let baked = bake.add(graph, source, number, self.name(), target);
                muxed_bake = Some(baked.muxed(graph));
                made_before.measured = baked.hdr10plus;
            }
            None => {}
        }

        // the bake's times are the source's own
        let encoded = match &muxed_bake {
            Some(path) => Some(ScratchEncode {
                path,
                number: MUXED_TRACK_NUMBER,
                file_start: 0,
            }),
            None => encoded,
        };
        let (mut input, mut format, mut number) = (source.to_owned(), format, number);
        // mkvmerge copies the first unit's metadata of an IVF file into the
        // av1C, and makes a record of its RPU. The pass over the Matroska
        // file takes both out. A GPU encode's patch reads the encode alone
        let mut muxed_ivf = match self.passes.first() {
            Some(Pass::Dovi { frame_rate, .. }) if format == StreamFormat::Ivf && kept => {
                let muxed = ivf_muxed_into_matroska(graph, source, *frame_rate);
                (input, format) = (muxed, StreamFormat::Matroska);
                Some(source)
            }
            _ => None,
        };
        let mut converted = None;
        for (i, pass) in self.passes.iter().enumerate() {
            let last = i + 1 == self.passes.len();
            let written_format = pass.written_format(kept);
            let output = match last {
                true => self.stream_output(graph, kept, written_format),
                false => Some(graph.scratch_path(written_format.extension())),
            };
            let (rpu_out, hdr10plus_out) = match last {
                true => (self.rpu_out.clone(), self.hdr10plus_out.clone()),
                false => (None, None),
            };
            // a Matroska stream is scratch for the remux. Its pass writes the
            // track's own extraction beside it
            let mut extraction = (self.extraction.clone())
                .filter(|_| last && written_format == StreamFormat::Matroska);
            let timestamps;
            let node = match pass {
                Pass::Dovi { .. } => {
                    // the final mux gives the copy the IVF file's frame times
                    let muxed_ivf = muxed_ivf.take().map(|ivf| MuxedIvf {
                        ivf: ivf.to_owned(),
                        timestamps: graph.scratch_path("txt"),
                    });
                    // a bare stream holds no times. mkvmerge reads those
                    // of an MP4 track from a file the pass writes
                    let mp4_timestamps = (format == StreamFormat::Mp4
                        && written_format == StreamFormat::Raw
                        && kept
                        && output.is_some())
                    .then(|| graph.scratch_path("txt"));
                    timestamps = (muxed_ivf.as_ref().map(|muxed| muxed.timestamps.clone()))
                        .or_else(|| mp4_timestamps.clone());
                    let moved_nanos = match format {
                        StreamFormat::Mp4 => self.moved_nanos,
                        StreamFormat::Raw | StreamFormat::Matroska | StreamFormat::Ivf => 0,
                    };
                    let (name, written) = (self.name(), output.clone());
                    converting(Conversion {
                        moved_nanos,
                        output_format: written_format,
                        muxed_ivf,
                        timestamps: mp4_timestamps,
                        extraction: extraction.take(),
                        rpu_out,
                        hdr10plus_out,
                        injects: self.injects,
                        ..pass.conversion(input, format, number, name, written, &made_before)
                    })
                }
                Pass::Carry { .. } => {
                    let carry = number
                        .and_then(|track| pass.carry_of(self.name(), input, track, &made_before));
                    let (Some(carry), Some(_)) = (carry, &output) else {
                        break;
                    };
                    // only mkvmerge reads the timestamps file
                    timestamps = kept.then(|| graph.scratch_path("txt"));
                    carrying(Carry {
                        encoded: encoded.map(|e| (e.path.to_owned(), e.number)),
                        file_start: encoded.map_or(0, |e| e.file_start),
                        output: output.clone(),
                        output_format: written_format,
                        timestamps: timestamps.clone(),
                        extraction: extraction.take(),
                        rpu_out,
                        hdr10plus_out,
                        injects: self.injects,
                        baked: self.bake.is_some(),
                        ..carry
                    })
                }
                Pass::PatchGpuStream {
                    patch,
                    codec,
                    frame_duration,
                    frame_rate,
                } => {
                    let (Some(encoded), Some(written)) = (encoded, &output) else {
                        break;
                    };
                    timestamps = kept.then(|| graph.scratch_path("txt"));
                    patch_gpu_stream::patching(GpuStreamPass {
                        encoded: (encoded.path.to_owned(), encoded.number),
                        name: self.name(),
                        output: written.clone(),
                        // the last pass writes a bare stream to the extraction
                        output_is_extraction: last && self.extraction.is_some(),
                        codec: *codec,
                        timestamps: timestamps.clone(),
                        frame_duration: *frame_duration,
                        frame_rate: *frame_rate,
                        patch: *patch,
                    })
                }
            };
            graph.add(node);

            // a later pass reads the stream the one before wrote. Only the
            // last pass may write none
            let Some(written) = output else {
                break;
            };

            (input, format, number) = (written.clone(), written_format, None);
            converted = last.then_some(Converted {
                track: self.track,
                stream: written,
                format: written_format,
                timestamps,
            });
        }

        converted
    }

    /// What the Matroska copy makes of the track numbered `number` in
    /// `source`. It converts the frames of a track that is not encoded,
    /// and carries the metadata of an encoded one. It writes the static
    /// HDR10 values into an encode that carries nothing dynamic. The steps
    /// that measure the track's HDR10+ and that generate its RPUs are
    /// added to `graph`
    pub(crate) fn rewritten(&self, graph: &mut Graph, source: &Path, number: u64) -> Rewritten {
        let pass = (self.passes.first()).expect("a chain with no pass keeps no track");
        let format = StreamFormat::Matroska;
        match pass {
            Pass::PatchGpuStream { patch, .. } => Rewritten::GpuStreamPatch {
                track: number,
                patch: *patch,
            },
            Pass::Carry { .. } => {
                let made_before = self.made_before(graph, source, format, Some(number));
                let carry = pass.carry_of(self.name(), source.to_owned(), number, &made_before);
                let carry = carry.expect("a carry's pass makes a carry");
                Rewritten::Carry(Box::new(Carry {
                    rpu_out: self.rpu_out.clone(),
                    hdr10plus_out: self.hdr10plus_out.clone(),
                    injects: self.injects,
                    ..carry
                }))
            }
            Pass::Dovi { .. } => {
                let converted = self.conversion_in_the_output(graph, source, format, Some(number));
                Rewritten::Conversion(Box::new(converted))
            }
        }
    }

    /// The conversion that the writer of the output makes of the frames of
    /// the track numbered `number` in `source`, as it writes them: the
    /// Matroska copy, or the mux. `format` says how `source` numbers the
    /// track. A bare stream's has no number. The conversion writes the
    /// chain's metadata extractions. The steps that measure the track's
    /// HDR10+ and that generate its RPUs are added to `graph`
    pub(crate) fn conversion_in_the_output(
        &self,
        graph: &mut Graph,
        source: &Path,
        format: StreamFormat,
        number: Option<u64>,
    ) -> Conversion {
        let pass = (self.passes.first()).expect("a chain with no pass keeps no track");
        let made_before = self.made_before(graph, source, format, number);
        let (source, name) = (source.to_owned(), self.name());

        Conversion {
            rpu_out: self.rpu_out.clone(),
            hdr10plus_out: self.hdr10plus_out.clone(),
            injects: self.injects,
            ..pass.conversion(source, format, number, name, None, &made_before)
        }
    }

    /// Where the chain's last step writes the track's stream, stored as
    /// `format`: the track's own extraction, scratch for the remux when the
    /// container keeps the track, and nowhere otherwise. A Matroska stream
    /// is scratch for the remux, and its pass writes the extraction beside
    /// it
    fn stream_output(
        &self,
        graph: &mut Graph,
        kept: bool,
        format: StreamFormat,
    ) -> Option<PathBuf> {
        match &self.extraction {
            Some(_) if format == StreamFormat::Matroska => {
                Some(graph.scratch_path(format.extension()))
            }
            Some(extraction) => Some(extraction.clone()),
            None if !kept => None,
            None => Some(graph.scratch_path(format.extension())),
        }
    }

    /// How a message names the chain's track: `video #0`
    pub(super) fn name(&self) -> String {
        format!("video #{}", self.track)
    }

    /// Adds the steps before the passes to `graph` and returns the metadata
    /// files they write. They read the track numbered `number` in
    /// `source`, whose `format` numbers it
    fn made_before(
        &self,
        graph: &mut Graph,
        source: &Path,
        format: StreamFormat,
        number: Option<u64>,
    ) -> MadeBefore {
        let measured = self.measured(graph, source, format, number);
        let generated = self.generated(graph, source, format, number, measured.as_ref());

        MadeBefore {
            generated,
            measured: measured.map(|measured| measured.json),
        }
    }

    /// The RPU file the chain generates before its passes, with its step
    /// added to `graph`. `measured` holds what the chain's measuring step
    /// writes
    fn generated(
        &self,
        graph: &mut Graph,
        source: &Path,
        format: StreamFormat,
        number: Option<u64>,
        measured: Option<&MeasuredFiles>,
    ) -> Option<PathBuf> {
        let generated = self.generate.as_ref()?;
        let path = graph.scratch_path("rpu.bin");
        let node = generated.node(source, format, number, self.name(), path.clone(), measured);
        graph.add(node);

        Some(path)
    }

    /// The files the chain's measuring step writes, with the step added to
    /// `graph`. The step reads the track numbered `number` in `source`,
    /// whose `format` numbers it. A chain with no pass writes the JSON as
    /// the track's HDR10+ extraction. Any other chain writes it to scratch.
    /// Its last pass writes the extraction from the output's frames. The
    /// L1 values are written to scratch when the chain generates RPUs from
    /// the measurement
    fn measured(
        &self,
        graph: &mut Graph,
        source: &Path,
        format: StreamFormat,
        number: Option<u64>,
    ) -> Option<MeasuredFiles> {
        let measure = self.hdr10plus_measure.as_ref()?;
        let output = match &self.hdr10plus_out {
            Some(extraction) if self.passes.is_empty() => extraction.clone(),
            _ => graph.scratch_path("json"),
        };
        let generates_from_measurement = (self.generate.as_ref())
            .is_some_and(|generated| matches!(generated.origin, Hdr10PlusOrigin::Measured));
        let level1 = generates_from_measurement.then(|| graph.scratch_path("level1.json"));
        let measurement = Measurement {
            input: source.to_owned(),
            format,
            codec: measure.codec,
            track: number,
            name: self.name(),
            filters: measure.filters.clone(),
            size: measure.size,
            picture: measure.picture,
            files: MeasuredFiles {
                json: output.clone(),
                level1: level1.clone(),
            },
        };
        graph.add(Node {
            step: Step::MeasureHdr10Plus(Box::new(measurement)),
            reads: vec![source.to_owned()],
            writes: [output.clone()].into_iter().chain(level1.clone()).collect(),
            rewrites: None,
        });

        Some(MeasuredFiles {
            json: output,
            level1,
        })
    }
}

impl Generated {
    /// The step that writes the RPU file `path`. It reads the HDR10+
    /// metadata of the track numbered `track` in `source`, the picked JSON,
    /// or the JSON in `measured`. A message names that track `name`. With a
    /// measurement it also reads the L1 values in `measured`
    fn node(
        &self,
        source: &Path,
        format: StreamFormat,
        track: Option<u64>,
        name: String,
        path: PathBuf,
        measured: Option<&MeasuredFiles>,
    ) -> Node {
        let level1 = measured.and_then(|measured| measured.level1.clone());
        let generate = Generate::new(
            path.clone(),
            ShotPeakSource::new(self.peak),
            level1.clone(),
            self.level6,
            self.cm_version,
        );
        let json = match &self.origin {
            Hdr10PlusOrigin::File(json) => json.as_path(),
            Hdr10PlusOrigin::Measured => {
                let measured =
                    measured.expect("a chain that generates from a measurement measures");
                measured.json.as_path()
            }
            Hdr10PlusOrigin::Track => {
                return converting(Conversion {
                    input: source.to_owned(),
                    format,
                    track,
                    // the RPU file holds no times. An MP4 track's earliest
                    // frame is moved to 0
                    moved_nanos: 0,
                    name,
                    output: None,
                    output_format: StreamFormat::Raw,
                    mappings: MappingEdits::default(),
                    frame_rate: None,
                    picture: None,
                    muxed_ivf: None,
                    timestamps: None,
                    extraction: None,
                    dolby_vision: None,
                    hdr10plus: None,
                    rpu_in: None,
                    hdr10plus_in: None,
                    rpu_out: None,
                    hdr10plus_out: None,
                    generate: Some(generate),
                    injects: false,
                });
            }
        };

        Node {
            step: Step::Generate {
                json: json.to_owned(),
                generate,
            },
            reads: [json.to_owned()].into_iter().chain(level1).collect(),
            writes: vec![path],
            rewrites: None,
        }
    }
}

/// The node of `conversion`: it reads its input, the IVF file its input was
/// muxed from and the metadata files it takes. It writes its output, the
/// track's extraction and the files it makes
fn converting(conversion: Conversion) -> Node {
    let muxed_ivf = conversion.muxed_ivf.as_ref();
    let reads = [
        Some(&conversion.input),
        muxed_ivf.map(|muxed| &muxed.ivf),
        conversion.rpu_in.as_ref(),
        conversion.hdr10plus_in.as_ref(),
    ];
    let generated = conversion.generate.as_ref().map(|g| &g.path);
    let writes = [
        conversion.output.as_ref(),
        conversion.extraction.as_ref(),
        muxed_ivf.map(|muxed| &muxed.timestamps),
        conversion.timestamps.as_ref(),
        conversion.rpu_out.as_ref(),
        conversion.hdr10plus_out.as_ref(),
        generated,
    ];

    Node {
        reads: reads.into_iter().flatten().cloned().collect(),
        writes: writes.into_iter().flatten().cloned().collect(),
        step: Step::Convert(Box::new(conversion)),
        rewrites: None,
    }
}

/// Adds the step that muxes the IVF file `ivf` into a scratch Matroska file,
/// and returns that file. Its frames lie at `frame_rate`, the track's frame
/// rate. The pass that reads the file writes the frames' own times for the
/// remux
fn ivf_muxed_into_matroska(
    graph: &mut Graph,
    ivf: &Path,
    frame_rate: Option<(u32, u32)>,
) -> PathBuf {
    let path = graph.scratch_path(StreamFormat::Matroska.extension());
    graph.add(Node {
        step: Step::Remux {
            args: mkvmerge::ivf_args(ivf, frame_rate, &path),
        },
        reads: vec![ivf.to_owned()],
        writes: vec![path.clone()],
        rewrites: None,
    });

    path
}

/// The node of `carry`: it reads the source, the encode and the metadata
/// files it takes, and writes its stream and the files it makes
fn carrying(carry: Carry) -> Node {
    let encoded = carry.encoded.as_ref().map(|(path, _)| path);
    let reads = [
        Some(&carry.source),
        encoded,
        carry.rpu_in.as_ref(),
        carry.hdr10plus_in.as_ref(),
    ];
    let writes = [
        carry.output.as_ref(),
        carry.timestamps.as_ref(),
        carry.extraction.as_ref(),
        carry.rpu_out.as_ref(),
        carry.hdr10plus_out.as_ref(),
    ];

    Node {
        reads: reads.into_iter().flatten().cloned().collect(),
        writes: writes.into_iter().flatten().cloned().collect(),
        step: Step::Carry(Box::new(carry)),
        rewrites: None,
    }
}

/// The spec rewritten for mkvmerge. A track that an earlier step
/// converted or encoded is taken from the scratch file that step wrote,
/// not from its source file. So is a track that mkvmerge would write
/// mislabelled from its MP4 file. Each scratch file is one of the extras
pub(crate) struct Lowered {
    pub(crate) spec: RemuxSpec,
    /// The probe of each file `spec` reads: the input's, then each
    /// extra's
    pub(crate) probes: Vec<MediaInfo>,
    /// The mkvmerge file ids of the scratch Matroska files: ffmpeg's
    /// encodes, and the copies of a carry or a pass. mkvmerge drops the track
    /// tags of these files
    pub(crate) scratch_matroska: Vec<usize>,
    /// The milliseconds mkvmerge adds to the times of a track it reads, by
    /// the track's ref in `spec`
    pub(crate) moved_ms: Vec<(TrackRef, i64)>,
    /// The file mkvmerge reads the times of a stream's frames from, by the
    /// stream's file id: a carried stream, the copy of an IVF file's track,
    /// or the bare stream of a converted MP4 track
    pub(crate) timestamps: Vec<(usize, PathBuf)>,
    /// The tracks mkvmerge writes disabled, by the track's ref in `spec`
    pub(crate) disabled: Vec<TrackRef>,
}

/// Rewrites `spec` for mkvmerge. Each converted track is taken from its
/// own scratch file, where it is track 0. A Matroska one counts among the
/// scratch Matroska files, whose track tags mkvmerge drops. The encoded
/// tracks of a source are taken from that source's scratch files, in the
/// order `scratches` lists them. Every scratch file becomes an extra. A
/// moved track's `Keep` edits become its source track's values, since the
/// scratch file has nothing to keep. Each of `relabelled` is taken from the
/// scratch file the extraction of its MP4 file wrote
/// (`read_relabelled_from_scratch`). A video copied from an MP4 file beside
/// another track of the file can be read from the file again, as an extra
/// of its own (`read_mp4_videos_alone`). A track read from an MP4 file
/// keeps its own name (`clear_names_mkvmerge_would_borrow`). A track read
/// from a scratch file keeps the enabled flag of its MP4 track
/// (`disabled_in_scratch`)
pub(crate) fn lower(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    converted: &[Converted],
    scratches: &[encode::Scratch],
    relabelled: &[RelabelledTrack],
) -> Lowered {
    let mut lowered = spec.clone();
    let mut probes = probes.to_vec();

    let mut timestamps = Vec::new();
    let mut scratch_matroska = Vec::new();
    for converted in converted {
        let track = converted.track;
        let video = probes
            .get(track.source)
            .and_then(|p| p.video(track.id))
            .cloned();
        let Some(mut video) = video else {
            continue;
        };
        let to = TrackRef::new(lowered.extras.len() + 1, 0);
        let container = &probes[track.source].container;
        if !point_selection_at_scratch(&mut lowered, track, to, &video.common, container) {
            continue;
        }

        lowered.extras.push(converted.stream.clone());
        if let Some(intents) = spec.transform(track)
            && let Some(encode) = intents.video_encode()
        {
            let container = &probes[track.source].container;
            let into_webm = spec.keeps_in_webm(track);
            let from_level6 = level6_static_values(intents, &video, container, into_webm);
            if let Cow::Owned(encoded_from) =
                source_of_encode(intents, &video, container, into_webm)
            {
                video = encoded_from;
            }

            // AV1 holds no shape of a pixel, so an IVF file loses it
            let display_size = (converted.format == StreamFormat::Ivf)
                .then(|| display_size_of_encode(&video, encode))
                .flatten();
            describe_as_encoded(&mut video, encode);
            video.display_size = display_size;
            // ffmpeg's track entry holds the light level of the frames its
            // encoder reads. The frames of a GPU's AV1 lose theirs. A pass
            // writes the light level of `from_level6` into its stream
            if ffmpeg::frames_lose_static_side_data(encode)
                && let Some(hdr10) = from_level6
            {
                give_header_light_level(&mut video, hdr10);
            }
        }

        if let Some(file) = &converted.timestamps {
            timestamps.push((to.source, file.clone()));
        }

        // mkvmerge drops the track tags of a Matroska copy: an encode's are
        // ffmpeg's, and a converted track's would not come with a bare
        // stream of it either. The copy's blocks keep their times, which a
        // DefaultDuration on the command line would count anew from 0. The
        // copy's entry holds the DefaultDuration
        if converted.format == StreamFormat::Matroska {
            scratch_matroska.push(to.source);
            if let Some(header) = &mut video.header {
                header.default_duration = None;
            }
        }

        video.common.index = 0;
        let format = converted.format.probe_format();
        probes.push(scratch_probe(format, vec![Track::Video(Box::new(video))]));
    }

    for scratch in scratches {
        lowered.extras.push(scratch.path.clone());
        let source = lowered.extras.len();
        let mut tracks = Vec::new();
        for (id, (track, encode)) in scratch.tracks.iter().enumerate() {
            let Some(probe) = probes.get(track.source) else {
                continue;
            };
            let mut made = match encode {
                Encode::Audio(encode) => {
                    let Some(mut audio) = probe.audio(track.id).cloned() else {
                        continue;
                    };
                    audio.channels = encode.encoded_channels(audio.channels);
                    Track::Audio(audio)
                }
                Encode::Video(encode) => {
                    let Some(mut video) = probe.video(track.id).cloned() else {
                        continue;
                    };
                    describe_as_encoded(&mut video, *encode);
                    Track::Video(Box::new(video))
                }
            };
            let Some(common) = made.common_mut() else {
                continue;
            };

            // a carried track's selection already points at its carry's
            // stream. A track that is only extracted has no selection.
            // Neither selection is changed here
            let to = TrackRef::new(source, id as u64);
            let kept = kept_values(*track, common);
            point_selection_at_scratch(&mut lowered, *track, to, &kept, &probe.container);

            common.index = id as u32;
            common.codec = encode.probe_name().to_owned();
            common.codec_id = Some(encode.codec_id().to_owned());
            tracks.push(made);
        }

        probes.push(scratch_probe("matroska,webm", tracks));
        scratch_matroska.push(source);
    }

    let mut moved_ms = read_relabelled_from_scratch(
        spec,
        &mut lowered,
        &mut probes,
        &mut scratch_matroska,
        relabelled,
    );
    let video_inputs = read_mp4_videos_alone(spec, &mut lowered, &mut probes);
    clear_names_mkvmerge_would_borrow(&mut lowered, &probes);
    let disabled = disabled_in_scratch(spec, &lowered, &probes);

    // each input as its file id in `lowered`, with the file id in `spec`
    // of the file it reads
    let spec_files = (0..=spec.extras.len()).map(|source| (source, source));
    let videos_alone = (video_inputs.iter()).map(|input| (input.file, input.source));
    // mkvmerge shifts an MP4's times so that the earliest track it reads
    // from the file starts at 0. An encoded, converted or relabelled track
    // is read from its scratch file instead. When that track was the MP4's
    // earliest, mkvmerge shifts the MP4's other tracks further than a
    // plain remux would. A sync on those tracks fixes that. A video read
    // in an input of its own is shifted by its own start. A sync on each
    // input of the MP4 fixes that too. The scratch files of encodes and
    // conversions already hold the times of a plain remux. mkvmerge takes
    // a sync in whole milliseconds, the nearest to the gap
    for (file, source) in spec_files.chain(videos_alone) {
        let read = || lowered.tracks.iter().filter(move |t| t.source == file);
        if read().next().is_none() {
            continue;
        }

        // the input's tracks are some of the tracks the job's move counts
        // of the file. Each move counts the start the reader gives a track
        // it times, also a move from ffprobe's starts (`mkvmerge_move_nanos`)
        let (source_probe, input_probe) = (&probes[source], &probes[file]);
        let plain = mkvmerge_move_nanos(spec, source_probe, source);
        let actual = mkvmerge_move_nanos(&lowered, input_probe, file);
        let read_twice = video_inputs.iter().any(|input| input.source == source);
        debug_assert!(
            !read_twice || plain >= actual,
            "a negative sync on input {file} of file {source}"
        );
        let ms = mkvmerge::nearest_signed_millis(plain.saturating_sub(actual));
        if ms != 0 {
            moved_ms.extend(read().map(|t| (t.track_ref(), ms)));
        }
    }

    // mkvmerge is not asked for a track it leaves out. Up to here a
    // selection keeps its place in `lowered`
    let mut asked = (spec.tracks.iter()).map(|kept| {
        let probe = probes.get(kept.source);
        !probe.is_some_and(|probe| left_out_by_mkvmerge(spec, probe, kept.track_ref()))
    });
    lowered.tracks.retain(|_| asked.next().unwrap_or(true));

    Lowered {
        spec: lowered,
        probes,
        scratch_matroska,
        moved_ms,
        timestamps,
        disabled,
    }
}

/// The probe of a scratch file of `format`, as ffprobe names it, that holds
/// `tracks`
pub(super) fn scratch_probe(format: &str, tracks: Vec<Track>) -> MediaInfo {
    MediaInfo {
        container: ContainerInfo {
            format: Some(format.to_owned()),
            ..ContainerInfo::default()
        },
        tracks,
        attachments: Vec::new(),
    }
}

/// Changes the probe of `video` to describe the track `encode` makes.
/// The encoded track has the encoded size and no container crop. Its
/// DefaultDuration is cleared. mkvmerge would count the track's times
/// from 0 with it. It has no pose of its own: the encode refuses a picture
/// its container turns. It has no display size from its container either.
/// ffmpeg's encode states the shape of its pixels itself
fn describe_as_encoded(video: &mut VideoTrack, encode: VideoEncode) {
    let (shown_width, shown_height) = video.shown_size();
    (video.width, video.height) = encode.picture_size(shown_width, shown_height);
    video.cropping = None;
    video.pose = None;
    video.display_size = None;
    if let Some(header) = &mut video.header {
        header.default_duration = None;
    }
}

/// The display size of the track `encode` makes of `video`. Its height is
/// the encoded picture's. Its width shows the cropped picture in the shape
/// of its pixels, in whole pixels. `None` for square pixels, or pixels of
/// an unknown shape
fn display_size_of_encode(video: &VideoTrack, encode: VideoEncode) -> Option<(u32, u32)> {
    video.sample_aspect.filter(|pixel| pixel.num != pixel.den)?;
    let aspect = display_aspect_of_encode(video, &encode)?;
    let (shown_width, shown_height) = video.shown_size();
    let (_, height) = encode.picture_size(shown_width, shown_height);

    Some(((aspect * f64::from(height)).round() as u32, height))
}

/// Gives the header of `video` the light level of `hdr10`, where it holds
/// none. A light level with one value known gives the other as 0, as the
/// stream holds it. A value the header holds stays. mkvmerge's route passes
/// the header on
fn give_header_light_level(video: &mut VideoTrack, hdr10: Hdr10Info) {
    let Some(light) = StaticHdr10::from(hdr10).light_level else {
        return;
    };

    let header = video.header.get_or_insert_with(TrackHeader::default);
    header.max_content_light.get_or_insert(light.max_cll.into());
    header.max_frame_light.get_or_insert(light.max_fall.into());
}

/// Points the selection of `track` at `scratch_track`, the track of a
/// scratch file that holds its converted or encoded stream. mkvmerge
/// takes each kept track from the file and the track id its selection
/// names, and the source file still holds the old stream. The selection
/// keeps its place in the output's track order.
///
/// The UID is dropped, since the scratch track has a new one. Each `Keep`
/// edit becomes the value of `kept` (`resolve`). Those are the source
/// track's values, or the baseline of a derived track. The scratch file has
/// no language, name or flags to keep. `container` is the file the source
/// track is in.
///
/// Returns `false` when the spec keeps no such track
pub(super) fn point_selection_at_scratch(
    lowered: &mut RemuxSpec,
    track: TrackRef,
    scratch_track: TrackRef,
    kept: &TrackCommon,
    container: &ContainerInfo,
) -> bool {
    let Some(selection) = lowered.track_mut(track) else {
        return false;
    };
    selection.source = scratch_track.source;
    selection.id = scratch_track.id;
    selection.derived = scratch_track.derived;
    selection.uid = None;
    resolve(selection, kept, container);
    let kind = selection.kind;

    // mkvmerge looks a sync up by the track its selection names. The rest
    // of the transform is done: the scratch file holds its result
    let sync = lowered.transform(track).and_then(Intents::sync);
    lowered.transforms.retain(|t| t.track != track);
    if sync.is_some() {
        lowered.transforms.push(TrackTransform {
            track: scratch_track,
            intents: Intents::of(kind).with_sync(sync),
        });
    }

    true
}

/// Replaces each `Keep` edit of `selection` with the value of `kept`.
/// `container` is the file the track is in. A bare stream has no flags, so
/// the flags of its track stay `Keep`. mkvmerge then gives the track the
/// flags it gives a bare stream's track in a plain remux
pub(crate) fn resolve(
    selection: &mut TrackSelection,
    kept: &TrackCommon,
    container: &ContainerInfo,
) {
    if !container.is_bare_stream() {
        for flag in TrackFlag::ALL {
            let edit = selection.flag_mut(flag);
            if edit.is_none() {
                *edit = Some(flag.of(kept));
            }
        }
    }
    if selection.language.is_none() {
        selection.language = kept.language_ietf.clone().or_else(|| kept.language.clone());
    }
    if selection.name == Edit::Keep {
        selection.name = kept.title.clone().map_or(Edit::Keep, Edit::Set);
    }
}

/// The disagreements between `video`, a track a conversion or an encode
/// wrote, and what `intents` asked of `source`. `source_container` is
/// the file the source track is in. `container` is the file `video` is
/// in. A bare stream, HEVC or IVF, has no configuration record, so there
/// only the RPU speaks. `files` holds what the intents' metadata files
/// hold. `into_webm` says whether the output is a WebM file that keeps
/// the track.
///
/// An encoded track without a Dolby Vision intent must keep its RPUs
/// when `carries_rpu` says the encode carries them. Otherwise it must
/// hold none. An encoded track without an HDR10+ intent must hold HDR10+
/// metadata when `carries_hdr10plus` says the encode carries it.
/// Otherwise it must hold none. A baked track's RPUs must map by the
/// identity, since its picture is already mapped. An AV1 track must have
/// a record of profile 10, with the compatibility id of its colour. Its
/// RPUs must be of the profile the target gives them. Its av1C must hold
/// no RPU and no HDR10+. Verify checks the av1C of an IVF file's track
/// muxed without an encode beside its frame rate (`muxed_ivf_check`).
///
/// `record_by_remuxkit` says that remuxkit's copy or its muxer wrote the
/// track's record. An HEVC track's record then has the compatibility id
/// of `source`'s colour, as the probe gives it, as it has in AV1
/// (`dovi::written_record_profile`)
#[allow(clippy::too_many_arguments)]
pub(crate) fn check(
    intents: &Intents,
    source: &VideoTrack,
    source_container: &ContainerInfo,
    video: &VideoTrack,
    container: &ContainerInfo,
    files: &HdrMetadataFiles,
    into_webm: bool,
    record_by_remuxkit: bool,
) -> Vec<Divergence> {
    let Intents::Video(set) = intents else {
        // nothing to check for sync
        return Vec::new();
    };
    let encoded = set.encode.is_some();
    let implied = implied_dolby_vision(source, set, source_container, into_webm);
    let dolby_vision = set.dolby_vision.as_ref().or(implied.as_ref());
    let mut out = Vec::new();

    if let Some(dv) = dolby_vision {
        let (start, from) = starting_rpu(dv, source, files);
        // the profile the RPUs say
        let expected = from.and_then(|p| dv.target.rpu_profile(p));
        // the profile the record names, which follows the output's codec
        let codec = output_codec(source, set.encode);
        let recorded = from.and_then(|p| dv.target.output_profile(p, codec, source));
        let recorded = match codec {
            Some(VideoCodec::Hevc) if record_by_remuxkit => recorded.map(|profile| {
                dovi::written_record_profile(profile.number(), VideoCodec::Hevc, source)
            }),
            _ => recorded,
        };

        if !container.is_bare_stream() {
            let actual = match video.hdr {
                HdrFormat::DolbyVision(p) => changes::profile(p),
                other => other.to_string(),
            };
            match recorded {
                Some(profile) if !is_profile(video.hdr, profile) => {
                    out.push(diverged("Dolby Vision", changes::profile(profile), actual));
                }
                Some(_) => {
                    let layered = dv
                        .target
                        .enhancement(start.and_then(|r| r.enhancement))
                        .is_some();
                    if let Some(d) = &video.dovi
                        && (!d.rpu_present || d.el_present != layered)
                    {
                        let wanted = if layered { "BL+EL+RPU" } else { "BL+RPU" };
                        out.push(diverged(
                            "Dolby Vision layers",
                            wanted.to_owned(),
                            layers(d),
                        ));
                    }
                }
                None if matches!(video.hdr, HdrFormat::DolbyVision(_)) || video.dovi.is_some() => {
                    out.push(diverged("Dolby Vision", none(), actual));
                }
                None => {}
            }
        }

        out.extend(rpu_check(dv, expected, video.rpu));
        // a baked picture is already mapped
        let baked = (set.encode).is_some_and(|encode| bakes_fel(encode, source, source_container));
        if baked && video.rpu.is_some_and(|rpu| rpu.mapped) {
            out.push(diverged(
                "RPU mapping",
                "identity".to_owned(),
                "mapped".to_owned(),
            ));
        }
    }

    let expected = match &set.hdr10plus {
        Some(Hdr10Plus::Drop) => Some(false),
        Some(Hdr10Plus::File(_) | Hdr10Plus::Measured) => Some(true),
        None if encoded => Some(carries_hdr10plus(source, Some(set), source_container)),
        None => None,
    };
    let found = video.bitstream.as_ref().map(|b| b.hdr10plus);
    match (expected, found) {
        (Some(false), Some(true)) => out.push(diverged("HDR10+", none(), "present".to_owned())),
        (Some(true), Some(false)) => out.push(diverged("HDR10+", "present".to_owned(), none())),
        _ => {}
    }

    // verify checks the av1C of an IVF file's track muxed without an
    // encode, beside its frame rate. An IVF file of its own holds no av1C
    if !source_container.is_ivf() || encoded {
        out.extend(stale_av1c_check(video));
    }

    out
}

/// The disagreements between `video`, the AV1 track of an IVF file muxed
/// into a container without an encode, and `source`, the IVF file's track
/// (`keeps_av1_of_ivf`). mkvmerge numbers the frames of IVF at one rate,
/// which may be the header's alone. The track's frame rate must be the
/// source's. Its av1C must hold no RPU and no HDR10+
pub(crate) fn muxed_ivf_check(source: &VideoTrack, video: &VideoTrack) -> Vec<Divergence> {
    let mut out: Vec<Divergence> = stale_av1c_check(video).into_iter().collect();
    if let (Some(expected), Some(actual)) = (source.frame_rate, video.frame_rate)
        && let (Some(expected_fps), Some(actual_fps)) = (expected.to_f64(), actual.to_f64())
        && (actual_fps - expected_fps).abs() > FRAME_RATE_SLACK
    {
        out.push(diverged(
            "frame rate",
            expected.to_string(),
            actual.to_string(),
        ));
    }

    out
}

/// The disagreement of an AV1 track whose av1C holds an RPU or HDR10+. The
/// frames hold what the job wrote. A copy of the first frame's metadata in
/// the av1C would be stale. An encode's av1C holds none
fn stale_av1c_check(video: &VideoTrack) -> Option<Divergence> {
    let stale = (video.av1_in_band).is_some_and(|b| b.dynamic_metadata_in_av1c);

    stale.then(|| diverged("av1C", none(), "RPU or HDR10+".to_owned()))
}

/// The disagreements between `first`, the first RPU of an RPU file a
/// conversion wrote, and what `intents` asked of `source`
pub(crate) fn check_rpu_file(
    intents: &Intents,
    source: &VideoTrack,
    first: RpuInfo,
    files: &HdrMetadataFiles,
) -> Vec<Divergence> {
    let Some(dv) = intents.video().and_then(|set| set.dolby_vision.as_ref()) else {
        return Vec::new();
    };
    let (_, from) = starting_rpu(dv, source, files);

    rpu_check(dv, from.and_then(|p| dv.target.rpu_profile(p)), Some(first))
}

/// Whether `written` is the profile `expected`. A source without a
/// configuration record names no compatibility id, so its profile 8 is
/// `Other(8)`. The record the job writes names one. There the profile's
/// number alone is compared
fn is_profile(written: HdrFormat, expected: DvProfile) -> bool {
    match (written, expected) {
        (HdrFormat::DolbyVision(written), DvProfile::Other(number)) => written.number() == number,
        _ => written == HdrFormat::DolbyVision(expected),
    }
}

/// The disagreements between `rpu`, the first RPU a conversion wrote, and
/// what `dolby_vision` asked: the `expected` profile, the layer and the
/// edits
fn rpu_check(
    dolby_vision: &DolbyVision,
    expected: Option<DvProfile>,
    rpu: Option<RpuInfo>,
) -> Vec<Divergence> {
    let mut out = Vec::new();
    if dolby_vision.target == DvTarget::Removed {
        if rpu.is_some() {
            out.push(diverged("RPU", none(), "present".to_owned()));
        }

        return out;
    }

    // VideoToolbox wrote RPUs of its own beside the carried ones
    if let Some(rpu) = rpu
        && rpu.rpus_in_access_unit > 1
    {
        let actual = rpu.rpus_in_access_unit.to_string();
        out.push(diverged("RPUs of a frame", "1".to_owned(), actual));
    }

    let number = expected.map(DvProfile::number);
    if let Some(number) = number
        && rpu.map(|r| r.profile) != Some(number)
    {
        let actual = rpu.map_or_else(none, |r| r.profile.to_string());
        out.push(diverged("RPU profile", number.to_string(), actual));
    }
    let layer = rpu.and_then(|r| r.enhancement);
    if dolby_vision.target == DvTarget::Mel && layer != Some(Enhancement::Mel) {
        let actual = layer.map_or_else(none, |l| changes::enhancement(l).to_owned());
        out.push(diverged("enhancement layer", "MEL".to_owned(), actual));
    }
    if let Some(area) = dolby_vision.active_area
        && rpu.and_then(|r| r.active_area) != Some(area.offsets())
    {
        let actual = rpu
            .and_then(|r| r.active_area)
            .map_or_else(none, changes::area);
        out.push(diverged(
            "active area",
            changes::area(area.offsets()),
            actual,
        ));
    }
    if let Some(l6) = dolby_vision.level6
        && rpu.and_then(|r| r.level6) != Some(l6)
    {
        let actual = rpu
            .and_then(|r| r.level6)
            .map_or_else(none, |l| changes::level6(&l));
        out.push(diverged("L6", changes::level6(&l6), actual));
    }
    if dolby_vision.cm_version.is_some() && rpu.map(|r| r.dm_version) != Some(1) {
        let actual = rpu.map_or_else(none, |r| changes::cm(r.dm_version));
        out.push(diverged("CM version", changes::cm(1), actual));
    }

    out
}

/// A container-level disagreement
fn diverged(field: &str, expected: String, actual: String) -> Divergence {
    Divergence {
        track: None,
        field: field.to_owned(),
        expected,
        actual,
    }
}

fn none() -> String {
    "(none)".to_owned()
}

/// `BL+EL+RPU`: the layers the configuration record says are there
fn layers(d: &DoviInfo) -> String {
    let present = [
        ("BL", d.bl_present),
        ("EL", d.el_present),
        ("RPU", d.rpu_present),
    ];

    present
        .iter()
        .filter(|(_, present)| *present)
        .map(|(layer, _)| *layer)
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::slice::from_ref;

    use super::*;
    use crate::backends::mkvmerge;
    use crate::probe::{Av1InBand, BitstreamInfo, HdrMetadataFile, TrackHeader};
    use crate::spec::{ActiveArea, AudioCodec, AudioEncode, AudioIntents, Extraction, TrackSync};
    use crate::testing::{
        as_av1_track, audio, dolby_vision_7, hdr10, info, matroska_info, plan_context, video,
        wide_pq_dolby_vision,
    };

    fn dolby_vision(track: TrackRef, dolby_vision: Option<DolbyVision>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision,
                hdr10plus: None,
                encode: None,
            }),
        }
    }

    fn to81() -> Option<DolbyVision> {
        Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        })
    }

    #[test]
    fn every_video_transform_that_asks_for_something_is_a_chain_of_one_pass() {
        let probe = info(vec![audio(0), video(1), video(2)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::track(TrackRef::input(2), "second.hevc"));
        spec.transforms = vec![
            dolby_vision(TrackRef::input(1), to81()),
            dolby_vision(TrackRef::input(2), to81()),
            // nothing asked, an audio track, no track at all: none is a
            // chain, and validate reports the last two
            dolby_vision(TrackRef::input(1), None),
            dolby_vision(TrackRef::input(0), to81()),
            dolby_vision(TrackRef::input(9), to81()),
        ];

        let found = chains(&spec, &plan_context(&probe));
        let summary: Vec<(u64, usize, Option<&str>)> = found
            .iter()
            .map(|c| {
                (
                    c.track.id,
                    c.passes.len(),
                    c.extraction.as_deref().and_then(|p| p.to_str()),
                )
            })
            .collect();
        assert_eq!(summary, [(1, 1, None), (2, 1, Some("second.hevc"))]);

        // an HDR10+ drop alone is a pass too
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Video(VideoIntents {
                dolby_vision: None,
                hdr10plus: Some(Hdr10Plus::Drop),
                encode: None,
            }),
        }];
        let probe = info(vec![audio(0), video(1)]);
        assert_eq!(chains(&spec, &plan_context(&probe)).len(), 1);
    }

    fn render(args: Vec<OsString>) -> String {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn lowering_moves_the_track_to_an_extra_that_declares_what_the_source_did() {
        let mut probe = info(vec![video(0), audio(1)]);
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.common.language = Some("eng".to_owned());
        v.common.language_ietf = Some("en".to_owned());
        v.common.title = Some("Main".to_owned());
        v.common.default = true;
        v.header = Some(TrackHeader {
            default_duration: Some(41_708_333),
            color_primaries: Some(9),
            color_transfer_characteristics: Some(16),
            color_matrix_coefficients: Some(9),
            color_range: Some(1),
            chroma_siting: Some((1, 1)),
            max_content_light: Some(1114),
            max_frame_light: Some(109),
            min_luminance: Some(0.005),
            max_luminance: Some(4000.0),
            chromaticity_coordinates: Some([(0.68, 0.32), (0.265, 0.69), (0.15, 0.06)]),
            white_color_coordinates: Some((0.3127, 0.329)),
        });
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let converted = [Converted {
            track: TrackRef::input(0),
            stream: PathBuf::from("out.mkv.remuxkit-tmp.0.hevc"),
            format: StreamFormat::Raw,
            timestamps: None,
        }];

        let Lowered {
            spec: lowered,
            probes,
            scratch_matroska,
            ..
        } = lower(&spec, from_ref(&probe), &converted, &[], &[]);
        assert!(scratch_matroska.is_empty());
        assert_eq!(
            lowered.extras,
            [PathBuf::from("out.mkv.remuxkit-tmp.0.hevc")]
        );
        let moved = &lowered.tracks[0];
        assert_eq!((moved.source, moved.id, moved.uid), (1, 0, None));
        assert_eq!(moved.language.as_deref(), Some("en"));
        assert_eq!(moved.name, Edit::Set("Main".to_owned()));
        assert_eq!((moved.default, moved.forced), (Some(true), Some(false)));
        assert!(probes[1].container.is_hevc_stream());
        insta::assert_snapshot!(
            "lowered-with-header",
            render(mkvmerge::args(&lowered, &probes, &[], &[], &[], &[]))
        );

        // a source without a header has nothing to declare
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.header = None;
        let lowered = lower(&spec, from_ref(&probe), &converted, &[], &[]);
        insta::assert_snapshot!(
            "lowered-without-header",
            render(mkvmerge::args(
                &lowered.spec,
                &lowered.probes,
                &[],
                &[],
                &[],
                &[]
            ))
        );
    }

    #[test]
    fn lowering_leaves_the_edits_the_spec_already_has() {
        let probe = info(vec![video(0)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.tracks[0].forced = Some(true);
        spec.tracks[0].language = Some("de".to_owned());
        spec.tracks[0].name = Edit::Clear;
        let converted = [Converted {
            track: TrackRef::input(0),
            stream: PathBuf::from("video.hevc"),
            format: StreamFormat::Raw,
            timestamps: None,
        }];

        let lowered = lower(&spec, from_ref(&probe), &converted, &[], &[]).spec;
        let moved = &lowered.tracks[0];
        assert_eq!(moved.forced, Some(true));
        assert_eq!(moved.language.as_deref(), Some("de"));
        assert_eq!(moved.name, Edit::Clear);
        // only what was left alone comes from the source
        assert_eq!(moved.default, Some(false));
    }

    #[test]
    fn lowering_leaves_the_flags_of_a_bare_streams_track_to_mkvmerge() {
        // ffprobe gives a bare stream's track no flag, and mkvmerge gives it
        // the default flag, as in a plain remux
        let mut probe = info(vec![video(0)]);
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let converted = [Converted {
            track: TrackRef::input(0),
            stream: PathBuf::from("video.hevc"),
            format: StreamFormat::Raw,
            timestamps: None,
        }];
        for format in ["hevc", "ivf"] {
            probe.container.format = Some(format.to_owned());
            let lowered = lower(&spec, from_ref(&probe), &converted, &[], &[]).spec;
            let moved = &lowered.tracks[0];
            let flags = TrackFlag::ALL.map(|flag| moved.flag(flag));
            assert_eq!(flags, [None; 7], "{format}");
        }
    }

    #[test]
    fn lowering_resolves_a_derived_track_from_its_baseline() {
        let mut probe = info(vec![video(0), audio(1)]);
        let Track::Audio(a) = &mut probe.tracks[1] else {
            unreachable!()
        };
        a.common.codec = "truehd".to_owned();
        a.common.uid = Some(101);
        a.common.language = Some("eng".to_owned());
        a.common.title = Some("Main".to_owned());
        a.common.default = true;
        a.common.commentary = true;
        a.channels = Some(8);
        let ac3 = AudioEncode {
            codec: AudioCodec::Ac3,
            bitrate_kbps: Some(640),
            downmix: None,
        };
        let derived = TrackRef::input(1).nth_derived(1);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.keep_derived(derived, from_ref(&probe)).unwrap();
        spec.transforms = vec![TrackTransform {
            track: derived,
            intents: Intents::Audio(AudioIntents {
                encode: Some(ac3),
                sync: None,
            }),
        }];
        let scratch = encode::Scratch {
            path: "out.mkv.remuxkit-tmp.0.mka".into(),
            offset_micros: 0,
            tracks: vec![(derived, Encode::Audio(ac3))],
        };

        let lowered = lower(&spec, from_ref(&probe), &[], from_ref(&scratch), &[]).spec;
        let places: Vec<TrackRef> = lowered.tracks.iter().map(|t| t.track_ref()).collect();
        assert_eq!(
            places,
            [TrackRef::input(0), TrackRef::input(1), TrackRef::new(1, 0)]
        );
        assert_eq!(lowered.tracks[1].uid, Some(101), "the source track stays");
        assert!(lowered.transforms.is_empty());

        // the language and the flags of the source track, without its
        // default flag and its name
        let made = &lowered.tracks[2];
        assert_eq!(made.language.as_deref(), Some("eng"));
        assert_eq!(made.commentary, Some(true));
        assert_eq!(made.default, Some(false));
        assert_eq!(made.name, Edit::Keep);
    }

    #[test]
    fn lowering_moves_the_encoded_tracks_of_a_source_into_its_scratch() {
        let mut probe = info(vec![video(0), audio(1), audio(2)]);
        for (id, codec, channels) in [(1, "truehd", 8), (2, "eac3", 6)] {
            let Track::Audio(a) = &mut probe.tracks[id] else {
                unreachable!()
            };
            a.common.codec = codec.to_owned();
            a.common.uid = Some(100 + id as u64);
            a.common.language = Some("eng".to_owned());
            a.common.title = Some("Main".to_owned());
            a.common.default = id == 1;
            a.channels = Some(channels);
        }
        let encode = |codec, bitrate_kbps| AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        };
        let (ac3, flac) = (
            encode(AudioCodec::Ac3, Some(640)),
            encode(AudioCodec::Flac, None),
        );
        let sync = TrackSync {
            shift_ms: -80,
            stretch: None,
        };
        let encoding = |id, encode, sync| TrackTransform {
            track: TrackRef::input(id),
            intents: Intents::Audio(AudioIntents {
                encode: Some(encode),
                sync,
            }),
        };

        // the E-AC-3 ahead of the TrueHD, as the scratch has them
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[0, 2, 1].map(TrackRef::input)).unwrap();
        spec.tracks[2].name = Edit::Clear;
        spec.transforms = vec![encoding(1, ac3, Some(sync)), encoding(2, flac, None)];
        let scratch = encode::Scratch {
            path: "out.mkv.remuxkit-tmp.0.mka".into(),
            offset_micros: 0,
            tracks: vec![
                (TrackRef::input(2), Encode::Audio(flac)),
                (TrackRef::input(1), Encode::Audio(ac3)),
            ],
        };

        let Lowered {
            spec: lowered,
            probes,
            scratch_matroska,
            ..
        } = lower(&spec, from_ref(&probe), &[], from_ref(&scratch), &[]);
        assert_eq!(lowered.extras, from_ref(&scratch.path));
        assert_eq!(scratch_matroska, [1]);
        let places: Vec<TrackRef> = lowered.tracks.iter().map(|t| t.track_ref()).collect();
        let scratch_track = |id| TrackRef::new(1, id);
        assert_eq!(
            places,
            [TrackRef::input(0), scratch_track(0), scratch_track(1)]
        );

        // ffmpeg writes no language, name or flag, so each comes from the
        // source track or the spec
        let (eac3, truehd) = (&lowered.tracks[1], &lowered.tracks[2]);
        assert_eq!((eac3.uid, truehd.uid), (None, None));
        assert_eq!(eac3.language.as_deref(), Some("eng"));
        assert_eq!(eac3.name, Edit::Set("Main".to_owned()));
        assert_eq!((eac3.default, truehd.default), (Some(false), Some(true)));
        assert_eq!(truehd.name, Edit::Clear);

        // the sync alone moves with its track, for mkvmerge to apply
        assert_eq!(
            lowered.transforms,
            [TrackTransform {
                track: scratch_track(1),
                intents: Intents::Audio(AudioIntents {
                    encode: None,
                    sync: Some(sync),
                }),
            }]
        );

        // the scratch is probed as what the encodes make
        let made: Vec<_> = probes[1]
            .tracks
            .iter()
            .map(|t| match t {
                Track::Audio(a) => (a.common.index, a.common.codec.as_str(), a.channels),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(made, [(0, "flac", Some(6)), (1, "ac3", Some(6))]);
        assert_eq!(
            probes[1].audio(1).unwrap().common.codec_id.as_deref(),
            Some("A_AC3")
        );
        assert!(probes[1].container.is_matroska());
    }

    /// The lines of `check` on a bare stream whose RPU is `rpu`
    fn checked(dv: DolbyVision, rpu: Option<RpuInfo>) -> Vec<String> {
        let Track::Video(source) = dolby_vision_7(0) else {
            unreachable!()
        };
        let mut written = source.clone();
        written.rpu = rpu;
        written.hdr = HdrFormat::Hdr10;
        let bare = ContainerInfo {
            format: Some("hevc".to_owned()),
            ..ContainerInfo::default()
        };
        let intents = Intents::Video(VideoIntents {
            dolby_vision: Some(dv),
            hdr10plus: None,
            encode: None,
        });
        let matroska = matroska_info(Vec::new()).container;
        let files = HdrMetadataFiles::new();
        check(
            &intents, &source, &matroska, &written, &bare, &files, false, false,
        )
        .iter()
        .map(ToString::to_string)
        .collect()
    }

    #[test]
    fn a_source_without_a_record_is_compared_by_its_profile_number() {
        let written = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
        assert!(is_profile(written, DvProfile::Other(8)));
        assert!(is_profile(written, DvProfile::P8 { compat_id: 1 }));
        assert!(!is_profile(written, DvProfile::P8 { compat_id: 4 }));
        assert!(!is_profile(written, DvProfile::Other(5)));
        assert!(!is_profile(HdrFormat::Hdr10, DvProfile::Other(8)));

        // an AV1 track that lost its record reads 10 without an id
        let unrecorded = HdrFormat::DolbyVision(DvProfile::Other(10));
        assert!(!is_profile(unrecorded, DvProfile::P10 { compat_id: 1 }));
        let recorded = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        assert!(is_profile(recorded, DvProfile::Other(10)));
    }

    #[test]
    fn a_converted_av1_track_is_checked_for_its_record_its_rpus_and_its_av1c() {
        // a P10.1 track, whose RPUs say 8.1, kept with an L5 edit
        let p10 = DvProfile::P10 { compat_id: 1 };
        let Track::Video(mut source) = wide_pq_dolby_vision(0, p10, 8, None) else {
            unreachable!()
        };
        as_av1_track(&mut source);
        let mut written = source.clone();
        (written.rpu.as_mut().unwrap()).active_area = Some([0, 0, 8, 8]);
        written.av1_in_band = Some(Av1InBand {
            chroma_sample_position: 0,
            hdr10: Hdr10Info::default(),
            dynamic_metadata_in_av1c: false,
        });
        let offsets = ActiveArea::Offsets {
            left: 0,
            right: 0,
            top: 8,
            bottom: 8,
        };
        let intents = Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                active_area: Some(offsets),
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        });
        let matroska = matroska_info(Vec::new()).container;
        let files = HdrMetadataFiles::new();
        let fields_from = |source: &VideoTrack, written: &VideoTrack| -> Vec<String> {
            let found = check(
                &intents, source, &matroska, written, &matroska, &files, false, false,
            );
            found
                .into_iter()
                .map(|divergence| divergence.field)
                .collect()
        };
        let fields = |written: &VideoTrack| fields_from(&source, written);
        assert_eq!(fields(&written), Vec::<String>::new());
        // a source without a record gets one of 10.1 over the same RPUs
        let mut unrecorded = source.clone();
        unrecorded.hdr = HdrFormat::DolbyVision(DvProfile::Other(10));
        assert_eq!(fields_from(&unrecorded, &written), Vec::<String>::new());

        // the av1C still holds the first frame's metadata
        let mut stale = written.clone();
        (stale.av1_in_band.as_mut().unwrap()).dynamic_metadata_in_av1c = true;
        assert_eq!(fields(&stale), ["av1C"]);
        // the record names another profile, and the RPUs say another
        let mut other = written;
        other.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 2 });
        (other.rpu.as_mut().unwrap()).profile = 5;
        assert_eq!(fields(&other), ["Dolby Vision", "RPU profile"]);
    }

    #[test]
    fn each_target_and_edit_is_checked_against_the_rpu_written() {
        let Track::Video(source) = dolby_vision_7(0) else {
            unreachable!()
        };
        let fel = source.rpu.unwrap();
        let mel = RpuInfo {
            enhancement: Some(Enhancement::Mel),
            ..fel
        };
        let p81 = RpuInfo {
            profile: 8,
            enhancement: None,
            mapped: false,
            ..fel
        };
        let target = |target| DolbyVision {
            target,
            ..DolbyVision::default()
        };

        assert_eq!(
            checked(target(DvTarget::Mel), Some(mel)),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Mel), Some(fel)),
            ["enhancement layer: expected MEL, got FEL"]
        );
        assert_eq!(
            checked(target(DvTarget::Profile81), Some(p81)),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Profile81), Some(fel)),
            ["RPU profile: expected 8, got 7"]
        );
        assert_eq!(
            checked(target(DvTarget::Keep), Some(fel)),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Removed), None),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(target(DvTarget::Removed), Some(p81)),
            ["RPU: expected (none), got present"]
        );

        let edited = DolbyVision {
            active_area: Some(ActiveArea::Crop),
            level6: Some(Level6 {
                max_display_mastering_luminance: 1000,
                min_display_mastering_luminance: 1,
                max_content_light_level: 900,
                max_frame_average_light_level: 300,
            }),
            cm_version: Some(CmVersion::V29),
            ..DolbyVision::default()
        };
        assert_eq!(
            checked(edited.clone(), Some(fel)),
            [
                "active area: expected 0/0/0/0, got 0/0/280/280",
                "L6: expected 1000/1/900/300, got 4000/50/5183/1180",
                "CM version: expected v2.9, got v4.0",
            ]
        );
        let applied = RpuInfo {
            active_area: Some([0; 4]),
            level6: edited.level6,
            dm_version: 1,
            ..fel
        };
        assert_eq!(checked(edited, Some(applied)), Vec::<String>::new());
    }

    /// remuxkit's copy and its muxer write an HEVC track's record with the
    /// compatibility id of the colour the probe gives the track. A source
    /// whose record says id 2 under a colour of PQ comes out with id 1, and
    /// verify expects 1 of it. Where mkvmerge writes the record, verify
    /// expects the id the source's record gives
    #[test]
    fn a_record_remuxkit_writes_is_expected_with_the_id_of_the_tracks_colour() {
        // BT.2020 and PQ
        let p82 = DvProfile::P8 { compat_id: 2 };
        let Track::Video(mut source) = wide_pq_dolby_vision(0, p82, 8, None) else {
            unreachable!()
        };
        let record = |compat_id| DoviInfo {
            profile: 8,
            level: 6,
            rpu_present: true,
            el_present: false,
            bl_present: true,
            compat_id,
        };
        source.dovi = Some(record(2));
        let written_with = |compat_id| {
            let mut written = (*source).clone();
            written.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id });
            written.dovi = Some(record(compat_id));
            written
        };
        let intents = Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision::default()),
            ..VideoIntents::default()
        });
        let matroska = matroska_info(Vec::new()).container;
        let files = HdrMetadataFiles::new();
        let lines = |written: &VideoTrack, by_remuxkit: bool| -> Vec<String> {
            let found = check(
                &intents,
                &source,
                &matroska,
                written,
                &matroska,
                &files,
                false,
                by_remuxkit,
            );
            found.iter().map(ToString::to_string).collect()
        };

        assert_eq!(lines(&written_with(1), true), Vec::<String>::new());
        assert_eq!(
            lines(&written_with(2), true),
            ["Dolby Vision: expected P8.1, got P8.2"]
        );
        assert_eq!(lines(&written_with(2), false), Vec::<String>::new());
        assert_eq!(
            lines(&written_with(1), false),
            ["Dolby Vision: expected P8.2, got P8.1"]
        );
    }

    /// An AV1 track's record names profile 10 with the compatibility id of
    /// its RPUs and its colour, whichever muxer writes it: 0 over RPUs of
    /// profile 5, under a colour of PQ. Verify expects that of a track whose
    /// record remuxkit writes too
    #[test]
    fn an_av1_tracks_record_is_expected_with_the_id_of_its_rpus_whoever_writes_it() {
        let p10 = DvProfile::P10 { compat_id: 0 };
        let Track::Video(mut source) = wide_pq_dolby_vision(0, p10, 5, None) else {
            unreachable!()
        };
        as_av1_track(&mut source);
        let intents = Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision::default()),
            ..VideoIntents::default()
        });
        let matroska = matroska_info(Vec::new()).container;
        let files = HdrMetadataFiles::new();

        for by_remuxkit in [true, false] {
            let found = check(
                &intents,
                &source,
                &matroska,
                &source,
                &matroska,
                &files,
                false,
                by_remuxkit,
            );
            let lines: Vec<String> = found.iter().map(ToString::to_string).collect();
            assert_eq!(lines, Vec::<String>::new(), "by remuxkit: {by_remuxkit}");
        }
    }

    #[test]
    fn a_file_or_a_generated_rpu_is_checked_against_the_profile_it_brings() {
        let Track::Video(source) = hdr10(0) else {
            unreachable!()
        };
        let first = RpuInfo {
            profile: 8,
            enhancement: None,
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: false,
            el_units: false,
            rpus_in_access_unit: 1,
        };
        let mut files = HdrMetadataFiles::new();
        files.insert(
            PathBuf::from("other.rpu.bin"),
            Ok(HdrMetadataFile::Rpu { count: 10, first }),
        );
        let matroska = matroska_info(Vec::new()).container;
        let lines = |set: VideoIntents, video: &VideoTrack| -> Vec<String> {
            let intents = Intents::Video(set);
            let found = check(
                &intents, &source, &matroska, video, &matroska, &files, false, false,
            );
            found.iter().map(ToString::to_string).collect()
        };
        let from = |source: RpuSource| VideoIntents {
            dolby_vision: Some(DolbyVision {
                source,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: None,
        };
        let file = from(RpuSource::File("other.rpu.bin".into()));
        let generated = from(RpuSource::Hdr10Plus {
            peak: PeakSource::Histogram,
            file: None,
        });

        // the HDR10 track comes out 8.1 either way
        let mut written = (*source).clone();
        written.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
        written.dovi = Some(DoviInfo {
            profile: 8,
            level: 6,
            rpu_present: true,
            el_present: false,
            bl_present: true,
            compat_id: 1,
        });
        written.rpu = Some(first);
        assert_eq!(lines(file.clone(), &written), Vec::<String>::new());
        assert_eq!(lines(generated, &written), Vec::<String>::new());
        assert_eq!(
            lines(file, &source),
            [
                "Dolby Vision: expected P8.1, got HDR10",
                "RPU profile: expected 8, got (none)"
            ]
        );

        // HDR10+ from a file must be there, a dropped one gone
        let hdr10plus = |hdr10plus| VideoIntents {
            dolby_vision: None,
            hdr10plus: Some(hdr10plus),
            encode: None,
        };
        let carrying = |carries: bool| VideoTrack {
            bitstream: Some(BitstreamInfo {
                hdr10plus: carries,
                ..BitstreamInfo::default()
            }),
            ..(*source).clone()
        };
        let picked = || hdr10plus(Hdr10Plus::File("other.json".into()));
        assert_eq!(lines(picked(), &carrying(true)), Vec::<String>::new());
        assert_eq!(
            lines(picked(), &carrying(false)),
            ["HDR10+: expected present, got (none)"]
        );
        assert_eq!(
            lines(hdr10plus(Hdr10Plus::Drop), &carrying(true)),
            ["HDR10+: expected (none), got present"]
        );
        assert_eq!(lines(picked(), &source), Vec::<String>::new(), "not probed");
    }
}
