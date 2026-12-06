mod adts;
pub(crate) mod audio_encode_check;
#[cfg(test)]
mod av1_carry_tests;
#[cfg(test)]
mod av1_conversion_route_tests;
#[cfg(test)]
mod av1_conversion_tests;
#[cfg(test)]
mod av1_measure_tests;
#[cfg(test)]
mod av1_source_tests;
pub(crate) mod bake;
#[cfg(test)]
mod bake_carry_files_tests;
#[cfg(test)]
mod bake_job_tests;
#[cfg(test)]
mod bake_tests;
mod bare_h264;
#[cfg(test)]
mod bare_h264_tests;
mod bare_hevc;
#[cfg(test)]
mod bare_hevc_tests;
mod edit_in_place;
pub(crate) mod encode;
pub mod extract;
#[cfg(test)]
mod gpu_av1_bake_tests;
#[cfg(test)]
mod gpu_encode_tests;
pub(crate) mod graph;
mod ivf;
#[cfg(test)]
mod ivf_order_tests;
#[cfg(test)]
mod ivf_tests;
#[cfg(test)]
mod ivf_vpx_job_tests;
mod mkvmerge_move;
#[cfg(test)]
mod mkvmerge_move_tests;
#[cfg(test)]
mod mp4_bake_tests;
#[cfg(test)]
mod mp4_carry_encode_tests;
#[cfg(test)]
mod mp4_carry_tests;
#[cfg(test)]
mod mp4_codecs_plan_tests;
#[cfg(test)]
mod mp4_dav1_tests;
#[cfg(test)]
mod mp4_display_size_tests;
#[cfg(test)]
mod mp4_encode_entry_tests;
#[cfg(test)]
mod mp4_extract_tests;
#[cfg(test)]
mod mp4_kept_tracks_tests;
#[cfg(test)]
mod mp4_move_tests;
#[cfg(test)]
mod mp4_pass_tests;
pub(crate) mod mux;
pub use mux::NotForTheMuxer;
#[cfg(test)]
mod mux_against_copy_tests;
mod mux_bakes;
#[cfg(test)]
mod mux_bakes_tests;
#[cfg(test)]
mod mux_conversion_frames_tests;
#[cfg(test)]
mod mux_conversion_tests;
mod mux_encodes;
pub use mux_encodes::probe_as_the_job_reads;
pub(crate) use mux_encodes::{
    as_fed_to_its_encode, as_the_mux_feeds, fed_by_the_mux, new_file_refusals_tell_of_unfed_encodes,
};
#[cfg(test)]
mod mux_encodes_tests;
#[cfg(test)]
mod mux_metadata_read_out_tests;
#[cfg(test)]
mod opus_sync_tests;
mod patch_gpu_stream;
mod piped;
#[cfg(test)]
mod piped_aac_tests;
mod piped_avi;
#[cfg(test)]
mod piped_bare_picture_tests;
#[cfg(test)]
mod piped_cut_start_tests;
mod piped_dovi;
#[cfg(test)]
mod piped_dovi_tests;
#[cfg(test)]
mod piped_encodes_tests;
#[cfg(test)]
mod piped_foretold_tests;
#[cfg(test)]
mod piped_kinds_tests;
#[cfg(test)]
mod piped_left_sound_tests;
mod piped_lpcm;
mod piped_ogg;
#[cfg(test)]
mod piped_ogg_tests;
#[cfg(test)]
mod piped_picture_tests;
mod piped_rewritten_text;
#[cfg(test)]
mod piped_rewritten_text_tests;
#[cfg(test)]
mod piped_script_read_tests;
mod piped_sound;
#[cfg(test)]
mod piped_sound_tests;
#[cfg(test)]
mod piped_steps_back_tests;
#[cfg(test)]
mod piped_streams_tests;
#[cfg(test)]
mod piped_subtitle_tests;
pub(crate) mod piped_subtitles;
#[cfg(test)]
mod piped_tests;
#[cfg(test)]
mod piped_text_read_tests;
pub(crate) mod positions;
pub(crate) mod remux;
mod remux_refusals;
#[cfg(test)]
mod remux_refusals_tests;
pub use remux_refusals::{
    AviPictureRefusal, BareH264Refusal, FileRefusal, IvfRefusal, OggRefusal, PipedFileRefusal,
    PipedTrackRefusal, TrackRefusal,
};
pub(crate) mod rewrite;
pub(crate) mod source_of_encode;
pub(crate) mod transform;
mod video_encode_check;
#[cfg(test)]
mod video_encode_tests;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use tokio::sync::{Notify, mpsc};

#[cfg(test)]
use crate::backends::mkvtoolnix;
use crate::backends::{Job, ffmpeg, mkvmerge};
use crate::copy;
use crate::dovi::{self, StreamFormat};
use crate::error::Error;
use crate::fel;
use crate::hdr10plus_measure;
use crate::job::{JobError, JobEvent, JobOutcome};
use crate::local;
use crate::measure_child;
use crate::mux::{self as muxer, MuxWork};
use crate::plan::{PlanContext, StepInfo, StepKind};
use crate::probe::MediaInfo;
use crate::raw_frames;
use crate::spec::{CodecEncoder, Destination, RemuxSpec, TrackRef, VideoCodec};
use crate::tools::{DecodeOn, Tools};
use graph::{Graph, Node};

/// Appended to a path while a job is writing it
pub(crate) const STAGING_SUFFIX: &str = ".remuxkit-tmp";

/// The title and the verb of a pass over the frames' metadata. A pass that
/// only adds metadata the track lacks injects it. Any other converts
fn pass_title(injects: bool) -> (&'static str, &'static str) {
    if injects {
        ("inject", "injecting")
    } else {
        ("convert", "converting")
    }
}

/// One tool run of a job; the frontends only ever see its [`StepInfo`]
pub(crate) enum Step {
    /// Extracts tracks and attachments from one source file
    Extract(Box<crate::extract::SourceExtraction>),
    /// Copies the tracks of one source file whose codecs the extraction
    /// does not write, each into a file of its own
    ExtractThroughFfmpeg {
        args: Vec<OsString>,
        /// The source's length, for the progress
        duration: Option<f64>,
        /// The track each output copies, for the warnings
        tracks: Vec<TrackRef>,
    },
    /// One pass of the in-process converter over a track's stream
    Convert(Box<dovi::Conversion>),
    /// An RPU file generated from an HDR10+ JSON
    Generate {
        json: PathBuf,
        generate: dovi::Generate,
    },
    /// Decodes a video track with ffmpeg and writes the HDR10+ measured
    /// from its picture as a JSON
    MeasureHdr10Plus(Box<hdr10plus_measure::Measurement>),
    /// One encoding/transcoding run of a source
    Encode {
        args: Vec<OsString>,
        /// The longest encoded track's length, for the progress
        duration: Option<f64>,
        /// The source track of each output stream, sorted by output then by
        /// stream, for the warnings
        tracks: Vec<Vec<TrackRef>>,
        /// The video track whose encoded frames the progress counts, with
        /// the frames its source holds. `None` when the run encodes no
        /// video, when a carry counts the frames, or when the source's
        /// frame count is unknown. The pass of a GPU encode's patch counts
        /// none
        counted: Option<(TrackRef, u64)>,
        /// The encoders of the run's video tracks. Empty for a run that
        /// encodes no video
        encoders: Vec<CodecEncoder>,
        /// The run's video tracks, each with the input's stream the run
        /// decodes. A warning names a track once its hardware decoder failed
        /// to start
        videos: Vec<(TrackRef, ffmpeg::DecodedStream)>,
        /// The AV1 files of their own that the run writes. Their frames
        /// take the rate of their times once ffmpeg has exited
        ivfs: Vec<dovi::FfmpegIvf>,
    },
    /// Composes a profile 7 track's layers and encodes the composed
    /// picture, outside the mux and the copy. It writes a bare stream and
    /// the file of its frames' times. The mux reads both, where it writes
    /// the output
    Bake(Box<fel::bake::Bake>),
    /// The carry of one encoded track, outside the mux and the copy
    Carry(Box<dovi::Carry>),
    /// Writes a GPU encode's patch into one encoded track, outside the mux
    /// and the copy
    PatchGpuStream(Box<dovi::GpuStreamPass>),
    /// The Matroska copy of the input. It runs the encodes of the input's
    /// tracks and converts the frames of a kept track as it writes the
    /// output
    Rewrite(Box<copy::Rewrite>),
    /// Writes the new container with mkvmerge
    Remux { args: Vec<OsString> },
    /// Writes the new container with remuxkit's own muxer, which may convert
    /// the frames of a track on their way. It runs the encodes of the tracks
    /// it feeds to ffmpeg. It resolves their decoder and encoders when it
    /// starts, as the copy does. It reads the stream a bake wrote, and
    /// carries the Dolby Vision and HDR10+ of the baked track into it
    Mux(Box<muxer::Mux>),
    /// Edits the source in place
    EditInPlace(Box<edit_in_place::InPlaceEdit>),
    /// A shell one-liner standing in for a tool
    #[cfg(test)]
    Script { script: String },
}

/// What writes the output of a job into a new file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NewFileWriter {
    /// remuxkit's own muxer
    Muxer,
    /// The Matroska copy of the input. It writes a job with an encode that
    /// the muxer leaves
    Copy,
    /// mkvmerge, where neither the muxer nor the copy writes the job. It
    /// holds the first thing that keeps the job from the muxer. Validate
    /// refuses every such job, so only a job it did not pass gets here
    // TODO: mkvmerge's route goes
    Mkvmerge(NotForTheMuxer),
}

/// What writes the output of `spec`. `probes` holds the probe of each
/// source as the mux reads it (`as_the_mux_feeds`). `None` for a job that
/// writes no new file. `compile` picks each job's route by it
pub(crate) fn new_file_writer(spec: &RemuxSpec, probes: &[MediaInfo]) -> Option<NewFileWriter> {
    if !matches!(spec.destination, Destination::NewFile { .. }) {
        return None;
    }

    let writer = match mux::not_for_the_muxer(spec, probes) {
        None => NewFileWriter::Muxer,
        Some(_) if rewrite::copies(spec, probes) => NewFileWriter::Copy,
        Some(not_for_the_muxer) => NewFileWriter::Mkvmerge(not_for_the_muxer),
    };

    Some(writer)
}

