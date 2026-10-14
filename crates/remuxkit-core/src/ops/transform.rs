use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::bake::{Baked, MUXED_TRACK_NUMBER, plans_fel_bake, source_of_encode, written_level6};
use super::graph::{Graph, Node};
use super::{Step, encode, patch_gpu_stream};
use crate::backends::ffmpeg;
use crate::changes;
use crate::dovi::{
    self, Carry, Conversion, Generate, GpuStreamPass, PictureChange, ShotPeakSource, StreamFormat,
};
use crate::gpu_stream::{GpuStreamPatch, gpu_stream_patch};
use crate::hdr10plus_measure::{ChromaSiting, MeasuredFiles, MeasuredPicture, Measurement};
use crate::job::Divergence;
use crate::probe::{
    ContainerInfo, DoviInfo, DvProfile, Enhancement, HdrFormat, Level6, MediaInfo, RpuInfo, Track,
    TrackCommon, VideoTrack,
};
use crate::spec::{
    CmVersion, DolbyVision, DvTarget, Edit, Encode, ExtractRef, Hdr10Plus, HdrMetadataFiles,
    Intents, PeakSource, PictureCrop, RemuxSpec, RpuSource, TrackFlag, TrackRef, TrackSelection,
    TrackTransform, VideoEncode, VideoIntents, carries_hdr10plus, carries_rpu, has_hdr10plus,
    kept_values, starting_rpu,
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
    /// ffmpeg's filters on the decoded picture. An encoded track gets the
    /// encode's crop and scale
    pub(crate) filters: Vec<String>,
    /// The track's width and height. `None` when the container crops the
    /// track
    pub(crate) size: Option<(usize, usize)>,
    pub(crate) picture: MeasuredPicture,
}

