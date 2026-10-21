mod carry;
mod convert;
mod display_order;
mod extract;
mod files;
mod generate;
mod inject;
mod matroska;
mod probe;
mod record;
mod rewrite;
mod rpu;
mod sei;
mod sps;
mod writer;

use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[cfg(test)]
pub(crate) use carry::carry_tests::write_real_source;
pub(crate) use carry::{Carry, GpuStreamPass, SplicedCarry, SplicedGpuStreamPatch};
pub(crate) use display_order::is_irap;
pub(crate) use files::{Hdr10PlusJsonWriter, MeasuredLevel1, write_measured_level1};
pub use files::{hdr10plus_file, rpu_file};
pub(crate) use generate::{Generate, ShotPeakSource};
pub(crate) use matroska::Source;
pub(crate) use probe::first_rpu;
pub(crate) use record::frame_nanos;
pub(crate) use record::{carried_mappings, mapping_edits};
pub(crate) use rewrite::Conversions;
pub(crate) use rpu::PictureChange;
pub(crate) use rpu::rpu_info;
pub(crate) use writer::START_CODE;
use writer::{AnnexBWriter, NalWriter};

use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::probe::ContainerInfo;
use crate::spec::{DolbyVision, Hdr10Plus};

/// The engine word on the step and the rail
pub(crate) const ENGINE: &str = "dolby_vision";

/// Bytes per read and per write
const CHUNK: usize = 100_000;

/// The bytes of one NAL unit, without a start code or length
pub type Nal<'a> = &'a [u8];

/// One NAL unit held on its own, where `Nal` borrows one
pub type NalBuf = Vec<u8>;