/// The steps that realize `spec`, with the files each touches
pub(crate) fn compile(spec: &RemuxSpec, context: &PlanContext, anchor: &Path) -> Graph {
    let context = &*as_the_mux_feeds(spec, context);
    let probes = &context.sources;
    let mut graph = Graph::new(anchor);
    let chains = transform::chains(spec, context);
    let writer = new_file_writer(spec, probes);
    let muxing = writer == Some(NewFileWriter::Muxer);
    let copying = writer == Some(NewFileWriter::Copy);
    let fed = mux_encodes::fed_tracks(spec, probes);

    // the extractions first: a cancel during the long read is a clean
    // cancel even when the container step cannot be interrupted. A chain
    // that changes the stream writes the track's extraction itself, and
    // ffmpeg writes an encoded track's. A derived track has the id of its
    // source track, and the extraction would write that track in its place
    let chained = chains
        .iter()
        .filter(|c| c.extraction.is_some())
        .map(|c| c.track);
    let encoded = spec
        .transforms
        .iter()
        .filter(|t| t.intents.encode().is_some());
    // The mux writes the file of a track whose times it corrects, which
    // then holds the times the output has
    let tapped = mux::tapped(spec, probes).into_iter();
    let skipped: Vec<TrackRef> = chained
        .chain(encoded.map(|t| t.track))
        .chain(spec.derived_tracks())
        .chain(tapped.map(|(track, _)| track))
        .collect();
    for source in 0..=spec.extras.len() {
        for node in extract::nodes(spec, probes, source, &skipped) {
            graph.add(node);
        }
    }

    // each source file with an encoded track gets one ffmpeg step. The
    // step reads the file once, however many of its tracks are encoded.
    // Its scratch file holds the encoded tracks the output keeps. A video
    // that a pass reads and the output does not keep has a scratch file of
    // its own. When the copy runs, every encoded track is an input track.
    // The copy runs those encodes itself and gets no ffmpeg step. The mux
    // runs the encodes of the tracks it feeds, and the step of a file is
    // left with the picture encodes that are only extracted
    let sources_with_ffmpeg = if copying {
        0..0
    } else {
        0..spec.extras.len() + 1
    };
    let tracks_of = |reads: fn(&transform::Chain) -> bool| -> Vec<TrackRef> {
        let chains = chains.iter().filter(|chain| reads(chain));
        chains.map(|chain| chain.track).collect()
    };
    let read_by_a_pass = tracks_of(transform::Chain::reads_its_encode);
    let carried = tracks_of(transform::Chain::carries);
    let scratches: Vec<encode::Scratch> = sources_with_ffmpeg
        .flat_map(|source| {
            encode::add(
                &mut graph,
                spec,
                probes,
                source,
                &read_by_a_pass,
                &carried,
                &fed,
            )
        })
        .collect();

    // the chains' steps, each reading the track out of its source file.
    // The copy converts or carries the kept tracks, or writes their static
    // values, as it writes the output. The mux converts the kept tracks as
    // it writes them, and carries the metadata of a kept track it encodes.
    // It also reads the metadata out of a kept track that it writes as the
    // track's file has it
    let mut converted: Vec<transform::Converted> = Vec::new();
    let mut rewritten = Vec::new();
    let mut converted_by_the_mux = Vec::new();
    let mut rewritten_by_the_mux = Vec::new();
    let mut baked_for_the_mux = Vec::new();
    for c in &chains {
        let Some(probe) = probes.get(c.track.source) else {
            continue;
        };
        let Some(source) = spec.source_path(c.track.source) else {
            continue;
        };
        let format = StreamFormat::of(&probe.container).unwrap_or(StreamFormat::Raw);
        let number = probe.video(c.track.id).and_then(|v| v.common.number);

        // only a container written anew carries the converted stream. A
        // chain that only reads converts nothing, so the container takes
        // the track from its source. The mux reads such a chain's metadata
        // out of the track as it writes it, where its rule takes the track.
        // Any other such chain is a read of its own
        let kept = spec.new_file_keeps(c.track) && c.changes_stream();
        if copying
            && kept
            && let Some(number) = number
        {
            rewritten.push(c.rewritten(&mut graph, source, format, number));
            continue;
        }
        // a fragmented MP4 file's track is fed by its track_ID
        let fed_number = (probe.video(c.track.id))
            .and_then(|video| mux::number_in_its_file(probe, &video.common))
            .filter(|_| fed.contains(&c.track));
        if kept && let Some(number) = fed_number {
            let rewritten = c.rewritten(&mut graph, source, format, number);
            rewritten_by_the_mux.push((c.track, rewritten));
            continue;
        }
        // the mux reads the stream of a kept bake, which the bake's step
        // writes ahead of it
        if let Some(baking) = mux_bakes::baking(&mut graph, spec, context, c) {
            baked_for_the_mux.push((c.track, baking));
            continue;
        }
        let read_out = mux::reads_metadata_out_as_it_writes(spec, probes, c.track);
        if (muxing && kept) || read_out {
            let conversion = c.conversion_in_the_output(&mut graph, source, format, number);
            converted_by_the_mux.push((c.track, conversion));
            continue;
        }

        // a carry, or the pass of a GPU encode's patch, reads its track's
        // encode out of the source's scratch file
        let encoded = scratches.iter().find_map(|scratch| {
            Some(transform::ScratchEncode {
                path: &scratch.path,
                number: scratch.number_of(c.track)?,
                file_start: mkvmerge_move::nanos_of_micros(scratch.offset_micros),
            })
        });
        if let Some(written) = c.add(&mut graph, source, format, number, kept, encoded)
            && kept
        {
            converted.push(written);
        }
    }

    let attached = spec.attached_files().map(|(path, _)| path.to_owned());
    match &spec.destination {
        Destination::NewFile { path } if muxing => {
            let (converted, rewritten) = (converted_by_the_mux, rewritten_by_the_mux);
            let baked = baked_for_the_mux;
            mux::add(&mut graph, spec, context, converted, rewritten, baked, path);
        }
        Destination::NewFile { path } if copying => {
            rewrite::add(&mut graph, spec, context, rewritten, path);
        }
        Destination::NewFile { path } => {
            let lowered = transform::lower(spec, probes, &converted, &scratches);
            let kept = &lowered.spec.tracks;
            // mkvmerge opens the input and every extra with a kept track,
            // the converted streams and the encoded tracks among them.
            // mkvmerge also opens the timestamps file of each carried stream
            let sources = lowered
                .spec
                .sources()
                .enumerate()
                .filter(|(source, _)| *source == 0 || kept.iter().any(|t| t.source == *source))
                .map(|(_, path)| path.to_owned());
            let timestamps = lowered.timestamps.iter().map(|(_, file)| file.clone());

            graph.add(Node {
                step: Step::Remux {
                    args: mkvmerge::args(
                        &lowered.spec,
                        &lowered.probes,
                        &lowered.scratch_matroska,
                        &lowered.moved_ms,
                        &lowered.timestamps,
                    ),
                },
                reads: sources.chain(timestamps).chain(attached).collect(),
                writes: vec![path.clone()],
                rewrites: None,
            });
        }
        Destination::InPlace => {
            graph.add(edit_in_place::editing(spec, context));
        }
        Destination::Untouched => {}
    }

    // `cfg!` would still compile the call, and release builds have no `dot`
    #[cfg(debug_assertions)]
    println!("\nDEBUG ONLY INFO:\n\n{graph}{}", graph.dot());

    graph
}

/// What an encode step's run decodes and encodes with
#[derive(Debug, Default)]
struct StepCoders {
    /// The arguments ahead of the run's input that pick its decoder
    decoder_args: Vec<OsString>,
    /// The encoder resolved for the run. `None` for a run that encodes no
    /// video
    encoder: Option<ffmpeg::StepEncoder>,
    /// What the run says once its hardware decoder failed to start. `None`
    /// for a run that decodes on the CPU
    decoder_fallback: Option<ffmpeg::DecoderFallback>,
}

impl StepCoders {
    /// The arguments ahead of the run's input that pick its decoder and
    /// open its encoder's GPU
    fn args(&self) -> Vec<OsString> {
        let device_args = (self.encoder.iter()).flat_map(|encoder| &encoder.device_args);

        (self.decoder_args.iter())
            .chain(device_args)
            .cloned()
            .collect()
    }
}

impl Step {
    pub(crate) fn info(&self) -> StepInfo {
        let (title, verb, kind) = match self {
            Step::Extract(_) | Step::ExtractThroughFfmpeg { .. } => {
                ("extract", "extracting", StepKind::Extract)
            }
            Step::Convert(c) if c.generate.is_some() => {
                ("generate", "generating", StepKind::Transform)
            }
            // a pass that writes no stream only writes the metadata files
            Step::Convert(c) if c.output.is_none() => ("extract", "extracting", StepKind::Extract),
            Step::Rewrite(rewrite) if rewrite.conversions.is_empty() => {
                ("encode", "encoding", StepKind::Transform)
            }
            Step::Rewrite(rewrite) => {
                let (title, verb) = pass_title(rewrite.injects());
                (title, verb, StepKind::Transform)
            }
            Step::Convert(conversion) => {
                let (title, verb) = pass_title(conversion.injects);
                (title, verb, StepKind::Transform)
            }
            Step::Carry(carry) => {
                let (title, verb) = pass_title(carry.injects);
                (title, verb, StepKind::Transform)
            }
            // a patch without static values writes the siting or the matrix
            Step::PatchGpuStream(pass) => (
                match pass.patch.static_hdr10 {
                    Some(_) => "write hdr10",
                    None => "write colour",
                },
                "writing",
                StepKind::Transform,
            ),
            Step::Generate { .. } => ("generate", "generating", StepKind::Transform),
            Step::MeasureHdr10Plus(_) => ("measure", "measuring", StepKind::Transform),
            Step::Bake(_) => ("bake", "baking", StepKind::Transform),
            Step::Encode { .. } => ("encode", "encoding", StepKind::Transform),
            Step::Mux(mux) => match mux.work() {
                MuxWork::Pass { injects } => {
                    let (title, verb) = pass_title(injects);
                    (title, verb, StepKind::Transform)
                }
                MuxWork::Encode => ("encode", "encoding", StepKind::Transform),
                MuxWork::Remux => ("remux", "remuxing", StepKind::Remux),
            },
            Step::Remux { .. } => ("remux", "remuxing", StepKind::Remux),
            Step::EditInPlace(_) => ("edit", "editing", StepKind::EditInPlace),
            #[cfg(test)]
            Step::Script { .. } => ("script", "running", StepKind::Remux),
        };

        StepInfo {
            title: title.to_owned(),
            verb,
            kind,
            interruptible: self.interruptible(),
        }
    }