impl Hdr10PlusMeasure {
    /// What measuring the picture of `video` needs. `encode` is the track's
    /// encode. Its crop and scale make the picture the output shows
    fn of(video: &VideoTrack, encode: Option<VideoEncode>) -> Hdr10PlusMeasure {
        let size = (video.width as usize, video.height as usize);

        Hdr10PlusMeasure {
            filters: ffmpeg::measure_filters(encode, video),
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

/// What the Matroska copy makes of a kept track's chain
pub(crate) enum Rewritten {
    /// The copy converts the track's frames as it copies them
    Conversion(Conversion),
    /// The copy carries the track's metadata across the track's encode
    Carry(Carry),
    /// The copy writes a patch into the frames of the track's GPU encode.
    /// The encode carries nothing dynamic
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
    /// The in-process pass over the RPUs and the HDR10+ SEI messages
    Dovi {
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
    },
    /// The pass that writes into the encoded frames the RPUs and the
    /// HDR10+ metadata the output carries. The encode itself is not a
    /// pass: the source's encode run or the copy makes it
    Carry {
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
        /// What the encode does to the picture
        picture: PictureChange,
        /// The nanoseconds one frame of the source track lasts
        frame_duration: Option<u64>,
        /// What is written into a GPU encode's frames beside the metadata
        gpu_stream_patch: Option<GpuStreamPatch>,
    },
    /// The pass that writes its patch into the frames of a GPU encode that
    /// carries nothing dynamic. It reads the encode alone
    PatchGpuStream {
        patch: GpuStreamPatch,
        /// The nanoseconds one frame of the source track lasts
        frame_duration: Option<u64>,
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
    /// When the source file starts, in nanoseconds
    pub(crate) file_start: u64,
}

impl Pass {
    /// The carry of `video` across `encode`, with the Dolby Vision and
    /// HDR10+ intents of `set`. `gpu_stream_patch` is written into a GPU
    /// encode's frames beside the carried metadata
    fn carry(
        set: &VideoIntents,
        encode: VideoEncode,
        video: &VideoTrack,
        gpu_stream_patch: Option<GpuStreamPatch>,
    ) -> Pass {
        // an L5 offset counts from the edge of the coded picture. The
        // container's crop moves it, and so does the encode's
        let container_crop = video.cropping.unwrap_or_default();
        let crop = encode.crop.map_or([0; 4], PictureCrop::offsets);
        let [left, right, top, bottom] = crop.map(u32::from);
        let (shown_width, shown_height) = video.shown_size();

        Pass::Carry {
            dolby_vision: set.dolby_vision.clone(),
            hdr10plus: set.hdr10plus.clone(),
            picture: PictureChange {
                cut: [
                    container_crop.left + left,
                    container_crop.right + right,
                    container_crop.top + top,
                    container_crop.bottom + bottom,
                ],
                source: (video.width, video.height),
                encoded: encode.picture_size(shown_width, shown_height),
            },
            frame_duration: dovi::frame_nanos(video),
            gpu_stream_patch,
        }
    }

    /// The pass that writes `patch` alone into the frames of the GPU
    /// encode of `video`
    fn patch_gpu_stream(patch: GpuStreamPatch, video: &VideoTrack) -> Pass {
        Pass::PatchGpuStream {
            patch,
            frame_duration: dovi::frame_nanos(video),
        }
    }

    /// The passes `set` needs of a track that is not encoded, in the
    /// order the stream goes through them
    fn all(set: &VideoIntents) -> Vec<Pass> {
        if set.dolby_vision.is_none() && set.hdr10plus.is_none() {
            return Vec::new();
        }

        vec![Pass::Dovi {
            dolby_vision: set.dolby_vision.clone(),
            hdr10plus: set.hdr10plus.clone(),
        }]
    }

    /// The extension of the stream the pass writes. Every pass writes a
    /// bare HEVC stream
    pub(crate) fn extension(&self) -> &'static str {
        match self {
            Pass::Dovi { .. } | Pass::Carry { .. } | Pass::PatchGpuStream { .. } => "hevc",
        }
    }

    /// Whether the pass rewrites the stream. The pass of a metadata
    /// extraction alone only reads it
    fn changes_stream(&self) -> bool {
        match self {
            Pass::Dovi {
                dolby_vision,
                hdr10plus,
            } => dolby_vision.is_some() || hdr10plus.is_some(),
            Pass::Carry { .. } | Pass::PatchGpuStream { .. } => true,
        }
    }

    /// The carry of the track numbered `track` in `source`. `None` for a
    /// pass that is not a carry.
    ///
    /// `name` is how a message names the track. `made_before` holds the
    /// metadata files that the steps before the passes write. The carry
    /// reads no encode, writes no file and is not marked as injecting. The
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
            picture,
            frame_duration,
            gpu_stream_patch,
        } = self
        else {
            return None;
        };
        let (rpu_in, hdr10plus_in) = self.metadata_files_read(made_before);

        Some(Carry {
            source,
            track,
            name,
            frame_duration: *frame_duration,
            encoded: None,
            file_start: 0,
            output: None,
            timestamps: None,
            dolby_vision: dolby_vision.clone(),
            hdr10plus: hdr10plus.clone(),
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
    /// writes no metadata file, and is not marked as injecting. The caller
    /// sets those fields. `made_before` holds the metadata files that the
    /// steps before the passes write
    fn conversion(
        &self,
        input: PathBuf,
        format: StreamFormat,
        track: Option<u64>,
        output: Option<PathBuf>,
        made_before: &MadeBefore,
    ) -> Conversion {
        let (dolby_vision, hdr10plus) = self.intents();
        let (rpu_in, hdr10plus_in) = self.metadata_files_read(made_before);

        Conversion {
            input,
            format,
            track,
            output,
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
/// extracts HDR metadata from
pub(crate) fn chains(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Chain> {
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
        .filter_map(|track| chain(spec, probes, track))
        .collect()
}

/// The chain of `track`. A track whose metadata is extracted but whose
/// stream stays as it is gets a pass that only reads. A track whose
/// measured HDR10+ alone is extracted gets no pass
fn chain(spec: &RemuxSpec, probes: &[MediaInfo], track: TrackRef) -> Option<Chain> {
    let probe = probes.get(track.source)?;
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
    let encode = set.and_then(|set| set.encode);
    let dolby_vision = set.and_then(|set| set.dolby_vision.as_ref());
    let measures_hdr10plus = set.is_some_and(|set| set.hdr10plus == Some(Hdr10Plus::Measured));
    let injects = set.is_some_and(|set| only_adds_metadata(video, set));
    let generates_from_measurement =
        dolby_vision.is_some_and(|dv| matches!(dv.source, RpuSource::MeasuredHdr10Plus { .. }));
    let measures = measures_hdr10plus || generates_from_measurement;
    // a bake measures the picture it encodes, in its own pass
    let bake = (encode.filter(|&encode| plans_fel_bake(encode, video, container))).map(|encode| {
        let written_level6 = set.and_then(written_level6);
        let measured = measures.then(|| measured_picture(video));
        Baked::new(video, encode, written_level6, measured)
    });
    let hdr10plus_measure =
        (measures && bake.is_none()).then(|| Hdr10PlusMeasure::of(video, encode));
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
        });
    }

    let carried = carries_rpu(video, set, container) || carries_hdr10plus(video, set, container);
    // a bake's stream declares the static values of the composed picture
    let static_values = match &bake {
        Some(bake) => Some(bake.hdr10()),
        None => video.static_values(),
    };
    let gpu_stream_patch = encode.and_then(|encode| gpu_stream_patch(video, encode, static_values));
    let mut passes = match (set, encode) {
        (Some(set), Some(encode)) if carried => {
            vec![Pass::carry(set, encode, video, gpu_stream_patch)]
        }
        // a bake with nothing to carry writes the track's stream itself. A
        // pass writes a GPU bake's patch into it
        (_, Some(_)) if bake.is_some() => (gpu_stream_patch.into_iter())
            .map(|patch| Pass::patch_gpu_stream(patch, video))
            .collect(),
        // nothing dynamic is carried across the encode. A pass of its own
        // writes a GPU encode's patch. Without one, the encode run alone
        // makes the track
        (_, Some(_)) => vec![Pass::patch_gpu_stream(gpu_stream_patch?, video)],
        (set, None) => set.map(Pass::all).unwrap_or_default(),
    };
    let extraction = if passes.is_empty() && bake.is_none() {
        if rpu_out.is_none() && hdr10plus_out.is_none() {
            return None;
        }

        passes.push(Pass::Dovi {
            dolby_vision: None,
            hdr10plus: None,
        });
        // mkvextract writes the track's own extraction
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

/// The bare stream a chain wrote for the remux
pub(crate) struct Converted {
    pub(crate) track: TrackRef,
    pub(crate) stream: PathBuf,
    /// The file of the times of the stream's frames, when the stream is
    /// an encode's. mkvmerge counts the times of a bare stream from 0
    /// without one
    pub(crate) timestamps: Option<PathBuf>,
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

    /// Adds the chain's steps to `graph` and returns the stream the last
    /// pass writes. The first pass reads the track out of `source`, whose
    /// `format` numbers the track `number`. The last pass writes the
    /// track's own extraction, scratch for the remux when the container
    /// keeps the track, and no stream otherwise. It also writes the
    /// metadata extractions.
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
        match &self.bake {
            Some(bake) if self.passes.is_empty() => {
                let stream = self.stream_output(graph, kept, "hevc")?;
                let baked = bake.add(graph, source, number, self.name(), stream);
                return kept.then_some(Converted {
                    track: self.track,
                    stream: baked.stream,
                    timestamps: Some(baked.timestamps),
                });
            }
            Some(bake) => {
                let stream = graph.scratch_path("hevc");
                let baked = bake.add(graph, source, number, self.name(), stream);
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
        let mut converted = None;
        for (i, pass) in self.passes.iter().enumerate() {
            let last = i + 1 == self.passes.len();
            let output = match last {
                true => self.stream_output(graph, kept, pass.extension()),
                false => Some(graph.scratch_path(pass.extension())),
            };
            let (rpu_out, hdr10plus_out) = match last {
                true => (self.rpu_out.clone(), self.hdr10plus_out.clone()),
                false => (None, None),
            };
            let mut timestamps = None;
            let node = match pass {
                Pass::Dovi { .. } => {
                    let written = output.clone();
                    converting(Conversion {
                        rpu_out,
                        hdr10plus_out,
                        injects: self.injects,
                        ..pass.conversion(input, format, number, written, &made_before)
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
                        timestamps: timestamps.clone(),
                        rpu_out,
                        hdr10plus_out,
                        injects: self.injects,
                        baked: self.bake.is_some(),
                        ..carry
                    })
                }
                Pass::PatchGpuStream {
                    patch,
                    frame_duration,
                } => {
                    let (Some(encoded), Some(written)) = (encoded, &output) else {
                        break;
                    };
                    timestamps = kept.then(|| graph.scratch_path("txt"));
                    patch_gpu_stream::patching(GpuStreamPass {
                        encoded: (encoded.path.to_owned(), encoded.number),
                        name: self.name(),
                        output: written.clone(),
                        timestamps: timestamps.clone(),
                        frame_duration: *frame_duration,
                        patch: *patch,
                    })
                }
            };
            graph.add(node);

            // a later pass reads the bare stream the one before wrote. Only
            // the last pass may write none
            let Some(written) = output else {
                break;
            };
            (input, format, number) = (written.clone(), StreamFormat::Raw, None);
            converted = last.then_some(Converted {
                track: self.track,
                stream: written,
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
        if let Pass::PatchGpuStream { patch, .. } = pass {
            return Rewritten::GpuStreamPatch {
                track: number,
                patch: *patch,
            };
        }

        let format = StreamFormat::Matroska;
        let made_before = self.made_before(graph, source, format, Some(number));
        let (rpu_out, hdr10plus_out) = (self.rpu_out.clone(), self.hdr10plus_out.clone());

        match pass.carry_of(self.name(), source.to_owned(), number, &made_before) {
            Some(carry) => Rewritten::Carry(Carry {
                rpu_out,
                hdr10plus_out,
                injects: self.injects,
                ..carry
            }),
            None => Rewritten::Conversion(Conversion {
                rpu_out,
                hdr10plus_out,
                injects: self.injects,
                ..pass.conversion(source.to_owned(), format, Some(number), None, &made_before)
            }),
        }
    }

    /// Where the chain's last step writes the track's stream: the track's
    /// own extraction, scratch for the remux when the container keeps the
    /// track, and nowhere otherwise. A scratch stream gets the extension
    /// `extension`
    fn stream_output(&self, graph: &mut Graph, kept: bool, extension: &str) -> Option<PathBuf> {
        match &self.extraction {
            Some(extraction) => Some(extraction.clone()),
            None if !kept => None,
            None => Some(graph.scratch_path(extension)),
        }
    }

    /// How a message names the chain's track: `video #0`
    fn name(&self) -> String {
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
        graph.add(generated.node(source, format, number, path.clone(), measured));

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
    /// or the JSON in `measured`. With a measurement it also reads the L1
    /// values in `measured`
    fn node(
        &self,
        source: &Path,
        format: StreamFormat,
        track: Option<u64>,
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
                    output: None,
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
/// takes, and writes its output and the files it makes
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
        carry.timestamps.as_ref(),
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
/// not from its source file. Each scratch file is one of the extras
pub(crate) struct Lowered {
    pub(crate) spec: RemuxSpec,
    /// The probe of each file `spec` reads: the input's, then each
    /// extra's
    pub(crate) probes: Vec<MediaInfo>,
    /// The mkvmerge file ids of the scratch files ffmpeg wrote. mkvmerge
    /// drops the track tags of these files
    pub(crate) encoded: Vec<usize>,
    /// The milliseconds mkvmerge adds to the times of every track it reads
    /// from a file, by the file's id
    pub(crate) moved_ms: Vec<(usize, i64)>,
    /// The file mkvmerge reads the times of a bare stream's frames from,
    /// by the stream's file id
    pub(crate) timestamps: Vec<(usize, PathBuf)>,
}

/// Rewrites `spec` for mkvmerge. Each converted track is taken from its
/// own scratch file, where it is track 0. The encoded tracks of a source
/// are taken from that source's scratch file, in the order `scratches`
/// lists them. Every scratch file becomes an extra. A moved track's
/// `Keep` edits become its source track's values, since the scratch file
/// has nothing to keep.
pub(crate) fn lower(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    converted: &[Converted],
    scratches: &[encode::Scratch],
) -> Lowered {
    let mut lowered = spec.clone();
    let mut probes = probes.to_vec();

    let mut timestamps = Vec::new();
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
        if !point_selection_at_scratch(&mut lowered, track, to, &video.common) {
            continue;
        }

        lowered.extras.push(converted.stream.clone());
        if let Some(intents) = spec.transform(track)
            && let Some(encode) = intents.video_encode()
        {
            let container = &probes[track.source].container;
            if let Cow::Owned(baked) = source_of_encode(intents, &video, container) {
                video = baked;
            }

            describe_as_encoded(&mut video, encode);
        }

        if let Some(file) = &converted.timestamps {
            timestamps.push((to.source, file.clone()));
        }

        video.common.index = 0;
        probes.push(MediaInfo {
            container: ContainerInfo {
                format: Some("hevc".to_owned()),
                ..ContainerInfo::default()
            },
            tracks: vec![Track::Video(Box::new(video))],
            attachments: Vec::new(),
        });
    }

    let mut encoded = Vec::new();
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
            point_selection_at_scratch(&mut lowered, *track, to, &kept);

            common.index = id as u32;
            common.codec = encode.probe_name().to_owned();
            common.codec_id = Some(encode.codec_id().to_owned());
            tracks.push(made);
        }

        probes.push(MediaInfo {
            container: ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                ..ContainerInfo::default()
            },
            tracks,
            attachments: Vec::new(),
        });
        encoded.push(source);
    }

    // mkvmerge shifts an MP4's times so that the earliest track it reads
    // from the file starts at 0. An encoded or converted track is read
    // from its scratch file instead. When that track was the MP4's
    // earliest, mkvmerge shifts the MP4's other tracks further than a
    // plain remux would. A sync on those tracks fixes that.
    // The scratch files already hold the times of a plain remux
    let mut moved_ms = Vec::new();
    let sources = spec.extras.len() + 1;
    for (source, probe) in probes.iter().enumerate().take(sources) {
        if !lowered.tracks.iter().any(|t| t.source == source) {
            continue;
        }
        let plain = encode::mkvmerge_shift_secs(spec, probe, source);
        let actual = encode::mkvmerge_shift_secs(&lowered, probe, source);
        let ms = ((plain - actual) * 1000.0).round() as i64;
        if ms != 0 {
            moved_ms.push((source, ms));
        }
    }

    Lowered {
        spec: lowered,
        probes,
        encoded,
        moved_ms,
        timestamps,
    }
}

/// Changes the probe of `video` to describe the track `encode` makes.
/// The encoded track has the encoded size and no container crop. Its
/// DefaultDuration is cleared. mkvmerge would count the track's times
/// from 0 with it
fn describe_as_encoded(video: &mut VideoTrack, encode: VideoEncode) {
    let (shown_width, shown_height) = video.shown_size();
    (video.width, video.height) = encode.picture_size(shown_width, shown_height);
    video.cropping = None;
    if let Some(header) = &mut video.header {
        header.default_duration = None;
    }
}

/// Points the selection of `track` at `scratch_track`, the track of a
/// scratch file that holds its converted or encoded stream. mkvmerge
/// takes each kept track from the file and the track id its selection
/// names, and the source file still holds the old stream. The selection
/// keeps its place in the output's track order.
///
/// The UID is dropped, since the scratch track has a new one. Each `Keep`
/// edit becomes the value of `kept`. Those are the source track's values,
/// or the baseline of a derived track. The scratch file has no language,
/// name or flags to keep.
///
/// Returns `false` when the spec keeps no such track
fn point_selection_at_scratch(
    lowered: &mut RemuxSpec,
    track: TrackRef,
    scratch_track: TrackRef,
    kept: &TrackCommon,
) -> bool {
    let Some(selection) = lowered.track_mut(track) else {
        return false;
    };
    selection.source = scratch_track.source;
    selection.id = scratch_track.id;
    selection.derived = scratch_track.derived;
    selection.uid = None;
    resolve(selection, kept);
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

/// Replaces each `Keep` edit of `selection` with the value of `kept`
pub(crate) fn resolve(selection: &mut TrackSelection, kept: &TrackCommon) {
    for flag in TrackFlag::ALL {
        let edit = selection.flag_mut(flag);
        if edit.is_none() {
            *edit = Some(flag.of(kept));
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
/// in. A bare stream has no configuration record, so there only the RPU
/// speaks. `files` holds what the intents' metadata files hold.
///
/// An encoded track without a Dolby Vision intent must keep its RPUs
/// when `carries_rpu` says the encode carries them. Otherwise it must
/// hold none. An encoded track without an HDR10+ intent must hold HDR10+
/// metadata when `carries_hdr10plus` says the encode carries it.
/// Otherwise it must hold none. A baked track's RPUs must map by the
/// identity, since its picture is already mapped
pub(crate) fn check(
    intents: &Intents,
    source: &VideoTrack,
    source_container: &ContainerInfo,
    video: &VideoTrack,
    container: &ContainerInfo,
    files: &HdrMetadataFiles,
) -> Vec<Divergence> {
    let Intents::Video(set) = intents else {
        // nothing to check for sync
        return Vec::new();
    };
    let encoded = set.encode.is_some();
    let implied = (encoded && set.dolby_vision.is_none()).then(|| DolbyVision {
        target: match carries_rpu(source, Some(set), source_container) {
            true => DvTarget::Keep,
            false => DvTarget::Removed,
        },
        ..DolbyVision::default()
    });
    let dolby_vision = set.dolby_vision.as_ref().or(implied.as_ref());
    let mut out = Vec::new();

    if let Some(dv) = dolby_vision {
        let (start, from) = starting_rpu(dv, source, files);
        let expected = from.and_then(|p| dv.target.profile(p));

        if !container.is_hevc_stream() {
            let actual = match video.hdr {
                HdrFormat::DolbyVision(p) => changes::profile(p),
                other => other.to_string(),
            };
            match expected {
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
        let baked =
            (set.encode).is_some_and(|encode| plans_fel_bake(encode, source, source_container));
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

    out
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

    rpu_check(dv, from.and_then(|p| dv.target.profile(p)), Some(first))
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
    use crate::probe::{BitstreamInfo, HdrMetadataFile, TrackHeader};
    use crate::spec::{ActiveArea, AudioCodec, AudioEncode, AudioIntents, Extraction, TrackSync};
    use crate::testing::{audio, dolby_vision_7, hdr10, info, matroska_info, video};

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

        let found = chains(&spec, &[probe]);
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
        assert_eq!(chains(&spec, &[info(vec![audio(0), video(1)])]).len(), 1);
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
            chroma_siting: Some("1,1".to_owned()),
            max_content_light: Some(1114),
            max_frame_light: Some(109),
            min_luminance: Some(0.005),
            max_luminance: Some(4000.0),
            chromaticity_coordinates: Some("0.68,0.32,0.265,0.69,0.15,0.06".to_owned()),
            white_color_coordinates: Some("0.3127,0.329".to_owned()),
        });
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let converted = [Converted {
            track: TrackRef::input(0),
            stream: PathBuf::from("out.mkv.remuxkit-tmp.0.hevc"),
            timestamps: None,
        }];

        let Lowered {
            spec: lowered,
            probes,
            encoded,
            ..
        } = lower(&spec, from_ref(&probe), &converted, &[]);
        assert!(encoded.is_empty());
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
            render(mkvmerge::args(&lowered, &probes, &[], &[], &[]))
        );

        // a source without a header has nothing to declare
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.header = None;
        let lowered = lower(&spec, from_ref(&probe), &converted, &[]);
        insta::assert_snapshot!(
            "lowered-without-header",
            render(mkvmerge::args(
                &lowered.spec,
                &lowered.probes,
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
            timestamps: None,
        }];

        let lowered = lower(&spec, from_ref(&probe), &converted, &[]).spec;
        let moved = &lowered.tracks[0];
        assert_eq!(moved.forced, Some(true));
        assert_eq!(moved.language.as_deref(), Some("de"));
        assert_eq!(moved.name, Edit::Clear);
        // only what was left alone comes from the source
        assert_eq!(moved.default, Some(false));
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
            file_start_secs: 0.0,
            tracks: vec![(derived, Encode::Audio(ac3))],
        };

        let lowered = lower(&spec, from_ref(&probe), &[], from_ref(&scratch)).spec;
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
            file_start_secs: 0.0,
            tracks: vec![
                (TrackRef::input(2), Encode::Audio(flac)),
                (TrackRef::input(1), Encode::Audio(ac3)),
            ],
        };

        let Lowered {
            spec: lowered,
            probes,
            encoded,
            ..
        } = lower(&spec, from_ref(&probe), &[], from_ref(&scratch));
        assert_eq!(lowered.extras, from_ref(&scratch.path));
        assert_eq!(encoded, [1]);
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
        check(&intents, &source, &matroska, &written, &bare, &files)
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
            check(&intents, &source, &matroska, video, &matroska, &files)
                .iter()
                .map(ToString::to_string)
                .collect()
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
