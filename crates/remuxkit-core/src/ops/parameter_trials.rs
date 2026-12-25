use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::encode::Encodes;
use super::mux_encodes::as_the_mux_feeds;
use super::transform;
use crate::backends::ffmpeg::{self, EncodedTrack, ParameterTrial, TriedEncode, TriedOutput};
use crate::bulk::RowFormat;
use crate::error::Error;
use crate::job::JobError;
use crate::plan::PlanContext;
use crate::spec::{EncoderSettings, RemuxSpec, TrackRef, VideoEncode, VideoEncoder};
use crate::tools::Tools;

/// The trial of the parameters of one track's encode
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriedTrack {
    pub track: TrackRef,
    /// The encoder as a message names it: `x265`, `NVENC`
    pub encoder: &'static str,
    pub trial: ParameterTrial,
}

impl TriedTrack {
    /// The error of a job whose trial of the track was refused. `None` for
    /// a trial that passed
    pub fn refusal(&self) -> Option<JobError> {
        match &self.trial {
            ParameterTrial::Refused { reasons } => Some(JobError::ParameterTrial {
                track: self.track,
                encoder: self.encoder,
                reasons: reasons.clone(),
            }),
            ParameterTrial::Passed { .. } => None,
        }
    }

    /// What the encoder said of the parameters as it took them, a line
    /// for each: `x265 on video #0: --rd-refine disabled, requires RD
    /// level > 4 and adaptive quant`. Empty for a trial that was refused
    pub fn notes(&self) -> Vec<String> {
        let ParameterTrial::Passed { notes } = &self.trial else {
            return Vec::new();
        };
        let TriedTrack { track, encoder, .. } = self;

        (notes.iter())
            .map(|note| format!("{encoder} on video #{track}: {note}"))
            .collect()
    }
}

/// What `try_parameters` tries for a spec: each encode whose parameters a
/// line gives, as the job runs it, and the GPU each of their encoders runs
/// on. The result of a trial holds for every spec whose `TriedParameters`
/// equal the ones tried. A front end keeps a result by them, and tries
/// again only when they change
#[derive(Debug, Clone, PartialEq)]
pub struct TriedParameters {
    encodes: Vec<TriedEncode>,
    gpus: BTreeMap<VideoEncoder, String>,
}

impl TriedParameters {
    /// What a trial of `spec` tries. `context` holds the probe of each
    /// source. `tools` names the GPU of each encoder
    pub fn of(tools: &Tools, spec: &RemuxSpec, context: &PlanContext) -> TriedParameters {
        let encodes = tried_encodes(spec, context);
        let tried =
            |encoder: &VideoEncoder| (encodes.iter()).any(|tried| tried.encode.encoder == *encoder);
        let gpus = (tools.encode_gpus.iter())
            .filter(|(encoder, _)| tried(encoder))
            .map(|(encoder, gpu)| (*encoder, gpu.clone()))
            .collect();

        TriedParameters { encodes, gpus }
    }

    /// Whether a trial of `other` tells what one of these would: the same
    /// lines of the same encoders, for tracks of the same codec, size class,
    /// HDR format and pixel format. What a trial finds is mostly about the
    /// parameters, and hardly about the one picture. A profile takes some
    /// pixel formats and no others
    pub fn is_like(&self, other: &TriedParameters) -> bool {
        let is_like = |(tried, other): (&TriedEncode, &TriedEncode)| {
            let any_crop = VideoEncode {
                crop: None,
                ..tried.encode.clone()
            };
            let picture = |tried: &TriedEncode| {
                let source = &tried.source;
                (RowFormat::of_video(source), source.pix_fmt.clone())
            };

            any_crop
                == VideoEncode {
                    crop: None,
                    ..other.encode.clone()
                }
                && picture(tried) == picture(other)
        };

        self.gpus == other.gpus
            && self.encodes.len() == other.encodes.len()
            && self.encodes.iter().zip(&other.encodes).all(is_like)
    }