    /// Whether cancel may stop the step mid-run. An edit in place rewrites
    /// the source file, so once started it runs to completion
    pub(crate) fn interruptible(&self) -> bool {
        !matches!(self, Step::EditInPlace(_))
    }

    pub(crate) async fn run(&self, ctx: &StepContext<'_>) -> Result<JobOutcome, Error> {
        enum Next {
            Cancel,
            Done(Result<JobOutcome, JobError>),
            Event(Option<JobEvent>),
        }

        let coders = self.coders(ctx).await?;
        let Job {
            mut events,
            mut handle,
        } = self.spawn(ctx.tools, &coders)?;

        if !self.interruptible() {
            while let Some(event) = events.recv().await {
                let _ = ctx.events.send(event).await;
            }

            return handle.wait().await.map_err(Error::Job);
        }

        loop {
            let next = tokio::select! {
                _ = ctx.cancel.notified() => Next::Cancel,
                // the child is gone and its stream did not end in the grace
                outcome = handle.finished() => Next::Done(outcome),
                event = events.recv() => Next::Event(event),
            };
            match next {
                Next::Cancel => break,
                Next::Done(outcome) => {
                    while let Ok(event) = events.try_recv() {
                        let _ = ctx.events.send(event).await;
                    }
                    return outcome.map_err(Error::Job);
                }
                Next::Event(None) => return handle.wait().await.map_err(Error::Job),
                // a send error means nobody is listening; the step still
                // runs to its end
                Next::Event(Some(event)) => tokio::select! {
                    _ = ctx.events.send(event) => {}
                    // the consumer stopped draining and the channel is
                    // full: cancel must still get through
                    _ = ctx.cancel.notified() => break,
                },
            }
        }

        // cancelled even when the child already finished, since the
        // outcome it left is not what the user asked for and needs
        // to be cleaned up. The stream loses its reader first, so the
        // pump cannot hold the terminal open
        drop(events);
        handle.cancel();
        let _ = handle.wait().await;
        Err(Error::Job(JobError::Cancelled))
    }

    /// The decoder and the encoder of an encode step's run. Sends the job
    /// their names. They are resolved off the async threads. The job's
    /// cancel stops the resolve. Empty for a run that encodes no video, and
    /// for every other step
    async fn coders(&self, ctx: &StepContext<'_>) -> Result<StepCoders, Error> {
        let Step::Encode {
            encoders, videos, ..
        } = self
        else {
            return Ok(StepCoders::default());
        };
        let Some(opened) = CodecEncoder::of_step(encoders.iter().copied()) else {
            return Ok(StepCoders::default());
        };

        let tools = ctx.tools.clone();
        let encoders = encoders.clone();
        let streams: Vec<ffmpeg::DecodedStream> =
            videos.iter().map(|&(_, stream)| stream).collect();
        let codecs: Vec<VideoCodec> = streams.iter().map(|stream| stream.codec).collect();
        let flag = Arc::new(AtomicBool::new(false));
        let resolve_flag = Arc::clone(&flag);
        let mut resolving = tokio::task::spawn_blocking(move || {
            let decode_on = &tools.decode_on;
            let decoder = ffmpeg::step_decoder(&tools.ffmpeg, decode_on, &codecs, &resolve_flag)?;
            let gpus = &tools.encode_gpus;
            let resolved =
                ffmpeg::step_encoders(&tools.ffmpeg, gpus, opened, &encoders, &resolve_flag)?;
            Ok((decoder, resolved))
        });
        let resolved = tokio::select! {
            resolved = &mut resolving => resolved,
            _ = ctx.cancel.notified() => {
                flag.store(true, Relaxed);
                let _ = resolving.await;
                return Err(Error::Job(JobError::Cancelled));
            }
        };
        // the resolve returns nothing only when it panicked
        let resolved = resolved.unwrap_or_else(|_| {
            Err(JobError::Encode {
                errors: vec!["the resolve of the decoder and the encoder panicked".to_owned()],
            })
        });
        let (decoder, resolved) = resolved.map_err(Error::Job)?;
        let named_videos =
            (videos.iter()).map(|&(video, stream)| (format!("video #{video}"), stream));
        let decoder_fallback =
            (decoder.hardware.as_ref()).and_then(|hardware| hardware.fallback(named_videos));
        let decoder_args = ffmpeg::stream_decoder_args(decoder.hardware.as_ref(), &streams);
        let _ = ctx.events.send(JobEvent::Decoder(decoder.name)).await;
        let _ = ctx
            .events
            .send(JobEvent::Encoder(resolved.name.clone()))
            .await;

        Ok(StepCoders {
            decoder_args,
            encoder: Some(resolved),
            decoder_fallback,
        })
    }

    /// The codecs of the sources the step decodes. The step picks its
    /// decoder for them when it starts. Empty for a step that decodes
    /// nothing
    fn decoded_codecs(&self) -> Vec<VideoCodec> {
        match self {
            Step::Encode {
                encoders, videos, ..
            } if CodecEncoder::of_step(encoders.iter().copied()).is_some() => {
                videos.iter().map(|(_, stream)| stream.codec).collect()
            }
            Step::Rewrite(rewrite) => rewrite.decoded_codecs(),
            Step::Mux(mux) => (mux.encodings())
                .filter_map(|encoding| Some(encoding.run.decoded?.codec))
                .collect(),
            Step::Bake(_) => vec![raw_frames::DECODED_CODEC],
            Step::MeasureHdr10Plus(measurement) => vec![measurement.codec],
            _ => Vec::new(),
        }
    }

    /// Starts the step. `coders` are the decoder and the encoder resolved
    /// for an encode step's run
    fn spawn(&self, tools: &Tools, coders: &StepCoders) -> Result<Job, Error> {
        match self {
            Step::Extract(extraction) => {
                let extraction = extraction.clone();
                Ok(local::spawn(move |sink| {
                    crate::extract::run(&extraction, sink)
                }))
            }
            Step::ExtractThroughFfmpeg {
                args,
                duration,
                tracks,
            } => {
                let log = ffmpeg::Log::of_copy(tracks);
                ffmpeg::spawn(tools, &[], args, *duration, None, log)
            }
            Step::Convert(conversion) => {
                let conversion = conversion.clone();
                Ok(local::spawn(move |sink| dovi::run(&conversion, sink)))
            }
            Step::Generate { json, generate } => {
                let (json, generate) = (json.clone(), generate.clone());
                Ok(local::spawn(move |sink| {
                    dovi::run_generate(&json, &generate, sink)
                }))
            }
            Step::Rewrite(rewrite) => {
                let (rewrite, tools) = (rewrite.clone(), tools.clone());
                Ok(local::spawn(move |sink| copy::run(&rewrite, &tools, sink)))
            }
            Step::MeasureHdr10Plus(measurement) => {
                let (measurement, ffmpeg, decode_on) = (
                    measurement.clone(),
                    tools.ffmpeg.clone(),
                    tools.decode_on.clone(),
                );
                Ok(local::spawn(move |sink| {
                    measure_child::run_measurement(&measurement, &ffmpeg, &decode_on, sink)
                }))
            }
            Step::Encode {
                args,
                duration,
                tracks,
                counted,
                encoders,
                ivfs,
                ..
            } => {
                let gpu_encoder =
                    (encoders.iter().copied()).find_map(CodecEncoder::gpu_ffmpeg_encoder);
                let log = ffmpeg::Log::of(tracks.clone(), gpu_encoder)
                    .with_decoder_fallback(coders.decoder_fallback.clone());
                let args = match &coders.encoder {
                    Some(resolved) => resolved.with_vulkan_quality_level(args),
                    None => args.clone(),
                };
                let run = ffmpeg::spawn(tools, &coders.args(), &args, *duration, *counted, log)?;
                if ivfs.is_empty() {
                    return Ok(run);
                }

                let ivfs = ivfs.clone();
                Ok(run.then(move || encode::retime_ffmpeg_ivfs(&ivfs)))
            }
            Step::Bake(bake) => {
                let (bake, ffmpeg) = (bake.clone(), tools.ffmpeg.clone());
                let (decode_on, encode_gpus) = (tools.decode_on.clone(), tools.encode_gpus.clone());
                Ok(local::spawn(move |sink| {
                    fel::bake::run(&bake, &ffmpeg, &decode_on, &encode_gpus, sink)
                }))
            }
            Step::Carry(carry) => {
                let carry = carry.clone();
                Ok(local::spawn(move |sink| dovi::run_carry(&carry, sink)))
            }
            Step::PatchGpuStream(pass) => {
                let pass = pass.clone();
                Ok(local::spawn(move |sink| {
                    dovi::run_patch_gpu_stream(&pass, sink)
                }))
            }
            Step::Remux { args } => mkvmerge::spawn(tools, args),
            Step::Mux(mux) => {
                let (mux, tools) = (mux.clone(), tools.clone());
                Ok(local::spawn(move |sink| muxer::run(&mux, &tools, sink)))
            }
            Step::EditInPlace(edit) => {
                let edit = edit.clone();
                Ok(local::spawn(move |sink| edit_in_place::run(&edit, sink)))
            }
            #[cfg(test)]
            Step::Script { script } => mkvtoolnix::spawn_script(script),
        }
    }
}

/// Fails with `JobError::DecodeGpu` when `Tools::decode_on` names a GPU
/// that does not decode the sources of one of `steps`. A job runs it before
/// its first step, so a job is not refused part way. Each step picks its
/// decoder again when it starts. The trials' verdicts are kept, so that
/// pick runs no trial again. Nothing is checked unless `Tools::decode_on`
/// names a GPU. `cancel` stops the check
pub(crate) async fn check_decode_gpu<'a>(
    tools: &Tools,
    steps: impl IntoIterator<Item = &'a Step>,
    cancel: &Notify,
) -> Result<(), Error> {
    if !matches!(tools.decode_on, DecodeOn::Gpu(_)) {
        return Ok(());
    }
    let mut decodes: Vec<Vec<VideoCodec>> = Vec::new();
    for codecs in steps.into_iter().map(Step::decoded_codecs) {
        if !codecs.is_empty() && !decodes.contains(&codecs) {
            decodes.push(codecs);
        }
    }
    if decodes.is_empty() {
        return Ok(());
    }

    let tools = tools.clone();
    let flag = Arc::new(AtomicBool::new(false));
    let check_flag = Arc::clone(&flag);
    let mut checking = tokio::task::spawn_blocking(move || {
        (decodes.iter()).try_for_each(|codecs| {
            ffmpeg::step_decoder(&tools.ffmpeg, &tools.decode_on, codecs, &check_flag).map(drop)
        })
    });
    let checked = tokio::select! {
        checked = &mut checking => checked,
        _ = cancel.notified() => {
            flag.store(true, Relaxed);
            let _ = checking.await;
            return Err(Error::Job(JobError::Cancelled));
        }
    };

    // a check that panicked leaves the question to the steps
    checked.unwrap_or(Ok(())).map_err(Error::Job)
}

