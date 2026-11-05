#[cfg(test)]
mod av1_output_tests;
mod bare_hevc;
mod carry;
mod convert;
#[cfg(test)]
mod convert_av1_tests;
mod display_order;
mod extract;
#[cfg(test)]
mod extract_av1_tests;
mod files;
mod generate;
mod inject;
mod ivf;
mod matroska;
mod mp4_source;
#[cfg(test)]
mod mp4_source_tests;
mod obu;
#[cfg(test)]
mod obu_static_hdr10_tests;
#[cfg(test)]
mod obu_tests;
mod probe;
mod record;
mod rewrite;
#[cfg(test)]
mod rewrite_av1_tests;
mod rpu;
mod sei;
mod sequence_facts;
mod source;
mod sps;
mod t35;
mod writer;

use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[cfg(test)]
pub(crate) use carry::carry_tests::write_real_source;
pub(crate) use carry::{Carry, GpuStreamPass, SplicedCarry, SplicedGpuStreamPatch};
pub(crate) use display_order::{is_irap, nal_type};
pub(crate) use files::{Hdr10PlusJsonWriter, MeasuredLevel1, write_measured_level1};
pub use files::{hdr10plus_file, rpu_file};
pub(crate) use generate::{Generate, ShotPeakSource};
#[cfg(test)]
pub(crate) use ivf::IvfWriter;
pub(crate) use ivf::{
    EmptySteps, IvfHeader, IvfReader, empty_steps, ivf_file_header, ivf_frame_times,
    most_empty_steps_at_a_frame_rate, retime_ivf_frames, whole_ivf_frame_times,
};
use ivf::{IvfUnitWriter, ivf_file, ivf_picture, write_ivf_timestamps};
pub(crate) use matroska::{Av1TrackStart, Record, length_prefixed_units, read_av1_track_start};
pub(crate) use obu::{
    Av1c, METADATA_TYPE_HDR_CLL, METADATA_TYPE_HDR_MDCV, TEMPORAL_DELIMITER, TypedMetadata,
    av1c_without_dynamic_metadata, is_scalable_unit, obus, starts_with_temporal_delimiter,
};
#[cfg(test)]
pub(crate) use obu::{
    DynamicMetadata, MetadataEdit, SequenceHeader, UnitEdits, metadata_obu, rewrite_metadata,
    shown_frame, shown_frame_metadata_start, static_hdr10_obus,
};
#[cfg(test)]
pub(crate) use obu_static_hdr10_tests::assert_static_hdr10_in_key_units;
#[cfg(test)]
pub(crate) use obu_tests::{av1c, delimiter, hidden, scalable_shown, show_existing, shown, unit};
pub(crate) use probe::{HevcStart, av1_unit_rpu, hevc_start_of_record, hevc_track_start};
pub(crate) use record::{
    carried_mappings, mapping_edits, recorded_profile, written_record_profile,
};
pub(crate) use record::{frame_nanos, frame_rate_fraction};
pub(crate) use rewrite::Conversions;
pub(crate) use rpu::PictureChange;
pub(crate) use rpu::rpu_info;
#[cfg(test)]
pub(crate) use sei::static_hdr10_nals;
pub(crate) use sequence_facts::sequence_facts;
pub(crate) use source::{Av1Source, Source};
#[cfg(test)]
pub(crate) use sps::tests::AMF_SPS;
#[cfg(test)]
pub(crate) use t35::{Av1RpuSize, from_hdr10plus_sei, from_rpu_nal, to_rpu_nal};
pub(crate) use writer::START_CODE;
use writer::{AnnexBWriter, UnitSink, UnitTime, UnitWriter};

use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::matroska::{CodecPrivateEdit, MappingEdits};
use crate::probe::ContainerInfo;
use crate::spec::{DolbyVision, Hdr10Plus};

/// The engine word on the step and the rail
pub(crate) const ENGINE: &str = "dolby_vision";

/// Bytes per read and per write
const CHUNK: usize = 100_000;

/// The NAL header of an RPU: type 62, layer 0, temporal id 0. An RPU file
/// leaves it out
pub(crate) const RPU_NAL_HEADER: [u8; 2] = [0x7C, 0x01];

/// The header of a type 63 unit that wraps a unit of the enhancement
/// layer: type 63, layer 0, temporal id 0
pub(crate) const EL_WRAPPER: [u8; 2] = [0x7E, 0x01];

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

/// The bytes of one AV1 OBU, from its header on
pub type Obu<'a> = &'a [u8];

/// An `Obu` held on its own
pub type ObuBuf = Vec<u8>;

