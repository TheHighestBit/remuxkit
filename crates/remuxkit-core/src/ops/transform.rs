use std::path::{Path, PathBuf};

use muxkit::{BlockAdditionMapping, MappingEdits};

use super::bake::{Baked, MUXED_TRACK_NUMBER, StreamTarget, written_level6};
use super::graph::{Graph, Node};
use super::output_move::{
    bake_move_nanos, file_start_micros, kept_tracks_move_nanos, move_from_0_nanos,
};
use super::source_of_encode::level6_static_values;
use super::video_encode_check::FRAME_RATE_SLACK;
use super::{Step, bare_hevc, patch_gpu_stream};
use crate::backends::ffmpeg;
use crate::changes;
use crate::dovi::{
    self, Carry, Conversion, Generate, GpuStreamPass, Mp4SourceClock, PictureChange,
    ShotPeakSource, StreamFormat,
};
use crate::gpu_stream::{GpuStreamPatch, gpu_stream_patch};
use crate::hdr10plus_measure::{ChromaSiting, MeasuredFiles, MeasuredPicture, Measurement};
use crate::job::Divergence;
use crate::plan::PlanContext;
use crate::probe::{
    ContainerInfo, DoviInfo, DvProfile, Enhancement, HdrFormat, Level6, MediaInfo, RpuInfo,
    TrackCommon, VideoTrack,
};
use crate::spec::{
    CmVersion, DolbyVision, DvTarget, Edit, ExtractRef, Hdr10Plus, HdrMetadataFiles, Intents,
    PeakSource, PictureCrop, RemuxSpec, RpuSource, TrackFlag, TrackRef, TrackSelection, VideoCodec,
    VideoEncode, VideoIntents, bakes_fel, carries_hdr10plus, carries_rpu_or_hdr10plus,
    drops_own_rpus_for_webm, encode_carries_own_hdr10plus, has_hdr10plus, implied_dolby_vision,
    output_codec, starting_rpu,
};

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
    /// The nanoseconds the job's move adds to the times of an MP4 track's
    /// blocks, the output's move of the file's kept tracks
    /// (`kept_tracks_move_nanos`). A pass that reads the MP4 writes its
    /// stream at those times, where the output puts its copy of the track.
    /// 0 for a track of another file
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
        // mkvmerge's mux of an IVF file makes a record of the first unit's
        // RPU, and misreads an RPU of 512 bytes. The pass writes the record
        // of the RPUs it keeps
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

    /// How the stream the pass writes is stored: an AV1 stream in IVF, and
    /// an HEVC stream bare
    fn written_format(&self) -> StreamFormat {
        match self {
            Pass::Dovi {
                codec: VideoCodec::Av1,
                ..
            }
            | Pass::Carry {
                codec: VideoCodec::Av1,
                ..
            }
            | Pass::PatchGpuStream {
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
    /// caller sets those fields for a stream it writes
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
            frame_rate: *frame_rate,
            encoded: None,
            file_start: 0,
            output: None,
            output_format: StreamFormat::Matroska,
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
    /// writes its frames into the Matroska output of the mux or the copy.
    /// It writes no metadata file, and is not marked as injecting. The
    /// caller sets those fields for a stream it writes. `name` is how a
    /// message names the track. `made_before` holds the metadata files that
    /// the steps before the passes write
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
/// extracts HDR metadata from. `context` holds the probe of each source,
/// and what the metadata files hold
pub(crate) fn chains(spec: &RemuxSpec, context: &PlanContext) -> Vec<Chain> {
    let transformed = spec.transforms.iter().map(|t| t.track);
    let extracted = spec.extracts.iter().filter_map(|e| match e.subject() {
        ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => Some(track),
        ExtractRef::Track(_) | ExtractRef::Attachment(_) => None,
    });
    let mut tracks: Vec<TrackRef> = Vec::new();
    for track in transformed.chain(extracted) {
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
/// Verify checks each such track's frame rate and av1C
/// (`muxed_ivf_check`)
pub(crate) fn keeps_av1_of_ivf(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let av1 =
        (probe.video(track.id)).is_some_and(|video| VideoCodec::of(video) == Some(VideoCodec::Av1));
    let encoded = (spec.transform(track)).is_some_and(|intents| intents.video_encode().is_some());

    av1 && !encoded && probe.container.is_ivf() && !track.is_derived() && spec.new_file_keeps(track)
}

/// The chain of `track`. A track whose metadata is extracted but whose
/// stream stays as it is gets a pass that only reads. A track whose
/// measured HDR10+ alone is extracted gets no pass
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
        true => kept_tracks_move_nanos(spec, probe, track.source),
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
    let extraction = if passes.is_empty() && bake.is_none() {
        if rpu_out.is_none() && hdr10plus_out.is_none() {
            return None;
        }

        // a pass without an intent only reads the metadata, and the
        // extraction step writes the track's own file
        passes.push(Pass::dovi(None, None, video, container, &context.files));
        None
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
        moved_nanos,
    })
}

/// The clock the carry reads `video` at, a track of a file in `container`,
/// whose blocks the job moves by `moved_nanos`. `None` for a file that is
/// no MP4.
///
/// The carry writes the frames at the job's move, where the output puts its
/// copy of the track. A track the output keeps is at 0 or later there.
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

impl Chain {
    /// Whether a bake or a pass rewrites the stream. A chain that only
    /// reads leaves the track as its source has it
    pub(crate) fn changes_stream(&self) -> bool {
        self.bake.is_some() || self.passes.iter().any(Pass::changes_stream)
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

    /// Adds the chain's steps to `graph`, for a track that the output does
    /// not keep. The first pass reads the track out of `source`, whose
    /// `format` numbers the track `number`. The last pass writes the
    /// track's own extraction, and no stream where the job does not extract
    /// the track. It also writes the metadata extractions.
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
        encoded: Option<ScratchEncode<'_>>,
    ) {
        let mut made_before = self.made_before(graph, source, format, number);
        let mut muxed_bake = None;
        match &self.bake {
            Some(bake) if self.passes.is_empty() => {
                let Some(extraction) = self.extraction.clone() else {
                    return;
                };

                let target = StreamTarget {
                    path: extraction,
                    is_extraction: true,
                };
                bake.add(graph, source, number, self.name(), target);
                return;
            }
            Some(bake) => {
                let target = StreamTarget {
                    path: graph.scratch_path(bake.stream_format().extension()),
                    is_extraction: false,
                };
                let baked = bake.add(graph, source, number, self.name(), target);
                muxed_bake = Some(baked.muxed(graph, self.track.to_string()));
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
        for (i, pass) in self.passes.iter().enumerate() {
            let last = i + 1 == self.passes.len();
            let written_format = pass.written_format();
            let output = match last {
                true => self.extraction.clone(),
                false => Some(graph.scratch_path(written_format.extension())),
            };
            let (rpu_out, hdr10plus_out) = match last {
                true => (self.rpu_out.clone(), self.hdr10plus_out.clone()),
                false => (None, None),
            };
            let node = match pass {
                Pass::Dovi { .. } => {
                    let moved_nanos = match format {
                        StreamFormat::Mp4 => self.moved_nanos,
                        StreamFormat::Raw | StreamFormat::Matroska | StreamFormat::Ivf => 0,
                    };
                    let (name, written) = (self.name(), output.clone());
                    converting(Conversion {
                        moved_nanos,
                        output_format: written_format,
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
                    carrying(Carry {
                        encoded: encoded.map(|e| (e.path.to_owned(), e.number)),
                        file_start: encoded.map_or(0, |e| e.file_start),
                        output: output.clone(),
                        output_format: written_format,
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
                    frame_rate,
                } => {
                    let (Some(encoded), Some(written)) = (encoded, &output) else {
                        break;
                    };
                    patch_gpu_stream::patching(GpuStreamPass {
                        encoded: (encoded.path.to_owned(), encoded.number),
                        name: self.name(),
                        output: written.clone(),
                        codec: *codec,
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

            (input, format, number) = (written, written_format, None);
        }
    }

    /// What the writer of the output makes of the track numbered `number` in
    /// `source`, a file stored as `format`: the Matroska copy, or the mux
    /// that feeds the track to its encode. It converts the frames of a
    /// track that is not encoded, and carries the metadata of an encoded
    /// one. It writes the static HDR10 values into an encode that carries
    /// nothing dynamic. The steps that measure the track's HDR10+ and that
    /// generate its RPUs are added to `graph`. They read `source` as
    /// `format` says
    pub(crate) fn rewritten(
        &self,
        graph: &mut Graph,
        source: &Path,
        format: StreamFormat,
        number: u64,
    ) -> Rewritten {
        let pass = (self.passes.first()).expect("a chain with no pass keeps no track");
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

/// The node of `conversion`: it reads its input and the metadata files it
/// takes. It writes its output and the files it makes
fn converting(conversion: Conversion) -> Node {
    let reads = [
        Some(&conversion.input),
        conversion.rpu_in.as_ref(),
        conversion.hdr10plus_in.as_ref(),
    ];
    let generated = conversion.generate.as_ref().map(|g| &g.path);
    let writes = [
        conversion.output.as_ref(),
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

/// Replaces each `Keep` edit of `selection` with the value of `kept`.
/// `container` is the file the track is in. A bare stream has no flags, so
/// the flags of its track stay `Keep`. The muxer gives the track the flags
/// it gives a bare stream's track in a plain remux
/// (`mux::default_unless_set`)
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
/// (`keeps_av1_of_ivf`). The track's frame rate must be the source's. Its
/// av1C must hold no RPU and no HDR10+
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
    use super::*;
    use crate::probe::{Av1InBand, BitstreamInfo, Hdr10Info, HdrMetadataFile, Track};
    use crate::spec::{ActiveArea, Extraction, TrackTransform};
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
    /// verify expects 1 of it. Where remuxkit does not write the record,
    /// verify expects the id the source's record gives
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