/// What the driver lends a step
pub(crate) struct StepContext<'a> {
    pub(crate) tools: &'a Tools,
    pub(crate) events: &'a mpsc::Sender<JobEvent>,
    pub(crate) cancel: &'a Notify,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use muxkit::OutputTrack;

    use std::slice::from_ref;

    use super::graph::{copy_edit_lines, gpu_stream_patch_lines, mapping_lines};
    use super::*;
    use crate::dovi::{rpu_info, write_real_source};
    use crate::job::Verification;
    use crate::probe::{MediaInfo, RpuInfo};
    use crate::spec::{
        AttachmentSelection, AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget, Edit,
        Extraction, Hdr10Plus, Intents, PeakSource, RpuSource, TrackRef, TrackSelection, TrackSync,
        TrackTransform, VideoIntents,
    };
    use crate::testing::av1::{
        DecodedFrameMetadata, DynamicMetadataObu, av1_units, dav1d_frame_metadata,
        shown_frame_metadata,
    };
    use crate::testing::{
        attachment, audio, dev_tools, dolby_vision_7, hdr10, info, matroska_info, plan_context,
        run_tool, subtitle, video,
    };

    pub(super) struct TestCtx {
        pub(super) tools: Tools,
        events: mpsc::Sender<JobEvent>,
        pub(super) cancel: Notify,
    }

    impl TestCtx {
        pub(super) fn new() -> (TestCtx, mpsc::Receiver<JobEvent>) {
            let (events, rx) = mpsc::channel(16);
            let ctx = TestCtx {
                tools: Tools::default(),
                events,
                cancel: Notify::new(),
            };
            (ctx, rx)
        }

        pub(super) fn borrow(&self) -> StepContext<'_> {
            StepContext {
                tools: &self.tools,
                events: &self.events,
                cancel: &self.cancel,
            }
        }
    }

    /// The tools of a test that runs a whole job on a synthetic source,
    /// which decodes on the CPU. `None` without MKVToolNix in tools/
    pub(super) fn whole_job_tools() -> Option<Tools> {
        let tools = Tools {
            // a synthetic source is smaller than a hardware decoder takes.
            // The decoder's fallback to the CPU would end the job with a
            // warning
            decode_on: DecodeOn::Cpu,
            ..dev_tools()
        };

        tools.mkvmerge.is_file().then_some(tools)
    }

    /// Writes `source.mkv` into `dir` and returns its path. Its video is the
    /// 48 frames of `write_real_source`, each with an RPU and an HDR10+
    /// message. `picture_filters` run on the picture before it is encoded.
    /// A FLAC track of two seconds is beside the video
    pub(super) fn dolby_vision_source_with_tone(
        tools: &Tools,
        dir: &Path,
        picture_filters: &[&str],
    ) -> PathBuf {
        let video = dir.join("video");
        std::fs::create_dir(&video).unwrap();
        write_real_source(&tools.ffmpeg, &video, picture_filters);
        let source = dir.join("source.mkv");
        beside_a_tone(tools, dir, &video.join("source.mkv"), &source);

        source
    }

    /// Writes `source.mkv` into `dir` and returns its path. Its video is
    /// SVT-AV1's encode of two seconds of ffmpeg's 10-bit test picture, of
    /// `width` by `height` pixels. A FLAC track of two seconds is beside the
    /// video
    pub(super) fn av1_source_with_tone(
        tools: &Tools,
        dir: &Path,
        (width, height): (usize, usize),
    ) -> PathBuf {
        let video = dir.join("av1.mkv");
        let picture = format!("testsrc2=size={width}x{height}:rate=24,format=yuv420p10le");
        let input = ["-v", "error", "-f", "lavfi", "-i", &picture];
        let encode = [
            "-frames:v",
            "48",
            "-c:v",
            "libsvtav1",
            "-preset",
            "12",
            "-g",
            "24",
        ];
        let written = video.to_string_lossy();
        run_tool(&tools.ffmpeg, &[&input[..], &encode, &[&written]].concat());
        let source = dir.join("source.mkv");
        beside_a_tone(tools, dir, &video, &source);

        source
    }

    /// Writes `with-tone.mkv` into `dir` and returns its path. It is the
    /// Matroska file `video` with a FLAC track of two seconds beside it
    pub(super) fn muxed_with_tone(tools: &Tools, dir: &Path, video: &Path) -> PathBuf {
        let muxed = dir.join("with-tone.mkv");
        beside_a_tone(tools, dir, video, &muxed);

        muxed
    }

    /// Writes `output`, ffmpeg's copy of the tracks of the Matroska file
    /// `video` with `flac_tone`'s tone after them. The tone is written into
    /// `dir`
    pub(super) fn beside_a_tone(tools: &Tools, dir: &Path, video: &Path, output: &Path) {
        let tone = flac_tone(tools, dir);
        let (video, output) = (video.to_string_lossy(), output.to_string_lossy());
        let inputs = ["-v", "error", "-y", "-i", &video, "-i", &tone];
        let copy = ["-map", "0", "-map", "1", "-c", "copy", &output];
        run_tool(&tools.ffmpeg, &[&inputs[..], &copy].concat());
    }

    /// Writes a FLAC track of two seconds to `tone.flac` in `dir`, and
    /// returns its path
    fn flac_tone(tools: &Tools, dir: &Path) -> String {
        let tone = dir.join("tone.flac").to_string_lossy().into_owned();
        let sine = "sine=frequency=440:duration=2";
        let encode_tone = [
            "-v", "error", "-f", "lavfi", "-i", sine, "-c:a", "flac", &tone,
        ];
        run_tool(&tools.ffmpeg, &encode_tone);

        tone
    }

    /// Runs the job of `spec` with `tools`, and asserts that it succeeds
    /// and verifies clean
    pub(super) async fn run_clean(tools: &Tools, spec: &RemuxSpec) {
        let mut running = crate::job::run(tools, spec);
        while running.events.recv().await.is_some() {}
        let report = running.wait().await.unwrap();
        assert!(
            matches!(report.outcome, JobOutcome::Success),
            "{:?}",
            report.outcome
        );
        assert!(
            matches!(report.verification, Verification::Clean),
            "{:?}",
            report.verification
        );
    }

    /// Asserts that each frame of the AV1 track of `file` decodes with one
    /// HDR10+ entry and one Dolby Vision entry, in display order. The
    /// HDR10+ of frame i has the average maxRGB `averages[i]`. Each frame
    /// holds HDR10+, then an RPU, before its shown frame. `check_rpu` is
    /// given each frame's index and its RPU
    pub(super) fn assert_hdr10plus_then_rpu_on_each_frame(
        file: &Path,
        averages: &[u32],
        check_rpu: impl Fn(usize, RpuInfo),
    ) {
        let decoded: Vec<DecodedFrameMetadata> = (averages.iter())
            .map(|&average| DecodedFrameMetadata {
                hdr10plus_averages: vec![average],
                dolby_vision_entries: 1,
            })
            .collect();
        assert_eq!(dav1d_frame_metadata(file), decoded, "{file:?}");
        let units = av1_units(file);
        for (frame, metadata) in shown_frame_metadata(&units).iter().enumerate() {
            let [
                DynamicMetadataObu::Hdr10Plus(_),
                DynamicMetadataObu::Rpu(rpu),
            ] = &metadata[..]
            else {
                panic!("frame {frame} holds HDR10+, then an RPU: {metadata:?}");
            };
            check_rpu(frame, rpu_info(rpu).unwrap());
        }
    }

    #[tokio::test]
    async fn script_step_forwards_events_and_outcome() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 50% & echo #GUI#warning boo & exit 1";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 50%'; echo '#GUI#warning boo'; exit 1";

        let (ctx, mut rx) = TestCtx::new();
        let step = Step::Script {
            script: script.to_owned(),
        };
        let outcome = step.run(&ctx.borrow()).await.unwrap();
        assert_eq!(outcome, JobOutcome::SuccessWithWarnings);

        drop(ctx);
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        assert_eq!(
            events,
            vec![JobEvent::Progress(0.5), JobEvent::Warning("boo".to_owned())]
        );
    }

    #[tokio::test]
    async fn cancel_kills_a_running_step() {
        #[cfg(windows)]
        let script = "echo #GUI#progress 10% & ping -n 30 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo '#GUI#progress 10%'; sleep 30";

        let (ctx, mut rx) = TestCtx::new();
        let step = Step::Script {
            script: script.to_owned(),
        };

        // cancel once the first event proves the child is running
        let step_ctx = ctx.borrow();
        let timeout = std::time::Duration::from_secs(10);
        let (result, ()) = tokio::time::timeout(timeout, async {
            tokio::join!(step.run(&step_ctx), async {
                assert!(rx.recv().await.is_some(), "the step is running");
                ctx.cancel.notify_one();
            })
        })
        .await
        .expect("cancel must not hang");

        assert!(
            matches!(result, Err(Error::Job(JobError::Cancelled))),
            "got: {result:?}"
        );
    }

    #[tokio::test]
    async fn spawn_failure_is_reported() {
        let (mut ctx, _rx) = TestCtx::new();
        ctx.tools.mkvmerge = "definitely-not-a-real-mkvmerge".into();

        let step = Step::Remux { args: Vec::new() };
        match step.run(&ctx.borrow()).await {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvmerge"),
            other => panic!("expected JobSpawn, got: {other:?}"),
        }
    }

    /// An extraction from the input and one from an extra nothing keeps,
    /// and a file to attach
    fn spec(destination: Destination) -> RemuxSpec {
        RemuxSpec {
            input: "in.mkv".into(),
            extras: vec!["extra.mkv".into()],
            destination,
            overwrite: false,
            replace: Vec::new(),
            title: Edit::Keep,
            tracks: Vec::new(),
            keep_chapters: true,
            attachments: vec![AttachmentSelection::Attach {
                path: "font.ttf".into(),
                name: None,
            }],
            extracts: vec![
                Extraction::track(TrackRef::input(0), "video.hevc"),
                Extraction::track(TrackRef::new(1, 0), "extra.hevc"),
            ],
            transforms: Vec::new(),
        }
    }

    pub(super) fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn compiled(destination: Destination) -> Graph {
        let spec = spec(destination);
        let mut probe = info(vec![video(0)]);
        crate::testing::number_as_mkvmerge(&mut probe);
        let context = PlanContext {
            sources: vec![probe.clone(), probe],
            ..PlanContext::default()
        };
        compile(&spec, &context, graph::anchor(&spec))
    }

    #[test]
    fn the_anchor_is_the_output_else_the_first_extraction_else_the_input() {
        assert_eq!(
            graph::anchor(&spec(Destination::new_file("out.mkv"))),
            Path::new("out.mkv")
        );
        assert_eq!(
            graph::anchor(&spec(Destination::InPlace)),
            Path::new("video.hevc")
        );
        let mut untouched = spec(Destination::Untouched);
        untouched.extracts.clear();
        assert_eq!(graph::anchor(&untouched), Path::new("in.mkv"));
    }

    #[test]
    fn compile_names_what_each_step_reads_and_writes() {
        let graph = compiled(Destination::new_file("out.mkv"));
        let order = graph.order().unwrap();
        let &[input, extra, remux] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };

        assert_eq!(graph[input].reads, paths(&["in.mkv"]));
        assert_eq!(graph[input].writes, paths(&["video.hevc"]));
        assert_eq!(graph[extra].reads, paths(&["extra.mkv"]));
        assert_eq!(graph[extra].writes, paths(&["extra.hevc"]));
        // the extra has no kept track, so mkvmerge never opens it
        assert!(matches!(graph[remux].step, Step::Remux { .. }));
        assert_eq!(graph[remux].reads, paths(&["in.mkv", "font.ttf"]));
        assert_eq!(graph[remux].writes, paths(&["out.mkv"]));
    }

    #[test]
    fn an_in_place_edit_rewrites_the_input_after_its_extraction() {
        let graph = compiled(Destination::InPlace);
        let order = graph.order().unwrap();
        let edit = &graph[order[2]];

        assert!(matches!(edit.step, Step::EditInPlace(_)));
        assert_eq!(edit.rewrites, Some(PathBuf::from("in.mkv")));
        assert_eq!(edit.reads, paths(&["font.ttf"]));
        assert!(edit.writes.is_empty());
        insta::assert_snapshot!("dot-in-place-after-extraction", graph.dot());
    }

    #[test]
    fn untouched_has_no_container_step() {
        let graph = compiled(Destination::Untouched);

        assert_eq!(graph.order().unwrap().len(), 2);
    }

    fn profile81(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        }
    }

    /// The steps in order with their arguments. A conversion reads as its
    /// input, its track and its output, then the metadata files it reads
    /// and writes. A rewrite reads as its input and output, its tracks with
    /// the converted ones starred, then its conversions. Each ffmpeg of a
    /// rewrite then reads as its fed track's number and its arguments. A mux
    /// reads as its input and output, its lines and its conversions. Each
    /// ffmpeg of a mux then reads as its fed track and its arguments
    pub(super) fn render(graph: &Graph) -> String {
        let mut out = String::new();
        for ix in graph.order().unwrap() {
            let node = &graph[ix];
            let args = match &node.step {
                Step::Extract(extraction) => extraction_line(extraction),
                Step::ExtractThroughFfmpeg { args, .. }
                | Step::Encode { args, .. }
                | Step::Remux { args } => joined(args),
                Step::EditInPlace(edit) => {
                    let edits = graph::in_place_edit_lines(&edit.edits);
                    format!("{} · {}", edit.path.display(), edits.join(" · "))
                }
                Step::Mux(mux) => {
                    let (input, output) = (mux.input().display(), mux.output.display());
                    let mut line = format!("{input} -> {output}");
                    for edit in graph::mux_lines(mux) {
                        line.push_str(&format!(" · {edit}"));
                    }
                    for (place, track) in mux.tracks.iter().enumerate() {
                        let Some(c) = &track.conversion else {
                            continue;
                        };
                        let place = place + 1;
                        line.push_str(&format!(" · track {place}: {}", conversion_line(c)));
                        let mappings = mapping_lines(&c.mappings);
                        if !mappings.is_empty() {
                            line.push_str(&format!(" · mappings {}", mappings.join(", ")));
                        }
                    }
                    for e in mux.encodings() {
                        let file = match e.fed_source {
                            0 => String::new(),
                            source => format!("{}:", TrackRef::source_label(source)),
                        };
                        let args = joined(&e.run.args);
                        line.push_str(&format!(" · fed {file}{}: {args}", e.fed_number));
                        if let Some(rewrap) = &e.run.rewrap {
                            line.push_str(&format!(" | {}", joined(rewrap)));
                        }
                        if let Some(patch) = &e.gpu_stream_patch {
                            let values = gpu_stream_patch_lines(patch).join(", ");
                            line.push_str(&format!(" · {values}"));
                        }
                        if let Some((rate, scale)) = e.ivf_rate {
                            line.push_str(&format!(" · IVF at {rate}/{scale}"));
                        }
                        if let Some(carry) = &e.carry {
                            line.push_str(&format!(" · carry {}", carry_line(carry)));
                        }
                    }
                    for b in mux.bakings() {
                        let file = match b.fed_source {
                            0 => String::new(),
                            source => format!("{}:", TrackRef::source_label(source)),
                        };
                        let times = match &b.stream {
                            muxer::BakedStream::Hevc(stream) => stream.times.as_ref(),
                            muxer::BakedStream::Av1(ivf) => ivf.times.as_ref(),
                        };
                        let (stream, fed) = (b.stream.path().display(), b.fed_number);
                        let times =
                            times.map_or_else(|| "(none)".to_owned(), |t| t.display().to_string());
                        line.push_str(&format!(" · baked {file}{fed}: {stream} times {times}"));
                        if let Some(patch) = &b.gpu_stream_patch {
                            let values = gpu_stream_patch_lines(patch).join(", ");
                            line.push_str(&format!(" · {values}"));
                        }
                        if let Some((rate, scale)) = b.ivf_rate {
                            line.push_str(&format!(" · IVF at {rate}/{scale}"));
                        }
                        if let Some(carry) = &b.carry {
                            line.push_str(&format!(" · carry {}", carry_line(carry)));
                        }
                    }
                    line
                }
                Step::Convert(c) => conversion_line(c),
                Step::Carry(carry) => carry_line(carry),
                Step::PatchGpuStream(pass) => gpu_stream_pass_line(pass),
                Step::Rewrite(rewrite) => {
                    // `2*` is a rewritten track. `2:1` is track 1 of the
                    // encode of track 2, and `2:1+` a derived track
                    let tracks: Vec<String> = (rewrite.edits.tracks.iter())
                        .map(|track| match track {
                            OutputTrack::Kept(t) if t.rewritten => format!("{}*", t.number),
                            OutputTrack::Kept(t) => t.number.to_string(),
                            OutputTrack::Spliced(t) if t.derived => {
                                format!("{}:{}+", t.from, t.number)
                            }
                            OutputTrack::Spliced(t) => format!("{}:{}", t.from, t.number),
                        })
                        .collect();
                    let mut line = format!(
                        "{} -> {} · tracks {}",
                        rewrite.input.display(),
                        rewrite.output.display(),
                        tracks.join(" ")
                    );
                    if rewrite.edits.drop_chapters {
                        line.push_str(" · no chapters");
                    }
                    for edit in copy_edit_lines(&rewrite.edits) {
                        line.push_str(&format!(" · {edit}"));
                    }
                    for c in &rewrite.conversions {
                        line.push_str(&format!(" · {}", conversion_line(c)));
                    }
                    for carry in &rewrite.carries {
                        line.push_str(&format!(" · carry {}", carry_line(carry)));
                    }
                    for e in &rewrite.encodes {
                        line.push_str(&format!(" · fed {}: {}", e.fed, joined(&e.args)));
                        if let Some(rewrap) = &e.rewrap {
                            line.push_str(&format!(" | {}", joined(rewrap)));
                        }
                        if let Some(patch) = &e.gpu_stream_patch {
                            let values = gpu_stream_patch_lines(patch).join(", ");
                            line.push_str(&format!(" · {values}"));
                        }
                    }
                    line
                }
                Step::Generate { json, generate } => {
                    let mut line = format!("{} -> {}", json.display(), generate.path.display());
                    if let Some(level1) = &generate.measured_level1 {
                        line.push_str(&format!(" · L1 in {}", level1.display()));
                    }
                    line
                }
                Step::MeasureHdr10Plus(m) => {
                    let (input, output) = (m.input.display(), m.files.json.display());
                    let mut line =
                        format!("{input} {:?} track {:?} -> {output}", m.format, m.track);
                    if m.codec == VideoCodec::Av1 {
                        line.push_str(" · of AV1");
                    }
                    if let Some(level1) = &m.files.level1 {
                        line.push_str(&format!(" · L1 out {}", level1.display()));
                    }
                    line
                }
                Step::Bake(bake) => {
                    let mut line = format!(
                        "{} track {:?} · times {} · {}",
                        bake.input.display(),
                        bake.track,
                        bake.timestamps.display(),
                        joined(&bake.encode_args)
                    );
                    if let Some(measured) = &bake.hdr10plus_measurement {
                        line.push_str(&format!(" · hdr10+ out {}", measured.files.json.display()));
                    }
                    line
                }
                Step::Script { .. } => unreachable!(),
            };
            out.push_str(&format!("{}: {}\n", graph::step_label(&node.step), args));
        }

        out
    }

    /// `args` on one line, a space between each two
    fn joined(args: &[OsString]) -> String {
        let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();

        args.join(" ")
    }

    /// The source, then `tracks` and each `<number>:<path>`, then
    /// `attachments` and each `<place>:<path>`
    fn extraction_line(extraction: &crate::extract::SourceExtraction) -> String {
        let mut line = extraction.source.display().to_string();
        let tracks = (extraction.tracks.iter()).map(|t| (t.number, &t.path));
        let attachments = (extraction.attachments.iter()).map(|a| (a.place, &a.path));
        let kinds: [(&str, Vec<(u64, &PathBuf)>); 2] = [
            ("tracks", tracks.collect()),
            ("attachments", attachments.collect()),
        ];
        for (kind, items) in kinds.iter().filter(|(_, items)| !items.is_empty()) {
            line.push_str(&format!(" {kind}"));
            for (id, path) in items {
                line.push_str(&format!(" {id}:{}", path.display()));
            }
        }

        line
    }

    fn conversion_line(c: &dovi::Conversion) -> String {
        let mut line = format!(
            "{} {:?} track {:?} -> {} {:?} {:?}",
            c.input.display(),
            c.format,
            c.track,
            c.output
                .as_ref()
                .map_or_else(|| "(none)".to_owned(), |p| p.display().to_string()),
            c.dolby_vision.as_ref().map(|dv| dv.target),
            c.hdr10plus.as_ref()
        );
        // a bare HEVC stream is the written format of every HEVC pass
        if c.output.is_some() && c.output_format != StreamFormat::Raw {
            line.push_str(&format!(" · written {:?}", c.output_format));
            let mappings = mapping_lines(&c.mappings);
            if c.output_format == StreamFormat::Matroska && !mappings.is_empty() {
                line.push_str(&format!(" · mappings {}", mappings.join(", ")));
            }
        }
        let muxed_ivf = c.muxed_ivf.as_ref();
        let files = [
            ("rpu in", c.rpu_in.as_ref()),
            ("hdr10+ in", c.hdr10plus_in.as_ref()),
            ("times of", muxed_ivf.map(|muxed| &muxed.ivf)),
            ("times", muxed_ivf.map(|muxed| &muxed.timestamps)),
            ("times", c.timestamps.as_ref()),
            ("extraction", c.extraction.as_ref()),
            ("rpu out", c.rpu_out.as_ref()),
            ("hdr10+ out", c.hdr10plus_out.as_ref()),
            ("generated", c.generate.as_ref().map(|g| &g.path)),
        ];
        for (what, path) in files {
            if let Some(path) = path {
                line.push_str(&format!(" · {what} {}", path.display()));
            }
        }

        line
    }

    /// The pass of a GPU encode's patch as one line: the encode it reads,
    /// the stream and the timestamps file it writes, then the patch
    fn gpu_stream_pass_line(pass: &dovi::GpuStreamPass) -> String {
        let timestamps = (pass.timestamps.as_ref())
            .map_or_else(|| "(none)".to_owned(), |p| p.display().to_string());
        let (encoded, number) = &pass.encoded;

        format!(
            "{} track {number} -> {} · times {timestamps} · {}",
            encoded.display(),
            pass.output.display(),
            gpu_stream_patch_lines(&pass.patch).join(", ")
        )
    }

    /// A carry as one line: its source track, its encode, the stream and
    /// the timestamps file it writes, its intents, the source's codec when
    /// AV1, its patch, then its extraction and its metadata files
    fn carry_line(carry: &dovi::Carry) -> String {
        let shown = |path: &Option<PathBuf>| {
            path.as_ref()
                .map_or_else(|| "(none)".to_owned(), |p| p.display().to_string())
        };
        let encoded = carry.encoded.as_ref().map_or_else(
            || "(none)".to_owned(),
            |(path, number)| format!("{} track {number}", path.display()),
        );
        let mut line = format!(
            "{} track {} + {encoded} -> {} · times {} · {:?} {:?}",
            carry.source.display(),
            carry.track,
            shown(&carry.output),
            shown(&carry.timestamps),
            carry.dolby_vision.as_ref().map(|dv| dv.target),
            carry.hdr10plus.as_ref()
        );
        if carry.source_codec == VideoCodec::Av1 {
            line.push_str(" · from AV1");
        }

        if let Some(patch) = &carry.gpu_stream_patch {
            line.push_str(&format!(" · {}", gpu_stream_patch_lines(patch).join(", ")));
        }

        let picture = &carry.picture;
        if picture.moves_the_active_area() {
            line.push_str(&format!(
                " · cut {:?} {:?} to {:?}",
                picture.cut, picture.source, picture.encoded
            ));
        }

        if carry.baked {
            line.push_str(" · unmapped");
        }

        let files = [
            ("rpu in", carry.rpu_in.as_ref()),
            ("hdr10+ in", carry.hdr10plus_in.as_ref()),
            ("extraction", carry.extraction.as_ref()),
            ("rpu out", carry.rpu_out.as_ref()),
            ("hdr10+ out", carry.hdr10plus_out.as_ref()),
        ];
        for (what, path) in files {
            if let Some(path) = path {
                line.push_str(&format!(" · {what} {}", path.display()));
            }
        }

        line
    }

    #[test]
    fn a_kept_conversion_feeds_the_remux_from_scratch() {
        let probe = info(vec![video(0)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(profile81(TrackRef::input(0)));
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[convert, remux] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        let scratch = PathBuf::from("out.mkv.remuxkit-tmp.0.hevc");
        assert_eq!(graph[convert].reads, paths(&["in.mkv"]));
        assert_eq!(graph[convert].writes, from_ref(&scratch));
        assert!(graph[remux].reads.contains(&scratch));
        assert_eq!(graph.freed_by(&order, 1), [scratch.as_path()]);
        insta::assert_snapshot!("chain-kept", render(&graph));
    }

    #[test]
    fn a_conversion_writes_the_track_s_own_extraction() {
        // kept and extracted: no extraction step, the converter writes
        // the file and the remux reads it
        let probe = info(vec![video(0)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::track(TrackRef::input(0), "video.hevc"));
        spec.transforms.push(profile81(TrackRef::input(0)));
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();

        assert_eq!(order.len(), 2);
        assert_eq!(graph[order[0]].writes, paths(&["video.hevc"]));
        assert!(graph[order[1]].reads.contains(&PathBuf::from("video.hevc")));
        assert!(graph.scratch().is_empty());
        insta::assert_snapshot!("chain-extracted", render(&graph));

        // extracted alone, the container untouched: the converter is the job
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));

        assert_eq!(graph.order().unwrap().len(), 1);
        insta::assert_snapshot!("chain-extracted-only", render(&graph));
    }

    #[test]
    fn a_conversion_reads_the_picked_files_and_writes_the_metadata_extractions() {
        let probe = info(vec![hdr10(0)]);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::File("other.rpu.bin".into()),
                    ..DolbyVision::default()
                }),
                hdr10plus: Some(Hdr10Plus::File("other.json".into())),
                encode: None,
            }),
        });
        spec.extracts.push(Extraction::rpu(track, "in.rpu.bin"));
        spec.extracts
            .push(Extraction::hdr10plus(track, "in.hdr10plus.json"));
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[convert, _] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        // no extraction step: the conversion writes both files
        assert_eq!(
            graph[convert].reads,
            paths(&["in.mkv", "other.rpu.bin", "other.json"])
        );
        assert_eq!(
            graph[convert].writes,
            paths(&[
                "out.mkv.remuxkit-tmp.0.hevc",
                "in.rpu.bin",
                "in.hdr10plus.json"
            ])
        );
        insta::assert_snapshot!("chain-metadata-files", render(&graph));
    }

    #[test]
    fn generated_rpus_are_scratch_the_dolby_vision_pass_reads() {
        let probe = info(vec![hdr10(0)]);
        let track = TrackRef::input(0);
        let generating = |file: Option<&str>| TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Hdr10Plus {
                        peak: PeakSource::MaxScl,
                        file: file.map(PathBuf::from),
                    },
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        };
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(generating(None));
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[generate, convert, _] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };

        // the track is read twice: once for its HDR10+, once to convert
        let rpus = PathBuf::from("out.mkv.remuxkit-tmp.0.rpu.bin");
        assert_eq!(graph[generate].reads, paths(&["in.mkv"]));
        assert_eq!(graph[generate].writes, from_ref(&rpus));
        assert_eq!(
            graph[convert].reads,
            [PathBuf::from("in.mkv"), rpus.clone()]
        );
        assert_eq!(graph.freed_by(&order, 1), [rpus.as_path()]);
        insta::assert_snapshot!("chain-generated", render(&graph));

        // a picked JSON is read in place of the track
        spec.transforms = vec![generating(Some("scenes.json"))];
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        assert!(matches!(graph[order[0]].step, Step::Generate { .. }));
        assert_eq!(graph[order[0]].reads, paths(&["scenes.json"]));
        insta::assert_snapshot!("chain-generated-from-json", render(&graph));
    }

    #[test]
    fn a_pass_writes_no_stream_where_nothing_takes_it() {
        // the track's metadata extracted and its stream left as it is: a
        // read, beside the extraction step's file of the track
        let mut probe = info(vec![hdr10(0), audio(1)]);
        crate::testing::number_as_mkvmerge(&mut probe);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        spec.extracts = vec![
            Extraction::track(track, "in.hevc"),
            Extraction::rpu(track, "in.rpu.bin"),
            Extraction::hdr10plus(track, "in.hdr10plus.json"),
        ];
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[extract, read] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        assert_eq!(graph[extract].writes, paths(&["in.hevc"]));
        assert_eq!(
            graph[read].writes,
            paths(&["in.rpu.bin", "in.hdr10plus.json"])
        );
        assert_eq!(graph[read].step.info().kind, StepKind::Extract);
        insta::assert_snapshot!("chain-metadata-only", render(&graph));

        // a converted track the output drops leaves only its RPUs
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[TrackRef::input(1)]).unwrap();
        spec.transforms.push(profile81(track));
        spec.extracts = vec![Extraction::rpu(track, "in.rpu.bin")];
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        assert_eq!(order.len(), 2);
        assert_eq!(graph[order[0]].writes, paths(&["in.rpu.bin"]));
        assert!(graph.scratch().is_empty());
    }

    #[test]
    fn a_kept_track_whose_metadata_alone_is_extracted_is_remuxed_from_its_source() {
        let probe = info(vec![hdr10(0), audio(1)]);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts = vec![
            Extraction::rpu(track, "in.rpu.bin"),
            Extraction::hdr10plus(track, "in.hdr10plus.json"),
        ];
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[read, remux] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        // the read writes no stream, so the remux reads the track from the input
        assert_eq!(
            graph[read].writes,
            paths(&["in.rpu.bin", "in.hdr10plus.json"])
        );
        assert_eq!(graph[read].step.info().kind, StepKind::Extract);
        assert!(matches!(graph[remux].step, Step::Remux { .. }));
        assert_eq!(graph[remux].reads, paths(&["in.mkv"]));
        assert!(graph.scratch().is_empty());
    }

    #[test]
    fn a_second_video_track_converts_out_of_the_source_by_its_number() {
        let mut probe = info(vec![video(0), video(1)]);
        probe.container.format = Some("matroska,webm".to_owned());
        for (n, track) in probe.tracks.iter_mut().enumerate() {
            track.common_mut().unwrap().number = Some(n as u64 + 1);
        }
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::track(TrackRef::input(0), "first.hevc"));
        spec.transforms.push(profile81(TrackRef::input(1)));
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[extract, mux] = order.as_slice() else {
            panic!("two steps, got {}", order.len());
        };

        // the mux converts the second track of its input as it writes it
        assert_eq!(graph[extract].writes, [PathBuf::from("first.hevc")]);
        assert_eq!(graph[mux].reads, paths(&["in.mkv"]));
        let Step::Mux(mux) = &graph[mux].step else {
            panic!("a mux");
        };
        let converted: Vec<(usize, &dovi::Conversion)> = (mux.tracks.iter().enumerate())
            .filter_map(|(place, track)| Some((place, track.conversion.as_ref()?)))
            .collect();
        let [(place, c)] = converted[..] else {
            panic!("one conversion");
        };
        assert_eq!(
            (place, c.format, c.track),
            (1, StreamFormat::Matroska, Some(2))
        );
        assert!(graph.scratch().is_empty());
        insta::assert_snapshot!("chain-second-track", render(&graph));
    }

    /// A Matroska film of a profile 7 video, two audio tracks and a
    /// subtitle, each numbered and with a UID
    fn film() -> MediaInfo {
        matroska_info(vec![dolby_vision_7(0), audio(1), audio(2), subtitle(3)])
    }

    /// `film` kept whole in `out.mkv`, its video converted to 8.1
    fn film_to_81(probe: &MediaInfo) -> RemuxSpec {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
        spec.transforms.push(profile81(TrackRef::input(0)));
        spec
    }

    /// `film_to_81` with the audio track `audio` encoded to FLAC, a job the
    /// copy can write
    fn film_to_81_beside_an_encode(probe: &MediaInfo, audio: TrackRef) -> RemuxSpec {
        let mut spec = film_to_81(probe);
        spec.transforms.push(encoded(audio, AudioCodec::Flac, None));
        spec
    }

    #[test]
    fn the_mux_writes_the_input_s_tracks_with_their_edits_beside_an_encode() {
        let probe = film();
        let context = plan_context(&probe);
        let rendered = |spec: &RemuxSpec| render(&compile(spec, &context, graph::anchor(spec)));
        let mut spec = film_to_81_beside_an_encode(&probe, TrackRef::input(1));
        insta::assert_snapshot!("mux-encode-beside-a-conversion", rendered(&spec));

        spec.title = Edit::Set("Film".to_owned());
        spec.tracks[2].forced = Some(true);
        let graph = compile(&spec, &context, graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[mux] = order.as_slice() else {
            panic!("one step, got {}", order.len());
        };
        assert_eq!(graph[mux].writes, paths(&["out.mkv"]));
        insta::assert_snapshot!("mux-encode-edits", render(&graph));

        // the mux drops and reorders
        spec.select_tracks(&[3, 0, 1].map(TrackRef::input)).unwrap();
        spec.keep_chapters = false;
        insta::assert_snapshot!("mux-encode-drops-and-order", rendered(&spec));
    }

    /// A conversion of the input's video that encodes nothing is one step
    /// of the mux. It writes the input's tracks with their edits, in their
    /// order, and converts the video as it writes it
    #[test]
    fn the_mux_converts_the_input_s_video_beside_the_tracks_edits() {
        let probe = film();
        let mut spec = film_to_81(&probe);
        spec.title = Edit::Set("Film".to_owned());
        spec.tracks[2].forced = Some(true);
        spec.select_tracks(&[3, 0, 2].map(TrackRef::input)).unwrap();
        spec.keep_chapters = false;
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();

        let &[mux] = order.as_slice() else {
            panic!("one step, got {}", order.len());
        };
        assert!(matches!(graph[mux].step, Step::Mux(_)));
        assert_eq!(graph[mux].reads, paths(&["in.mkv"]));
        assert_eq!(graph[mux].writes, paths(&["out.mkv"]));
        insta::assert_snapshot!("mux-conversion-edits", render(&graph));
    }

    /// The generated RPUs of a track are scratch that the writer of the
    /// output reads, after the step that generates them: the mux, which
    /// runs ffmpeg in a job with an encode. The writer writes the RPUs it
    /// extracts
    #[test]
    fn the_writer_reads_generated_rpus_and_writes_the_metadata_extractions() {
        let mut probe = film();
        probe.tracks[0] = hdr10(0);
        probe = matroska_info(probe.tracks);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Hdr10Plus {
                        peak: PeakSource::MaxScl,
                        file: None,
                    },
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        spec.extracts.push(Extraction::rpu(track, "in.rpu.bin"));
        let mut beside_an_encode = spec.clone();
        beside_an_encode
            .transforms
            .push(encoded(TrackRef::input(1), AudioCodec::Flac, None));

        let rpus = PathBuf::from("out.mkv.remuxkit-tmp.0.rpu.bin");
        for (spec, writer) in [(&spec, "remuxkit"), (&beside_an_encode, "ffmpeg")] {
            let graph = compile(spec, &plan_context(&probe), graph::anchor(spec));
            let order = graph.order().unwrap();
            let &[generate, write] = order.as_slice() else {
                panic!("{writer}: two steps, got {}", order.len());
            };
            assert_eq!(graph[generate].step.info().title, "generate");
            assert!(graph::engine(&graph[write].step).contains(writer));
            assert_eq!(
                graph[write].reads,
                [PathBuf::from("in.mkv"), rpus.clone()],
                "{writer}"
            );
            assert_eq!(
                graph[write].writes,
                paths(&["out.mkv", "in.rpu.bin"]),
                "{writer}"
            );
            assert_eq!(graph.freed_by(&order, 1), [rpus.as_path()], "{writer}");
        }
        let graph = compile(
            &beside_an_encode,
            &plan_context(&probe),
            graph::anchor(&beside_an_encode),
        );
        insta::assert_snapshot!("mux-generated-beside-an-encode", render(&graph));
    }

    /// What the measured HDR10+ of a test track is for
    #[derive(Clone, Copy)]
    enum MeasurementFor {
        Hdr10Plus,
        Rpus,
        Both,
    }

    /// The transform of `track` that measures its HDR10+. `used_for` says
    /// whether the output's HDR10+, its generated RPUs or both come from it
    fn measuring(track: TrackRef, used_for: MeasurementFor) -> TrackTransform {
        let hdr10plus = matches!(used_for, MeasurementFor::Hdr10Plus | MeasurementFor::Both);
        let generated = matches!(used_for, MeasurementFor::Rpus | MeasurementFor::Both);
        let dolby_vision = DolbyVision {
            source: RpuSource::MeasuredHdr10Plus {
                peak: PeakSource::MEASUREMENT_DEFAULT,
            },
            ..DolbyVision::default()
        };

        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: generated.then_some(dolby_vision),
                hdr10plus: hdr10plus.then_some(Hdr10Plus::Measured),
                encode: None,
            }),
        }
    }

    /// The places of `graph`'s measuring steps in the order the steps run
    fn measuring_steps(graph: &Graph) -> Vec<usize> {
        let order = graph.order().unwrap();
        let measures = |at: &usize| matches!(graph[order[*at]].step, Step::MeasureHdr10Plus(_));

        (0..order.len()).filter(measures).collect()
    }

    #[test]
    fn a_measurement_is_scratch_that_the_pass_and_generate_read() {
        let probe = info(vec![hdr10(0)]);
        let track = TrackRef::input(0);
        let compiled = |transform| {
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.transforms.push(transform);
            compile(&spec, &plan_context(&probe), graph::anchor(&spec))
        };

        let graph = compiled(measuring(track, MeasurementFor::Hdr10Plus));
        let order = graph.order().unwrap();
        let &[measure, convert, _] = order.as_slice() else {
            panic!("three steps, got {}", order.len());
        };
        let json = PathBuf::from("out.mkv.remuxkit-tmp.0.json");
        assert!(matches!(graph[measure].step, Step::MeasureHdr10Plus(_)));
        assert_eq!(graph[measure].reads, paths(&["in.mkv"]));
        assert_eq!(graph[measure].writes, from_ref(&json));
        assert_eq!(
            graph[convert].reads,
            [PathBuf::from("in.mkv"), json.clone()]
        );
        assert_eq!(graph.freed_by(&order, 1), [json.as_path()]);
        insta::assert_snapshot!("chain-measured", render(&graph));

        let generated = compiled(measuring(track, MeasurementFor::Rpus));
        let order = generated.order().unwrap();
        let &[measure, generate, _, _] = order.as_slice() else {
            panic!("four steps, got {}", order.len());
        };
        // the measured L1 values give the generated shots their averages
        let measured = [
            json.clone(),
            PathBuf::from("out.mkv.remuxkit-tmp.0.level1.json"),
        ];
        assert_eq!(generated[measure].writes, measured);
        assert!(matches!(generated[generate].step, Step::Generate { .. }));
        assert_eq!(generated[generate].reads, measured);
        insta::assert_snapshot!("chain-generated-from-measurement", render(&generated));

        let both = compiled(measuring(track, MeasurementFor::Both));
        assert_eq!(
            measuring_steps(&both),
            [0],
            "the pass and generate read one measurement"
        );
        insta::assert_snapshot!("chain-measured-and-generated", render(&both));
    }

    #[test]
    fn a_measured_extraction_alone_reads_the_stream_once() {
        let probe = info(vec![hdr10(0)]);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        spec.transforms
            .push(measuring(track, MeasurementFor::Hdr10Plus));
        spec.extracts = vec![Extraction::hdr10plus(track, "in.hdr10plus.json")];
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));

        let order = graph.order().unwrap();
        let &[measure] = order.as_slice() else {
            panic!("the measurement alone, got {} steps", order.len());
        };
        assert_eq!(graph[measure].writes, paths(&["in.hdr10plus.json"]));
        insta::assert_snapshot!("chain-measured-only", render(&graph));

        // with RPUs generated from it, the pass writes the extraction
        spec.transforms = vec![measuring(track, MeasurementFor::Both)];
        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let last = &graph[*order.last().unwrap()];
        assert!(last.writes.contains(&PathBuf::from("in.hdr10plus.json")));
        assert_eq!(measuring_steps(&graph), [0]);
    }

    /// The writer of the output reads the measurement made before it: the
    /// mux, which runs ffmpeg in a job with an encode. The writer writes the
    /// HDR10+ it extracts
    #[test]
    fn the_writer_reads_the_measurement_made_before_it() {
        let mut probe = film();
        probe.tracks[0] = hdr10(0);
        probe = matroska_info(probe.tracks);
        let track = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(measuring(track, MeasurementFor::Both));
        spec.extracts
            .push(Extraction::hdr10plus(track, "in.hdr10plus.json"));
        let mut beside_an_encode = spec.clone();
        beside_an_encode
            .transforms
            .push(encoded(TrackRef::input(1), AudioCodec::Flac, None));

        let json = PathBuf::from("out.mkv.remuxkit-tmp.0.json");
        for (spec, writer) in [(&spec, "remuxkit"), (&beside_an_encode, "ffmpeg")] {
            let graph = compile(spec, &plan_context(&probe), graph::anchor(spec));
            let order = graph.order().unwrap();
            let &[measure, _, write] = order.as_slice() else {
                panic!("{writer}: three steps, got {}", order.len());
            };
            assert!(matches!(graph[measure].step, Step::MeasureHdr10Plus(_)));
            assert!(graph::engine(&graph[write].step).contains(writer));
            assert!(graph[write].reads.contains(&json), "{writer}");
            assert!(
                graph[write]
                    .writes
                    .contains(&PathBuf::from("in.hdr10plus.json")),
                "{writer}"
            );
        }
        let graph = compile(
            &beside_an_encode,
            &plan_context(&probe),
            graph::anchor(&beside_an_encode),
        );
        insta::assert_snapshot!("mux-measured-beside-an-encode", render(&graph));
    }

    /// The encode of `track` to `codec` at `bitrate_kbps`
    fn encoded(track: TrackRef, codec: AudioCodec, bitrate_kbps: Option<u32>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                sync: None,
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps,
                    downmix: None,
                }),
            }),
        }
    }

    #[test]
    fn the_mux_runs_the_encodes_of_the_input_s_tracks() {
        let probe = film();
        let context = plan_context(&probe);
        let compiled = |spec: &RemuxSpec| compile(spec, &context, graph::anchor(spec));
        let titled = |graph: &Graph| {
            let step = &graph[graph.order().unwrap()[0]].step;
            (step.info().title, graph::engine(step))
        };

        // a track replaced by its encode, which is also extracted
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms = vec![encoded(TrackRef::input(1), AudioCodec::Flac, None)];
        spec.extracts = vec![Extraction::track(TrackRef::input(1), "in.flac")];
        let graph = compiled(&spec);
        let order = graph.order().unwrap();
        assert_eq!(graph[order[0]].reads, paths(&["in.mkv"]));
        assert_eq!(graph[order[0]].writes, paths(&["out.mkv", "in.flac"]));
        assert_eq!(titled(&graph), ("encode".to_owned(), "remuxkit, ffmpeg"));
        insta::assert_snapshot!("mux-encode", render(&graph));

        // two tracks derived from one track share its ffmpeg
        let derived = [1, 2].map(|n| TrackRef::input(1).nth_derived(n));
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        for track in derived {
            spec.keep_derived(track, from_ref(&probe)).unwrap();
        }
        spec.transforms = vec![
            encoded(derived[0], AudioCodec::Ac3, Some(640)),
            encoded(derived[1], AudioCodec::Opus, Some(256)),
        ];
        insta::assert_snapshot!("mux-derived", render(&compiled(&spec)));

        // an encode that is only extracted is fed by the mux
        spec.select_tracks(&[0, 1, 2, 3].map(TrackRef::input))
            .unwrap();
        spec.transforms = vec![encoded(derived[0], AudioCodec::Ac3, Some(640))];
        spec.extracts = vec![Extraction::track(derived[0], "in.ac3")];
        insta::assert_snapshot!("mux-encode-extracted", render(&compiled(&spec)));

        // both kinds beside a conversion, each fed track with its ffmpeg
        let mut spec = film_to_81(&probe);
        spec.keep_derived(derived[0], from_ref(&probe)).unwrap();
        spec.transforms.extend([
            encoded(derived[0], AudioCodec::Ac3, Some(640)),
            encoded(TrackRef::input(2), AudioCodec::Flac, None),
        ]);
        let graph = compiled(&spec);
        assert_eq!(
            titled(&graph),
            ("convert".to_owned(), "remuxkit, dolby_vision, ffmpeg")
        );
        insta::assert_snapshot!("mux-encodes-and-conversion", render(&graph));
    }

    /// A new Matroska file of the input's tracks as they are is one step
    /// of the muxer, which reads the input and each attached file
    #[test]
    fn a_plain_remux_is_one_step_of_the_muxer_with_its_edits() {
        let mut probe = film();
        probe.tracks[2].common_mut().unwrap().uid = None;
        probe.attachments = vec![attachment(1), attachment(2)];
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[3, 0, 2].map(TrackRef::input)).unwrap();
        spec.title = Edit::Set("Film".to_owned());
        spec.tracks[0].forced = Some(true);
        spec.tracks[2].language = Some("de-AT".to_owned());
        spec.keep_chapters = false;
        spec.attachments = vec![
            AttachmentSelection::Keep(2),
            AttachmentSelection::Attach {
                path: "art/poster.png".into(),
                name: Some("cover.png".to_owned()),
            },
        ];

        let graph = compile(&spec, &plan_context(&probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let &[mux] = order.as_slice() else {
            panic!("one step, got {}", order.len());
        };
        assert_eq!(graph[mux].reads, paths(&["in.mkv", "art/poster.png"]));
        assert_eq!(graph[mux].writes, paths(&["out.mkv"]));
        assert_eq!(graph::step_label(&graph[mux].step), "remux (remuxkit)");
        insta::assert_snapshot!("mux-edits", render(&graph));
    }

    /// A job the copy can write converts the video beside an encode. A job
    /// that breaks one of the copy's conditions is the mux's all the same,
    /// one step that converts and encodes. An MP4 input, and an extra of a
    /// kind the muxer does not read, keep the job on mkvmerge's route. A job
    /// that drops the converted track and extracts its RPUs leaves the
    /// encode with the mux, and the RPUs with a pass of their own
    #[test]
    fn each_shape_the_copy_refuses_is_the_muxs_where_the_muxer_reads_its_files() {
        let probe = film();
        let changed = |change: &dyn Fn(&mut MediaInfo)| {
            let mut probe = film();
            change(&mut probe);
            probe
        };
        let beside_an_encode =
            |probe: &MediaInfo| film_to_81_beside_an_encode(probe, TrackRef::input(2));
        let edited = |edit: &dyn Fn(&mut RemuxSpec)| {
            let mut spec = beside_an_encode(&probe);
            edit(&mut spec);
            spec
        };
        let extra = info(vec![audio(0)]);
        let with_extra = || PlanContext {
            sources: vec![probe.clone(), extra.clone()],
            ..PlanContext::default()
        };
        let synced = TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Audio(AudioIntents {
                sync: Some(TrackSync {
                    shift_ms: 40,
                    stretch: None,
                }),
                encode: None,
            }),
        };
        let mp4 = changed(&|p| p.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned()));
        let unnamed = changed(&|p| p.tracks[3].common_mut().unwrap().uid = None);
        // the UID of track 1
        let shared = changed(&|p| p.tracks[3].common_mut().unwrap().uid = Some(102));

        let cases = [
            (
                "a job the copy can write",
                beside_an_encode(&probe),
                plan_context(&probe),
            ),
            (
                "a WebM output",
                edited(&|s| s.destination = Destination::new_file("out.webm")),
                plan_context(&probe),
            ),
            ("an MP4 input", beside_an_encode(&mp4), plan_context(&mp4)),
            (
                "a track of an extra",
                edited(&|s| {
                    s.extras.push("extra.mkv".into());
                    s.tracks
                        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());
                }),
                with_extra(),
            ),
            (
                "a track without a UID",
                beside_an_encode(&unnamed),
                plan_context(&unnamed),
            ),
            (
                "two tracks with one UID",
                beside_an_encode(&shared),
                plan_context(&shared),
            ),
            (
                "a synced audio track",
                edited(&|s| s.transforms.push(synced.clone())),
                plan_context(&probe),
            ),
            (
                "the converted track dropped, its RPUs extracted",
                edited(&|s| {
                    s.select_tracks(&[1, 2].map(TrackRef::input)).unwrap();
                    s.extracts
                        .push(Extraction::rpu(TrackRef::input(0), "in.rpu.bin"));
                }),
                plan_context(&probe),
            ),
            (
                "the converted track extracted",
                edited(&|s| {
                    s.extracts
                        .push(Extraction::track(TrackRef::input(0), "video.hevc"))
                }),
                plan_context(&probe),
            ),
            (
                "an encoded track, synced",
                edited(&|s| {
                    let mut flac = encoded(TrackRef::input(1), AudioCodec::Flac, None);
                    flac.intents = flac.intents.with_sync(synced.intents.sync());
                    s.transforms.push(flac);
                }),
                plan_context(&probe),
            ),
            (
                "a track of an extra encoded into a file",
                edited(&|s| {
                    let borrowed = TrackRef::new(1, 0);
                    s.extras.push("extra.mkv".into());
                    s.transforms.push(encoded(borrowed, AudioCodec::Flac, None));
                    s.extracts.push(Extraction::track(borrowed, "extra.flac"));
                }),
                with_extra(),
            ),
        ];

        let mut out = String::new();
        for (reason, spec, context) in cases {
            let graph = compile(&spec, &context, graph::anchor(&spec));
            let steps: Vec<String> = (graph.order().unwrap().into_iter())
                .map(|ix| graph::step_label(&graph[ix].step))
                .collect();
            out.push_str(&format!("{reason}: {}\n", steps.join(", ")));
        }
        insta::assert_snapshot!("mux-shapes-the-copy-refuses", out);
    }
}