/// The NAL units of one access unit, in order
pub type Unit<'a> = &'a [Nal<'a>];

/// NAL units in Annex B form, each behind a start code
// only the tests use it at the moment
#[allow(dead_code)]
pub type Stream<'a> = &'a [u8];

/// A `Stream` held on its own
pub type StreamBuf = Vec<u8>;

/// The body of one frame's metadata: an RPU after its NAL header, as RPU
/// files carry it, or an SEI message's payload without prevention bytes
pub type Payload<'a> = &'a [u8];

/// A `Payload` held on its own
pub type PayloadBuf = Vec<u8>;

/// How the HEVC stream is stored
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StreamFormat {
    /// A bare Annex B stream
    Raw,
    Matroska,
}

impl StreamFormat {
    /// The format of a source the pass can read
    pub(crate) fn of(container: &ContainerInfo) -> Option<StreamFormat> {
        if container.is_hevc_stream() {
            Some(StreamFormat::Raw)
        } else if container.is_matroska() {
            Some(StreamFormat::Matroska)
        } else {
            None
        }
    }
}

/// What one pass does to the stream, from the intents
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Conversion {
    pub(crate) input: PathBuf,
    pub(crate) format: StreamFormat,
    /// The Matroska track number, `None` for a bare stream
    pub(crate) track: Option<u64>,
    /// `None` when the pass writes only the metadata files
    pub(crate) output: Option<PathBuf>,
    pub(crate) dolby_vision: Option<DolbyVision>,
    pub(crate) hdr10plus: Option<Hdr10Plus>,
    /// The RPU file written in place of the track's RPUs. The track's
    /// enhancement layer is dropped too
    pub(crate) rpu_in: Option<PathBuf>,
    /// The HDR10+ JSON written in place of the track's metadata
    pub(crate) hdr10plus_in: Option<PathBuf>,
    pub(crate) rpu_out: Option<PathBuf>,
    pub(crate) hdr10plus_out: Option<PathBuf>,
    /// The RPU file made from the HDR10+ metadata, for the pass that reads
    /// it as `rpu_in`
    pub(crate) generate: Option<Generate>,
    /// Whether the pass only adds metadata the track lacks: RPUs to a track
    /// without them, or HDR10+ to one without it
    pub(crate) injects: bool,
}

/// Why a pass stopped short
#[derive(Debug)]
pub(crate) enum Failure {
    Cancelled,
    Io(io::Error),
    /// The reason a pass or a copy cannot go on. It is shown as the job's
    /// error
    Stream(String),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Failure {
        Failure::Io(error)
    }
}

impl From<crate::matroska::Error> for Failure {
    fn from(error: crate::matroska::Error) -> Failure {
        match error {
            crate::matroska::Error::Io(error) => Failure::Io(error),
            crate::matroska::Error::Format(reason) => Failure::Stream(reason),
        }
    }
}

impl Conversion {
    /// The pass this conversion asks for, writing into `out`. `injection`
    /// holds the metadata files the pass writes
    fn pass<W: NalWriter>(&self, out: W, injection: Option<inject::Injection>) -> convert::Pass<W> {
        let extracts = extract::Extracts::new(
            self.rpu_out.clone(),
            self.hdr10plus_out.clone(),
            self.generate.clone(),
        );

        convert::Pass::new(out, self.dolby_vision.as_ref(), self.hdr10plus.as_ref())
            .extracting(extracts)
            .injecting(injection)
    }

    /// Whether the pass uses the track's own RPUs, so the track must have
    /// them
    fn requires_rpus(&self) -> bool {
        self.dolby_vision.is_some() && self.rpu_in.is_none()
    }
}

/// Fails when a pass that used the track's own RPUs found none.
/// `required` says whether it used them, and `summary` what it counted
fn require_rpus(required: bool, summary: &convert::Summary) -> Result<(), Failure> {
    if required && summary.rpus == 0 {
        return Err(Failure::Stream("the stream carries no RPU".to_owned()));
    }

    Ok(())
}

/// `1 entry`, `2 entries`
fn plural(count: u64, (one, many): (&str, &str)) -> String {
    match count {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// Progress as the share of the bytes, reported in half-percent steps
pub(crate) struct Progress<'a> {
    len: u64,
    reported: u32,
    sink: &'a mut dyn FnMut(f32),
}

impl<'a> Progress<'a> {
    pub(crate) fn new(len: u64, sink: &'a mut dyn FnMut(f32)) -> Progress<'a> {
        Progress {
            len,
            reported: u32::MAX,
            sink,
        }
    }

    pub(crate) fn at(&mut self, bytes: u64) {
        let share = if self.len == 0 {
            1.0
        } else {
            (bytes as f64 / self.len as f64).min(1.0) as f32
        };
        let step = (share * 200.0) as u32;
        if step != self.reported {
            self.reported = step;
            (self.sink)(share);
        }
    }
}

/// The pass `conversion` asks for. Blocks until the output is written.
/// `cancel` is read once per chunk
pub(crate) fn convert(
    conversion: &Conversion,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<convert::Summary, Failure> {
    // read before the output is created, since a file may not match
    let injection = inject::Injection::read(
        conversion.rpu_in.as_deref(),
        conversion.hdr10plus_in.as_deref(),
    )?;
    let out: Box<dyn io::Write> = match &conversion.output {
        Some(path) => Box::new(BufWriter::with_capacity(CHUNK, File::create(path)?)),
        None => Box::new(io::sink()),
    };
    let pass = conversion.pass(AnnexBWriter(out), injection);
    let (summary, out) = match conversion.format {
        StreamFormat::Raw => convert::stream(&conversion.input, pass, progress, cancel),
        StreamFormat::Matroska => {
            matroska::matroska(&conversion.input, conversion.track, pass, progress, cancel)
        }
    }?;
    out.finish()?;
    require_rpus(conversion.requires_rpus(), &summary)?;

    Ok(summary)
}

/// `convert` as a job's work
pub(crate) fn run(conversion: &Conversion, sink: &Sink) -> Result<JobOutcome, JobError> {
    match convert(conversion, &mut |p| sink.progress(p), sink.cancel()) {
        Ok(summary) => Ok(job_outcome(summary_warnings(&summary), sink)),
        Err(failure) => Err(job_error(failure, sink)),
    }
}

/// `carry::carry` as a job's work
pub(crate) fn run_carry(carry: &Carry, sink: &Sink) -> Result<JobOutcome, JobError> {
    match carry::carry(carry, &mut |p| sink.progress(p), sink.cancel()) {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
        Err(failure) => Err(job_error(failure, sink)),
    }
}

/// `carry::patch_gpu_stream` as a job's work
pub(crate) fn run_patch_gpu_stream(
    pass: &GpuStreamPass,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    match carry::patch_gpu_stream(pass, &mut |p| sink.progress(p), sink.cancel()) {
        Ok(()) => Ok(JobOutcome::Success),
        Err(failure) => Err(job_error(failure, sink)),
    }
}

/// `Generate::write_from_json` as a job's work
pub(crate) fn run_generate(
    json: &Path,
    generate: &Generate,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    match generate.write_from_json(json, &mut |p| sink.progress(p), sink.cancel()) {
        Ok(()) => Ok(JobOutcome::Success),
        Err(failure) => Err(job_error(failure, sink)),
    }
}

/// Success, with `warnings` sent as the job's warnings
pub(crate) fn job_outcome(warnings: Vec<String>, sink: &Sink) -> JobOutcome {
    if warnings.is_empty() {
        return JobOutcome::Success;
    }

    for warning in warnings {
        sink.warning(warning);
    }

    JobOutcome::SuccessWithWarnings
}

/// A warning for each thing a pass counted
fn summary_warnings(summary: &convert::Summary) -> Vec<String> {
    let counted = [
        (summary.duplicates, "duplicate RPUs dropped"),
        (summary.unread_seis, "unreadable SEI NALs kept"),
    ];
    let repeated = [
        (&summary.repeated.rpus, "an RPU"),
        (&summary.repeated.hdr10plus, "HDR10+ metadata"),
    ];
    let counted = (counted.into_iter())
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"));
    let repeated = (repeated.into_iter())
        .filter(|(frames, _)| !frames.is_empty())
        .map(|(frames, what)| repeated_warning(frames, what));

    counted.chain(repeated).collect()
}

/// The job error of `failure`. A stream failure is also reported as the
/// job's error event
pub(crate) fn job_error(failure: Failure, sink: &Sink) -> JobError {
    match failure {
        Failure::Cancelled => JobError::Cancelled,
        Failure::Io(error) => JobError::ConversionIo(error),
        Failure::Stream(message) => {
            sink.error(message.clone());
            JobError::Conversion {
                errors: vec![message],
            }
        }
    }
}

/// `2 frames without an RPU get a copy of the previous frame's: 2875,
/// 2876`. The copy is the pass's, the stream has none there. At most ten
/// frame numbers are listed
fn repeated_warning(frames: &[u64], what: &str) -> String {
    let (subject, get) = match frames.len() {
        1 => ("1 frame".to_owned(), "gets"),
        n => (format!("{n} frames"), "get"),
    };
    let mut listed: Vec<String> = frames.iter().take(10).map(u64::to_string).collect();
    if frames.len() > 10 {
        listed.push("…".to_owned());
    }

    format!(
        "{subject} without {what} {get} a copy of the previous frame's: {}",
        listed.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::DvTarget;
    use crate::testing::{Unit, annex_b, matroska_hevc, nals, rpu_nal};

    #[test]
    fn progress_steps_by_half_a_percent_and_ends_at_one() {
        let mut seen = Vec::new();
        let mut sink = |p| seen.push(p);
        let mut progress = Progress::new(1000, &mut sink);
        for bytes in [0, 1, 4, 5, 6, 500, 999, 1000, 1000] {
            progress.at(bytes);
        }
        assert_eq!(seen, [0.0, 0.005, 0.5, 0.999, 1.0]);

        let mut seen = Vec::new();
        let mut sink = |p| seen.push(p);
        Progress::new(0, &mut sink).at(0);
        assert_eq!(seen, [1.0], "an empty file is done at once");
    }

    #[test]
    fn a_conversion_writes_its_output_and_a_stream_without_rpus_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let rpu = rpu_nal("transformers");
        let idr: Nal = &[0x26, 0x01, 0xAF];
        let input = dir.path().join("in.hevc");
        std::fs::write(&input, annex_b(&[idr, &rpu, &[0x7E, 0x01, 0xAA]])).unwrap();
        let conversion = Conversion {
            input: input.clone(),
            format: StreamFormat::Raw,
            track: None,
            output: Some(dir.path().join("out.hevc")),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            rpu_in: None,
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
            injects: false,
        };

        convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let out = std::fs::read(conversion.output.as_ref().unwrap()).unwrap();
        assert_eq!(nals(&out).len(), 2);
        assert_eq!(rpu_info(nals(&out)[1]).unwrap().profile, 8);

        std::fs::write(&input, annex_b(&[idr, idr])).unwrap();
        let failed = convert(&conversion, &mut |_| {}, &AtomicBool::new(false));
        assert!(
            matches!(failed, Err(Failure::Stream(ref m)) if m.contains("no RPU")),
            "got: {failed:?}"
        );
        assert!(StreamFormat::of(&ContainerInfo::default()).is_none());
    }

    #[test]
    fn a_matroska_track_is_converted_with_the_records_sets_behind_its_delimiter() {
        let dir = tempfile::tempdir().unwrap();
        let rpu = rpu_nal("transformers");
        let aud: Nal = &[0x46, 0x01, 0x50];
        let vps: Nal = &[0x40, 0x01, 0x0C];
        let sps: Nal = &[0x42, 0x01, 0x01];
        let pps: Nal = &[0x44, 0x01, 0xC0];
        let idr: Nal = &[0x26, 0x01, 0xAF];
        let trail: Nal = &[0x02, 0x01, 0xD0];
        let el: Nal = &[0x7E, 0x01, 0xAA];
        let input = dir.path().join("in.mkv");
        let blocks: &[Unit] = &[&[aud, idr, &rpu, el], &[aud, trail, &rpu, el]];
        std::fs::write(&input, matroska_hevc(&[vps, sps, pps], blocks)).unwrap();
        let conversion = Conversion {
            input: input.clone(),
            format: StreamFormat::Matroska,
            track: Some(1),
            output: Some(dir.path().join("out.hevc")),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            rpu_in: None,
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
            injects: false,
        };

        let mut seen = Vec::new();
        let summary = convert(&conversion, &mut |p| seen.push(p), &AtomicBool::new(false)).unwrap();
        assert_eq!(summary.rpus, 2);
        let out = std::fs::read(conversion.output.as_ref().unwrap()).unwrap();
        let kinds: Vec<u8> = nals(&out).iter().map(|n| n[0] >> 1).collect();
        assert_eq!(
            kinds,
            [35, 32, 33, 34, 19, 62, 35, 1, 62],
            "the sets follow the first delimiter, the layer is gone"
        );
        assert_eq!(rpu_info(nals(&out)[5]).unwrap().profile, 8);
        assert_eq!(seen.last(), Some(&1.0));

        // a first block with its own parameter sets gets nothing added
        let blocks: &[Unit] = &[&[vps, sps, pps, idr, &rpu, el]];
        std::fs::write(&input, matroska_hevc(&[vps, sps, pps], blocks)).unwrap();
        convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let out = std::fs::read(conversion.output.as_ref().unwrap()).unwrap();
        assert_eq!(nals(&out).len(), 5);
    }

    /// Set `REMUXKIT_DV_CLIP` to a profile 7 Matroska file to compare the
    /// pass with dovi_tool in `tools/` byte for byte
    #[test]
    fn the_pass_writes_the_bytes_dovi_tool_writes() {
        let Ok(clip) = std::env::var("REMUXKIT_DV_CLIP") else {
            return;
        };
        let tool = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools")
            .join(format!("dovi_tool{}", std::env::consts::EXE_SUFFIX));
        if !tool.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let reference = dir.path().join("reference.hevc");
        let status = std::process::Command::new(&tool)
            .args(["-m", "2", "convert", "--discard", "-i"])
            .arg(&clip)
            .arg("-o")
            .arg(&reference)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "dovi_tool failed on {clip}");

        let conversion = Conversion {
            input: clip.into(),
            format: StreamFormat::Matroska,
            track: None,
            output: Some(dir.path().join("ours.hevc")),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            rpu_in: None,
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
            injects: false,
        };
        convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let ours = std::fs::read(conversion.output.as_ref().unwrap()).unwrap();
        let theirs = std::fs::read(&reference).unwrap();
        assert_eq!(ours.len(), theirs.len(), "the lengths differ");
        assert!(ours == theirs, "the bytes differ");
    }

    #[test]
    fn the_warning_names_the_frames_that_repeat() {
        assert_eq!(
            repeated_warning(&[2875, 2876], "an RPU"),
            "2 frames without an RPU get a copy of the previous frame's: 2875, 2876"
        );
        assert_eq!(
            repeated_warning(&[7], "HDR10+ metadata"),
            "1 frame without HDR10+ metadata gets a copy of the previous frame's: 7"
        );
        let many: Vec<u64> = (0..12).collect();
        assert!(repeated_warning(&many, "an RPU").ends_with("8, 9, …"));
    }
}