/// The OBUs of one AV1 temporal unit, in order: a Matroska frame, or the
/// data of an IVF frame
pub type TemporalUnit<'a> = &'a [u8];

/// A `TemporalUnit` held on its own
pub type TemporalUnitBuf = Vec<u8>;

/// The OBUs of an av1C after its four bytes of fields, in order. They hold
/// for the whole sequence
pub type ConfigObus<'a> = &'a [u8];

/// The metadata of one AV1 metadata OBU after its `metadata_type`, its
/// trailing bits included
pub type ObuMetadata<'a> = &'a [u8];

/// An `ObuMetadata` held on its own
pub type ObuMetadataBuf = Vec<u8>;

/// An ITU-T T.35 payload from its country code on. An AV1 metadata OBU
/// carries it between its metadata type and its trailing byte
pub type T35<'a> = &'a [u8];

/// A `T35` held on its own
pub type T35Buf = Vec<u8>;

/// How the video stream is stored
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StreamFormat {
    /// A bare HEVC stream in Annex B
    Raw,
    Matroska,
    /// A bare AV1 stream in IVF
    Ivf,
    /// An MP4 or a QuickTime file, read by remuxkit's MP4 reader. A pass
    /// reads it and writes no file of it
    Mp4,
}

impl StreamFormat {
    /// The extension of a file of the format
    pub(crate) fn extension(self) -> &'static str {
        match self {
            StreamFormat::Raw => "hevc",
            StreamFormat::Matroska => "mkv",
            StreamFormat::Ivf => "ivf",
            StreamFormat::Mp4 => "mp4",
        }
    }

    /// The name ffprobe gives a file of the format
    pub(crate) fn probe_format(self) -> &'static str {
        match self {
            StreamFormat::Raw => "hevc",
            StreamFormat::Matroska => "matroska,webm",
            StreamFormat::Ivf => "ivf",
            StreamFormat::Mp4 => "mov,mp4,m4a,3gp,3g2,mj2",
        }
    }

    /// The format of `container`. `None` for a file that is neither a bare
    /// stream, Matroska nor MP4
    pub(crate) fn of(container: &ContainerInfo) -> Option<StreamFormat> {
        if container.is_hevc_stream() {
            Some(StreamFormat::Raw)
        } else if container.is_matroska() {
            Some(StreamFormat::Matroska)
        } else if container.is_ivf() {
            Some(StreamFormat::Ivf)
        } else if container.is_mp4() {
            Some(StreamFormat::Mp4)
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
    /// The Matroska track number or the MP4 track_ID. `None` for a bare
    /// stream
    pub(crate) track: Option<u64>,
    /// The nanoseconds added to the times of an MP4 track's blocks after
    /// its edit list: the job's move of the file's tracks. 0 for a file of
    /// another format
    pub(crate) moved_nanos: i64,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// `None` when the pass writes only the metadata files
    pub(crate) output: Option<PathBuf>,
    /// How the output is stored: a bare HEVC stream, a Matroska copy of an
    /// AV1 track for mkvmerge, or IVF. Unread without an output
    pub(crate) output_format: StreamFormat,
    /// What the pass makes of the block addition mappings of the track's
    /// entry, where a Matroska copy writes it
    pub(crate) mappings: MappingEdits,
    /// The track's frame rate, as `frame_rate_fraction` gives it. IVF from
    /// an AV1 track of a Matroska file names a rate its frames lie on, and
    /// tries this one first
    pub(crate) frame_rate: Option<(u32, u32)>,
    /// The track's picture size, as the probe reads it from the stream. IVF
    /// from an AV1 track of a Matroska file names it in its header, and
    /// verify checks that header against the probe
    pub(crate) picture: Option<(u32, u32)>,
    /// The IVF file that mkvmerge muxed the Matroska input from
    pub(crate) muxed_ivf: Option<MuxedIvf>,
    /// The file of the frames' times that the pass writes beside the bare
    /// stream of an MP4 track, for mkvmerge. Without the file, mkvmerge
    /// counts a bare stream's frames at one rate
    pub(crate) timestamps: Option<PathBuf>,
    /// The track's own extraction, which the pass writes as IVF out of its
    /// Matroska copy. It is the IVF the pass writes of the track extracted
    /// alone
    pub(crate) extraction: Option<PathBuf>,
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

/// The IVF file that mkvmerge muxed a pass's Matroska input from. mkvmerge
/// numbers the AV1 frames of IVF at one rate, and leaves out their own
/// times
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MuxedIvf {
    pub(crate) ivf: PathBuf,
    /// The file of the IVF frames' times, which the pass writes for the
    /// remux
    pub(crate) timestamps: PathBuf,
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
    /// holds the metadata files the pass writes. A pass without an intent
    /// and without metadata files copies each AV1 unit as it is. It writes a
    /// kept IVF file's track for its times, its av1C and its record alone
    fn pass<W: UnitWriter>(
        &self,
        out: W,
        injection: Option<inject::Injection>,
    ) -> convert::Pass<W> {
        let extracts = extract::Extracts::new(
            self.rpu_out.clone(),
            self.hdr10plus_out.clone(),
            self.generate.clone(),
        );
        let copies_units = self.dolby_vision.is_none()
            && self.hdr10plus.is_none()
            && extracts.is_none()
            && injection.is_none();

        convert::Pass::new(out, self.dolby_vision.as_ref(), self.hdr10plus.as_ref())
            .extracting(extracts)
            .injecting(injection)
            .copying_units_if(copies_units)
    }

    /// Whether the pass uses the track's own RPUs, so the track must have
    /// them
    fn requires_rpus(&self) -> bool {
        self.dolby_vision.is_some() && self.rpu_in.is_none()
    }

    /// Whether the pass changes the track's RPUs or its HDR10+ metadata
    pub(crate) fn changes_dynamic_metadata(&self) -> bool {
        let changes_rpus = (self.dolby_vision.as_ref()).is_some_and(|dv| !dv.asks_nothing());

        changes_rpus || self.hdr10plus.is_some()
    }

    /// The edit of an AV1 track's av1C where a Matroska copy writes the
    /// track's entry. The frames hold what the pass writes. mkvmerge's copy
    /// of the first frame's metadata in the av1C would be stale. A change of
    /// either kind takes both out of the av1C. So does a pass over mkvmerge's
    /// mux of an IVF file, changed or not. HDR10+ AV1 keeps HDR10+ out of the
    /// av1C
    pub(crate) fn av1c_edit(&self) -> CodecPrivateEdit {
        match self.changes_dynamic_metadata() || self.muxed_ivf.is_some() {
            true => CodecPrivateEdit::WithoutDynamicMetadata,
            false => CodecPrivateEdit::Keep,
        }
    }

    /// The warnings of the pass whose counts are `summary`
    fn warnings(&self, summary: &convert::Summary) -> Vec<String> {
        let mut warnings = summary_warnings(summary);
        warnings.extend(decoder_model_warning(&self.name, summary));

        warnings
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

/// `0:12:03.456` for a time in milliseconds
fn clock_text(time: u64) -> String {
    let (hours, minutes) = (time / 3_600_000, time / 60_000 % 60);
    let (seconds, thousandths) = (time / 1000 % 60, time % 1000);

    format!("{hours}:{minutes:02}:{seconds:02}.{thousandths:03}")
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
/// `cancel` is read once per chunk, and once per cluster in a Matroska
/// copy. Returns what the pass counted, and the warnings of the files it
/// writes: the Matroska copy's, and the warning of an IVF file whose frames
/// leave steps empty
pub(crate) fn convert(
    conversion: &Conversion,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(convert::Summary, Vec<String>), Failure> {
    // read before the output is created, since a file may not match
    let injection = inject::Injection::read(
        conversion.rpu_in.as_deref(),
        conversion.hdr10plus_in.as_deref(),
    )?;
    let (summary, written_warnings) = match (&conversion.output, conversion.output_format) {
        (None, _) => {
            let pass = conversion.pass(UnitSink, injection);
            let (summary, _) = pass_over_track(conversion, pass, progress, cancel)?;
            (summary, Vec::new())
        }
        (Some(path), StreamFormat::Raw) => {
            let out = BufWriter::with_capacity(CHUNK, File::create(path)?);
            let pass = conversion.pass(AnnexBWriter(out), injection);
            let (summary, out) = pass_over_track(conversion, pass, progress, cancel)?;
            out.finish()?;
            (summary, Vec::new())
        }
        (Some(path), StreamFormat::Ivf) => {
            let pass = conversion.pass(ivf_output(conversion, path)?, injection);
            let (summary, out) = pass_over_track(conversion, pass, progress, cancel)?;
            let (_, empty) = out.finish()?;
            let warning = empty.map(|empty| empty.warning(path));
            (summary, warning.into_iter().collect())
        }
        (Some(path), StreamFormat::Matroska) => {
            copy_for_the_remux(conversion, injection, path, progress, cancel)?
        }
        (Some(_), StreamFormat::Mp4) => {
            return Err(Failure::Stream("a pass writes no MP4 file".to_owned()));
        }
    };
    require_rpus(conversion.requires_rpus(), &summary)?;

    Ok((summary, written_warnings))
}

/// Writes the Matroska copy `path` of the AV1 track that `conversion`
/// converts, for the remux. An MP4 file's track is written as a Matroska
/// file of its own. A track that mkvmerge muxed from an IVF file also gets
/// the timestamps file of that file's frames. Fails when the copy holds
/// another number of frames than that file. The track's own extraction is
/// written out of the copy once the copy is written. Returns what the pass
/// counted, the copy's warnings, and the warning of an extraction whose
/// frames leave steps empty
fn copy_for_the_remux(
    conversion: &Conversion,
    injection: Option<inject::Injection>,
    path: &Path,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(convert::Summary, Vec<String>), Failure> {
    // the extraction reads the copy back, about as long as the copy takes
    let copy_share = match conversion.extraction {
        Some(_) => 0.5,
        None => 1.0,
    };
    let mut copying = |share: f32| progress(share * copy_share);
    let copy = match conversion.format {
        StreamFormat::Mp4 => mp4_source::write_converted_av1_matroska,
        StreamFormat::Matroska | StreamFormat::Raw | StreamFormat::Ivf => {
            rewrite::copy_converted_av1_track
        }
    };
    let (summary, mut warnings, blocks) = copy(conversion, injection, path, &mut copying, cancel)?;

    if let Some(muxed) = &conversion.muxed_ivf {
        let times = write_ivf_timestamps(&muxed.ivf, &muxed.timestamps, conversion.frame_rate)?;
        if times as u64 != blocks {
            return Err(Failure::Stream(format!(
                "the IVF file holds {times} frames, and mkvmerge's mux of it {blocks}: mkvmerge splits IVF at temporal delimiters, which the file's frames may lack"
            )));
        }
    }

    if let Some(extraction) = &conversion.extraction {
        let mut extracting = |share: f32| progress(copy_share + share * (1.0 - copy_share));
        let empty = write_copy_as_ivf(conversion, path, extraction, &mut extracting, cancel)?;
        warnings.extend(empty.map(|empty| empty.warning(extraction)));
    }

    Ok((summary, warnings))
}

/// The writer of the IVF file `path` that `conversion` writes. Its frames
/// keep the times and the file header of an IVF input, or of the IVF file
/// that mkvmerge muxed the input from. The frames of another Matroska track,
/// and of an MP4 track, take their blocks' times. The header takes the
/// picture size the probe reads, and a rate those times lie on
fn ivf_output(conversion: &Conversion, path: &Path) -> Result<IvfUnitWriter<File>, Failure> {
    let input = &conversion.input;
    let ivf_input = match conversion.format {
        StreamFormat::Ivf => Some(input),
        StreamFormat::Matroska | StreamFormat::Raw | StreamFormat::Mp4 => {
            conversion.muxed_ivf.as_ref().map(|muxed| &muxed.ivf)
        }
    };
    if let Some(ivf) = ivf_input {
        let header = IvfReader::new(File::open(ivf)?)?.header();
        return IvfUnitWriter::keeping_times(ivf_file(path)?, header);
    }

    match conversion.format {
        StreamFormat::Matroska | StreamFormat::Mp4 => {
            let picture = (conversion.picture).map(|(width, height)| (width.into(), height.into()));
            let out = ivf_file(path)?;
            IvfUnitWriter::fitting_rate(out, ivf_picture(picture)?, conversion.frame_rate)
        }
        StreamFormat::Raw | StreamFormat::Ivf => Err(Failure::Stream(
            "a bare HEVC stream holds no AV1 temporal unit".to_owned(),
        )),
    }
}

/// Writes the AV1 track of `copy`, the Matroska copy that the pass of
/// `conversion` wrote, to the IVF file `path`. The file is the one the pass
/// writes of the track extracted alone. A frame keeps the time of its frame
/// in the IVF file that mkvmerge muxed the input from. Without one, a frame
/// takes its block's time. Returns the steps the frames leave empty.
/// `cancel` is read once per frame
fn write_copy_as_ivf(
    conversion: &Conversion,
    copy: &Path,
    path: &Path,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Option<EmptySteps>, Failure> {
    let ivf_times = match &conversion.muxed_ivf {
        Some(muxed) => Some(whole_ivf_frame_times(&muxed.ivf)?.1),
        None => None,
    };
    let mut out = ivf_output(conversion, path)?;
    // the copy holds the track alone
    let mut copied = Av1Source::open(copy, None)?;
    let mut progress = Progress::new(copied.len(), progress);
    let tick = copied.timestamp_scale();
    let mut frames = 0;
    while let Some(block) = copied.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let time = match &ivf_times {
            Some(times) => UnitTime::IvfSteps(times.get(frames).copied().ok_or_else(|| {
                Failure::Stream(format!(
                    "the copy holds more frames than the {} of its IVF file",
                    times.len()
                ))
            })?),
            None => UnitTime::MatroskaNanos(block.timestamp * tick),
        };
        out.time_next_unit(time);
        out.temporal_unit(frames as u64, block.unit)?;

        frames += 1;
        progress.at(copied.bytes_read());
    }

    if let Some(times) = ivf_times.filter(|times| times.len() != frames) {
        return Err(Failure::Stream(format!(
            "the copy holds {frames} frames of the {} of its IVF file",
            times.len()
        )));
    }

    let (_, empty) = out.finish()?;
    progress.at(copied.len());

    Ok(empty)
}

/// Runs `pass` over the track `conversion` reads, as its format stores it.
/// The pass over an MP4 track writes the conversion's times file
fn pass_over_track<W: UnitWriter>(
    conversion: &Conversion,
    pass: convert::Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(convert::Summary, W), Failure> {
    let input = &conversion.input;
    match conversion.format {
        StreamFormat::Raw => bare_hevc::stream(input, pass, progress, cancel),
        StreamFormat::Matroska => {
            matroska::matroska(input, conversion.track, pass, progress, cancel)
        }
        StreamFormat::Ivf => ivf::ivf(input, pass, progress, cancel),
        StreamFormat::Mp4 => {
            let (track, moved) = (conversion.track, conversion.moved_nanos);
            let timestamps = conversion.timestamps.as_deref();
            mp4_source::mp4(input, track, moved, timestamps, pass, progress, cancel)
        }
    }
}

/// The pass `conversion` asks for, as `convert` runs it. Returns the
/// warnings of the pass and of the files it writes
fn convert_with_warnings(
    conversion: &Conversion,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let (summary, written_warnings) = convert(conversion, progress, cancel)?;

    Ok([conversion.warnings(&summary), written_warnings].concat())
}

/// `convert` as a job's work
pub(crate) fn run(conversion: &Conversion, sink: &Sink) -> Result<JobOutcome, JobError> {
    match convert_with_warnings(conversion, &mut |p| sink.progress(p), sink.cancel()) {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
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
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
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

/// The warning of a pass that made AV1 units of the track `name` longer,
/// in a stream that signals a decoder model. `name` is the track as the
/// message names it: `video #0`. `None` when `summary` counts no such unit
fn decoder_model_warning(name: &str, summary: &convert::Summary) -> Option<String> {
    let grown = summary.grown_under_decoder_model;

    (grown > 0).then(|| {
        format!(
            "{name}: {} grew, and the stream's decoder model counts metadata in a frame's size",
            plural(grown, ("frame", "frames"))
        )
    })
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
            moved_nanos: 0,
            name: "video #0".to_owned(),
            output: Some(dir.path().join("out.hevc")),
            output_format: StreamFormat::Raw,
            mappings: MappingEdits::default(),
            frame_rate: None,
            picture: None,
            muxed_ivf: None,
            timestamps: None,
            extraction: None,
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
    fn a_bare_stream_a_matroska_and_an_mp4_file_have_their_formats() {
        let format = |name: &str| {
            StreamFormat::of(&ContainerInfo {
                format: Some(name.to_owned()),
                ..ContainerInfo::default()
            })
        };
        assert_eq!(format("hevc"), Some(StreamFormat::Raw));
        assert_eq!(format("matroska,webm"), Some(StreamFormat::Matroska));
        assert_eq!(format("ivf"), Some(StreamFormat::Ivf));
        assert_eq!(format("mov,mp4,m4a,3gp,3g2,mj2"), Some(StreamFormat::Mp4));
        assert_eq!(format("mpegts"), None);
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
            moved_nanos: 0,
            name: "video #0".to_owned(),
            output: Some(dir.path().join("out.hevc")),
            output_format: StreamFormat::Raw,
            mappings: MappingEdits::default(),
            frame_rate: None,
            picture: None,
            muxed_ivf: None,
            timestamps: None,
            extraction: None,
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
        let cancel = AtomicBool::new(false);
        let (summary, _) = convert(&conversion, &mut |p| seen.push(p), &cancel).unwrap();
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
            moved_nanos: 0,
            name: "video #0".to_owned(),
            output: Some(dir.path().join("ours.hevc")),
            output_format: StreamFormat::Raw,
            mappings: MappingEdits::default(),
            frame_rate: None,
            picture: None,
            muxed_ivf: None,
            timestamps: None,
            extraction: None,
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