    /// What `tried`, the result of a trial of `other`, says of the encodes
    /// of these, which are like those of `other` (`is_like`)
    pub fn take_result(&self, other: &TriedParameters, tried: &[TriedTrack]) -> Vec<TriedTrack> {
        let pairs = self.encodes.iter().zip(&other.encodes);
        let result = pairs.filter_map(|(own, other)| {
            let tried = tried.iter().find(|tried| tried.track == other.track)?;
            Some(TriedTrack {
                track: own.track,
                ..tried.clone()
            })
        });

        result.collect()
    }

    /// Whether no encode has a line to try
    pub fn is_empty(&self) -> bool {
        self.encodes.is_empty()
    }
}

/// Each encode of `spec` whose parameters a line gives, as the job runs
/// it. `context` holds the probe of each source. A track that is kept and
/// extracted is encoded once
pub(crate) fn tried_encodes(spec: &RemuxSpec, context: &PlanContext) -> Vec<TriedEncode> {
    let context = &*as_the_mux_feeds(spec, context);
    let mut tried: Vec<TriedEncode> = Vec::new();
    for (source, probe) in context.sources.iter().enumerate() {
        let Encodes { kept, extracted } = Encodes::of(spec, probe, source);
        let extracted = (extracted.into_iter()).map(|(_, track, made)| (track, made));
        for (track, made) in kept.into_iter().chain(extracted) {
            let EncodedTrack::Video {
                encode,
                source,
                written_hdr10,
                ..
            } = made
            else {
                continue;
            };

            tried.push(TriedEncode {
                track,
                encode,
                source: source.clone(),
                output: TriedOutput::Container { written_hdr10 },
            });
        }
    }

    let chains = transform::chains(spec, context);
    let bakes = (chains.iter()).filter_map(|chain| Some(chain.bake.as_ref()?.tried(chain.track)));
    tried.extend(bakes);

    let mut seen: Vec<TrackRef> = Vec::new();
    tried.retain(|tried| {
        let given_by_a_line = matches!(tried.encode.settings, EncoderSettings::Expert { .. });
        let first = !seen.contains(&tried.track);
        seen.push(tried.track);

        given_by_a_line && first
    });
    // the name of a saved set is no part of what the encoder is tried with
    for tried in &mut tried {
        tried.encode.settings.set_saved_set(None);
    }

    tried
}

/// Sets its flag when it is dropped
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// Tries the parameters of each encode of `spec` that a line gives: the
/// real encoder opens with them and encodes two frames. `context` holds
/// the probe of each source. A GPU encoder runs on the GPU
/// `Tools::encode_gpus` names for it. Empty for a spec without such an
/// encode. The trials run one after another, off the async threads.
/// Dropping the future stops the trial that runs.
///
/// Fails with `JobError::EncodeGpu` when no GPU encodes a track's codec
pub async fn try_parameters(
    tools: &Tools,
    spec: &RemuxSpec,
    context: &PlanContext,
) -> Result<Vec<TriedTrack>, Error> {
    let encodes = tried_encodes(spec, context);
    if encodes.is_empty() {
        return Ok(Vec::new());
    }

    let tools = tools.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let _stops_the_trial = StopOnDrop(Arc::clone(&stop));
    let trying = tokio::task::spawn_blocking(move || {
        let try_one = |tried: &TriedEncode| {
            let trial = ffmpeg::try_encode(&tools.ffmpeg, &tools.encode_gpus, tried, &stop)?;
            let VideoEncode { encoder, codec, .. } = tried.encode;

            Ok(TriedTrack {
                track: tried.track,
                encoder: encoder.codec_encoder_name(codec),
                trial,
            })
        };

        encodes.iter().map(try_one).collect()
    });
    // the trials return nothing only when one panicked
    let tried: Result<Vec<TriedTrack>, JobError> = trying.await.unwrap_or_else(|_| {
        Err(JobError::Encode {
            errors: vec!["the trial of the encoder's parameters panicked".to_owned()],
        })
    });

    tried.map_err(Error::Job)
}
