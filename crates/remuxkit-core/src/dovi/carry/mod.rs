#[cfg(test)]
mod av1_patch_tests;
#[cfg(test)]
pub(super) mod carry_tests;
mod scratch;
mod spliced;
#[cfg(test)]
mod spliced_tests;

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use hevc_parser::hevc::{NAL_SEI_PREFIX, NAL_SPS, NAL_UNSPEC62, NALUnit};

use super::convert::{Pass, Summary, frame_failure};
use super::display_order::{Placed, Timestamps, display_numbers, is_irap};
use super::extract::{Extracts, Repeated};
use super::inject::Injection;
use super::ivf::{IvfUnitWriter, ivf_file, ivf_picture};
use super::matroska::with_parameter_sets;
use super::obu::{self, DynamicMetadata, MetadataEdit, SequenceHeader, UnitEdits};
use super::rpu::PictureChange;
use super::sei::Sei;
use super::source::{Av1Source, Source};
use super::t35::Av1RpuSize;
use super::writer::{AnnexBWriter, UnitTime, UnitWriter};
use super::{
    CHUNK, Failure, Nal, NalBuf, ObuBuf, Progress, StreamFormat, TemporalUnit, TemporalUnitBuf,
    Unit, clock_text, plural, require_rpus, sei, sps, summary_warnings, t35,
};
use crate::backends::ffmpeg::leading_frames_warning;
use crate::backends::mkvmerge::{nearest_millis, nearest_signed_millis, write_timestamps};
use crate::gpu_stream::{GpuStreamPatch, SpsColour};
use crate::matroska::BlockAdditionMapping;
use crate::spec::{DolbyVision, DvTarget, Hdr10Plus, VideoCodec};

pub(crate) use scratch::carry;
pub(crate) use spliced::{SplicedCarry, SplicedGpuStreamPatch};

/// What the pass carries across the encode of one track. ffmpeg encodes
/// the picture and drops the RPUs and the HDR10+ metadata. The pass reads
/// them out of the source frames and writes them into the encoded frames
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Carry {
    /// The Matroska file the source frames are in
    pub(crate) source: PathBuf,
    /// The source track's number there
    pub(crate) track: u64,
    /// The codec of the source frames
    pub(crate) source_codec: VideoCodec,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The nanoseconds one frame of the source track lasts. `None` when
    /// the track declares no frame rate
    pub(crate) frame_duration: Option<u64>,
    /// The source track's frame rate, as a numerator and a denominator. An
    /// IVF output counts its frames' times in it when the frames lie on its
    /// steps. `None` when the track declares none
    pub(crate) frame_rate: Option<(u32, u32)>,
    /// The scratch Matroska file that holds the encode, and the encoded
    /// track's number there. `None` in the copy, which hands the frames over
    pub(crate) encoded: Option<(PathBuf, u64)>,
    /// Where the encode put the source file's start, in nanoseconds, for a
    /// carry that reads a scratch file: the file's start, moved as
    /// mkvmerge moves the file's tracks. It may be below 0. 0 in the copy,
    /// whose feed keeps the source's times
    pub(crate) file_start: i64,
    /// The stream written. `None` in the copy
    pub(crate) output: Option<PathBuf>,
    /// How the carried frames are stored. In the copy they go into its
    /// Matroska output. Outside it, a Matroska stream is a copy of the
    /// encode's scratch file with the encoded track alone
    pub(crate) output_format: StreamFormat,
    /// The file of the written frames' times, for mkvmerge. `None` in the
    /// copy, and when mkvmerge does not read the stream written
    pub(crate) timestamps: Option<PathBuf>,
    /// The encoded track's own extraction, written as IVF beside a Matroska
    /// copy of the encode. It is the IVF the carry writes of the track
    /// extracted alone. `None` without such a copy
    pub(crate) extraction: Option<PathBuf>,
    /// How the RPUs are converted on the way. `None` writes them as they
    /// are
    pub(crate) dolby_vision: Option<DolbyVision>,
    pub(crate) hdr10plus: Option<Hdr10Plus>,
    /// The codec of the encoded frames
    pub(crate) codec: VideoCodec,
    /// The block addition mappings of the encoded track: the Dolby Vision
    /// record of the RPUs the carry writes. mkvmerge makes the record of a
    /// bare HEVC stream itself
    pub(crate) mappings: Vec<BlockAdditionMapping>,
    /// Whether the carry only adds metadata the source track lacks: RPUs
    /// to a track without them, or HDR10+ to one without it
    pub(crate) injects: bool,
    /// The RPU file written in place of the track's RPUs
    pub(crate) rpu_in: Option<PathBuf>,
    /// The HDR10+ JSON written in place of the track's metadata
    pub(crate) hdr10plus_in: Option<PathBuf>,
    pub(crate) rpu_out: Option<PathBuf>,
    pub(crate) hdr10plus_out: Option<PathBuf>,
    /// What the encode does to the picture, for the L5 offsets
    pub(crate) picture: PictureChange,
    /// Whether the encoded frames are a bake's. Their picture is already
    /// mapped, so the mapping of every RPU is removed
    pub(crate) baked: bool,
    /// What is written into the encoded frames of a GPU encode, beside
    /// the metadata carried
    pub(crate) gpu_stream_patch: Option<GpuStreamPatch>,
}

/// The pass that writes a patch into a GPU encode that carries nothing
/// dynamic. It reads the encode alone, outside the copy
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GpuStreamPass {
    /// The scratch Matroska file that holds the encode, and the encoded
    /// track's number there
    pub(crate) encoded: (PathBuf, u64),
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// The bare stream written. HEVC is written in Annex B, and AV1 in IVF
    pub(crate) output: PathBuf,
    /// Whether `output` is the track's own extraction, a file the job
    /// leaves. Scratch for the remux is not. An IVF extraction warns of the
    /// steps its frames leave empty
    pub(crate) output_is_extraction: bool,
    /// The codec of the encoded frames
    pub(crate) codec: VideoCodec,
    /// The file of the written frames' times, for mkvmerge. `None` when
    /// mkvmerge does not read the bare stream
    pub(crate) timestamps: Option<PathBuf>,
    /// The nanoseconds one frame of the track lasts. `None` when the track
    /// declares no frame rate
    pub(crate) frame_duration: Option<u64>,
    /// The track's frame rate, as a numerator and a denominator. An IVF
    /// output counts its frames' times in it when the frames lie on its
    /// steps. `None` when the track declares none
    pub(crate) frame_rate: Option<(u32, u32)>,
    pub(crate) patch: GpuStreamPatch,
}

/// What `write_unit` writes into each unit of a GPU encode
#[derive(Debug)]
struct UnitPatch {
    /// The SEI prefix NALs of the static HDR10 values. Empty without them
    static_hdr10_nals: Vec<NalBuf>,
    sps_colour: Option<SpsColour>,
}

impl UnitPatch {
    fn of(patch: GpuStreamPatch) -> UnitPatch {
        UnitPatch {
            static_hdr10_nals: patch
                .static_hdr10
                .map(sei::static_hdr10_nals)
                .unwrap_or_default(),
            sps_colour: patch.sps_colour,
        }
    }
}

/// The RPU and the HDR10+ message of one access unit, or of one AV1
/// temporal unit in the forms of an access unit
#[derive(Debug, Default)]
struct FrameMetadata {
    rpu: Option<NalBuf>,
    /// An SEI prefix NAL that holds the message alone
    hdr10plus: Option<NalBuf>,
    /// The unit had no RPU, and has the RPU of the unit before it
    repeats_rpu: bool,
    /// The unit had no HDR10+ message, and has the message of the unit
    /// before it
    repeats_hdr10plus: bool,
}

/// The metadata of a source frame, taken for the next encoded frame
#[derive(Debug)]
struct TakenMetadata {
    /// The source frame's decode number
    source_decoded: u64,
    /// The encoded frame's place among the written frames
    written: u64,
    metadata: FrameMetadata,
}

/// What the pass over the source frames writes, kept for the encoded
/// frames. Only the RPU and the HDR10+ message of each unit are kept: an
/// HEVC access unit, or an AV1 temporal unit. A unit without an RPU gets
/// the RPU of the unit before it in stream order. A unit without an HDR10+
/// message gets the message of the unit before it
#[derive(Debug, Default)]
struct KeptMetadata {
    /// The unit begun and not ended yet, with its decode number
    open: Option<(u64, FrameMetadata)>,
    /// The units ended since they were last taken, by decode number
    units: HashMap<u64, FrameMetadata>,
    last_rpu: Option<NalBuf>,
    last_hdr10plus: Option<NalBuf>,
}

impl UnitWriter for KeptMetadata {
    fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure> {
        self.open = Some((decoded, FrameMetadata::default()));
        Ok(())
    }

    fn nal(&mut self, data: Nal) -> Result<(), Failure> {
        let (Some((_, unit)), Some(first)) = (&mut self.open, data.first()) else {
            return Ok(());
        };
        match first >> 1 {
            NAL_UNSPEC62 => unit.rpu = Some(data.to_vec()),
            NAL_SEI_PREFIX => {
                if let Some(message) = sei::hdr10plus_alone(data) {
                    unit.hdr10plus = Some(message);
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        let Some((decoded, metadata)) = self.open.take() else {
            return Ok(());
        };
        self.keep(decoded, metadata);

        Ok(())
    }

    fn temporal_unit(&mut self, decoded: u64, unit: TemporalUnit) -> Result<(), Failure> {
        let metadata =
            av1_frame_metadata(unit).map_err(|reason| frame_failure(decoded, &reason))?;
        self.keep(decoded, metadata);

        Ok(())
    }

    // the carry reads each unit back into the forms of an access unit. The
    // writer of the encoded frames takes what a decoder reads
    fn av1_rpu_size(&self) -> Av1RpuSize {
        Av1RpuSize::Any
    }
}

impl KeptMetadata {
    /// Keeps `metadata`, the metadata of unit `decoded`. A unit without an
    /// RPU or HDR10+ of its own takes the last one kept
    fn keep(&mut self, decoded: u64, mut metadata: FrameMetadata) {
        metadata.repeats_rpu = repeat_last(&mut metadata.rpu, &mut self.last_rpu);
        metadata.repeats_hdr10plus = repeat_last(&mut metadata.hdr10plus, &mut self.last_hdr10plus);
        self.units.insert(decoded, metadata);
    }
}

/// The RPU and the HDR10+ metadata of the AV1 temporal unit `unit`, in the
/// forms of an HEVC access unit. The RPU becomes its RPU NAL. The HDR10+
/// payload goes into an SEI prefix NAL unchanged. Of a kind the unit holds
/// twice, the last is taken, as of an access unit. Fails on metadata that
/// cannot be read
fn av1_frame_metadata(unit: TemporalUnit) -> Result<FrameMetadata, String> {
    let mut metadata = FrameMetadata::default();
    for obu in obu::obus(unit)? {
        match obu.dynamic_metadata()? {
            Some(DynamicMetadata::Rpu(t35)) => {
                let rpu =
                    t35::to_rpu_nal(t35).map_err(|e| format!("its RPU cannot be read: {e}"))?;
                metadata.rpu = Some(rpu);
            }
            Some(DynamicMetadata::Hdr10Plus(t35)) => {
                metadata.hdr10plus = Some(t35::to_hdr10plus_sei(t35));
            }
            None => {}
        }
    }

    Ok(metadata)
}

/// Keeps a unit's own NAL as the last one seen, or gives a unit without
/// one the last one. Returns whether the unit repeats it
fn repeat_last(own: &mut Option<NalBuf>, last: &mut Option<NalBuf>) -> bool {
    match own {
        Some(nal) => {
            *last = Some(nal.clone());
            false
        }
        None => {
            own.clone_from(last);
            own.is_some()
        }
    }
}

/// The pass over the source frames, and what it counted once the source
/// has ended
enum SourcePass {
    Reading(Box<Pass<KeptMetadata>>),
    Ended(Summary),
}

impl SourcePass {
    /// The pass, for the next source frame. Fails once the source has ended
    fn reading(&mut self) -> Result<&mut Pass<KeptMetadata>, Failure> {
        match self {
            SourcePass::Reading(pass) => Ok(pass),
            SourcePass::Ended(_) => Err(failed("a source frame came after the source ended")),
        }
    }
}

/// What a finished carry reports
#[derive(Debug, PartialEq)]
pub(crate) struct Carried {
    pub(crate) warnings: Vec<String>,
    /// The time of each frame written, in nanoseconds, the earliest first
    pub(crate) times: Vec<u64>,
}

/// One carry as it runs. It takes the source frames in stream order, and
/// keeps their metadata. It takes the encoded frames in the order ffmpeg
/// returned them, and writes each with the metadata of the source frame
/// at its time
pub(crate) struct Carrying {
    name: String,
    source: SourcePass,
    /// Where the frames of an HEVC source are shown. `None` for an AV1
    /// source, whose units the pass places itself
    display_order: Option<Timestamps>,
    /// The metadata of each source frame the pass has written, by decode
    /// number. An entry leaves the map when its encoded frame is written
    kept: HashMap<u64, FrameMetadata>,
    /// The time of each source frame in nanoseconds, by decode number
    source_times: Vec<u64>,
    /// Where the encode put the source file's start, in nanoseconds. See
    /// `encoded_millis`
    file_start: i64,
    /// The decode numbers of the source frames no encoded frame has taken
    /// yet, by the time ffmpeg writes their encodes at, in milliseconds.
    /// Frames of one time are in stream order
    unreturned: HashMap<u64, VecDeque<u64>>,
    /// The time of the first encoded frame, in milliseconds
    first_returned: Option<u64>,
    /// The time of each written frame's source frame in nanoseconds, in
    /// the order the frames were written
    written_times: Vec<u64>,
    /// The written frames that repeat the RPU of a frame before them, by
    /// their place in `written_times`
    repeated_rpus: Vec<usize>,
    /// The written frames that repeat the HDR10+ message of a frame
    /// before them, by their place in `written_times`
    repeated_hdr10plus: Vec<usize>,
    /// The metadata files written from the encoded frames
    extracts: Option<Extracts>,
    /// Whether the carry fails when the source frames hold no RPU. A
    /// removal needs none, and a WebM output's carry removes them from a
    /// track that may have none
    requires_rpus: bool,
    /// Whether the encoded frames are a bake's. The bake has already
    /// warned of the frames it left out before the first keyframe
    baked: bool,
    /// What is written into the encoded frames of a GPU encode of HEVC
    unit_patch: Option<UnitPatch>,
    /// The metadata OBUs of the static HDR10 values written into the
    /// encoded units of a GPU encode of AV1. `None` keeps the encoder's own
    av1_static_hdr10: Option<Vec<ObuBuf>>,
}

impl Carrying {
    /// Starts `carry`. The metadata files it writes into the frames are
    /// read here, before any output is created, since a file may not
    /// match
    pub(crate) fn begin(carry: &Carry) -> Result<Carrying, Failure> {
        let injection = Injection::read(carry.rpu_in.as_deref(), carry.hdr10plus_in.as_deref())?;
        let (dolby_vision, hdr10plus) = (carry.dolby_vision.as_ref(), carry.hdr10plus.as_ref());
        let pass = Pass::new(KeptMetadata::default(), dolby_vision, hdr10plus)
            .injecting(injection)
            .moving_active_area(carry.picture)
            .removing_every_mapping_if(carry.baked);

        Ok(Carrying {
            name: carry.name.clone(),
            source: SourcePass::Reading(Box::new(pass)),
            display_order: (carry.source_codec == VideoCodec::Hevc).then(Timestamps::default),
            kept: HashMap::new(),
            source_times: Vec::new(),
            file_start: carry.file_start,
            unreturned: HashMap::new(),
            first_returned: None,
            written_times: Vec::new(),
            repeated_rpus: Vec::new(),
            repeated_hdr10plus: Vec::new(),
            extracts: Extracts::new(carry.rpu_out.clone(), carry.hdr10plus_out.clone(), None),
            requires_rpus: (carry.dolby_vision.as_ref())
                .is_some_and(|dv| dv.target != DvTarget::Removed)
                && carry.rpu_in.is_none(),
            baked: carry.baked,
            unit_patch: (carry.gpu_stream_patch)
                .filter(|_| carry.codec == VideoCodec::Hevc)
                .map(UnitPatch::of),
            av1_static_hdr10: (carry.gpu_stream_patch)
                .filter(|_| carry.codec == VideoCodec::Av1)
                .and_then(|patch| patch.static_hdr10)
                .map(obu::static_hdr10_obus),
        })
    }

    /// The next frame of the HEVC source track in stream order, at `time`
    /// nanoseconds
    pub(crate) fn source_hevc_frame(&mut self, time: u64, nals: Unit) -> Result<(), Failure> {
        let pass = self.source.reading()?;
        let Some(display_order) = &mut self.display_order else {
            return Err(failed("an HEVC frame came from an AV1 source"));
        };
        let decoded = self.source_times.len() as u64;
        pass.placed(display_order.push(time, is_irap(nals)))?;
        pass.begin_unit(decoded)?;
        for nal in nals {
            pass.nal(nal)?;
        }

        pass.end_unit()?;
        self.kept.extend(pass.writer().units.drain());
        self.note_source_frame(time, decoded);

        Ok(())
    }

    /// The next temporal unit of the AV1 source track in stream order, at
    /// `time` nanoseconds. `sequence` is the sequence header in force before
    /// the unit, and becomes the one in force after it. A unit is its own
    /// display frame, which the pass places itself
    pub(crate) fn source_av1_unit(
        &mut self,
        time: u64,
        unit: TemporalUnit,
        sequence: &mut SequenceHeader,
    ) -> Result<(), Failure> {
        let pass = self.source.reading()?;
        let decoded = self.source_times.len() as u64;
        pass.temporal_unit(decoded, unit, sequence)?;
        self.kept.extend(pass.writer().units.drain());
        self.note_source_frame(time, decoded);

        Ok(())
    }

    /// Notes the source frame `decoded`, at `time` nanoseconds, which the
    /// pass has read. It waits for the encoded frame of its time
    fn note_source_frame(&mut self, time: u64, decoded: u64) {
        self.source_times.push(time);
        let encoded_at = encoded_millis(time, self.file_start);
        let at_its_time = self.unreturned.entry(encoded_at).or_default();
        at_its_time.push_back(decoded);
    }

    /// The source track has no more frames. The pass writes the frames it
    /// still held
    pub(crate) fn end_source(&mut self) -> Result<(), Failure> {
        let ended = SourcePass::Ended(Summary::default());
        self.source = match std::mem::replace(&mut self.source, ended) {
            SourcePass::Reading(mut pass) => {
                if let Some(display_order) = &mut self.display_order {
                    pass.placed(display_order.finish())?;
                }

                let (summary, written) = pass.finish()?;
                self.kept.extend(written.units);
                SourcePass::Ended(summary)
            }
            ended @ SourcePass::Ended(_) => ended,
        };

        Ok(())
    }

    /// Whether an encoded frame at `time` milliseconds can be taken. It can
    /// once the pass has written the metadata of the source frame at that
    /// time. Also true when the source has no frame at that time.
    /// `take_source_metadata` then fails for it
    pub(crate) fn can_take_encoded_frame_at(&self, time: u64) -> bool {
        let source_decoded = self.unreturned.get(&time).and_then(VecDeque::front);

        source_decoded.is_none_or(|decoded| self.kept.contains_key(decoded))
    }

    /// Writes an encoded HEVC frame into `out` with the metadata of its
    /// source frame. `time` is the encoded frame's time in milliseconds.
    /// Returns the source frame's time in nanoseconds. Fails when the
    /// source has no frame at that time
    pub(crate) fn encoded_hevc_frame<W: UnitWriter>(
        &mut self,
        time: u64,
        nals: Unit,
        out: &mut W,
    ) -> Result<u64, Failure> {
        let taken = self.take_source_metadata(time)?;
        let patch = self.unit_patch.as_ref();
        write_unit(out, taken.written, nals, &taken.metadata, patch)?;

        self.note_written(taken)
    }

    /// The encoded AV1 temporal unit `unit` with the metadata of its source
    /// frame, and the source frame's time in nanoseconds. A GPU encode's
    /// unit also takes the static HDR10 values of the carry's patch. `time`
    /// is the unit's time in milliseconds. `sequence` is the sequence header
    /// in force before the unit, and becomes the one in force after it.
    /// Fails when the source has no frame at that time. Fails on metadata
    /// that cannot go into AV1, and names the frame
    pub(crate) fn encoded_av1_unit(
        &mut self,
        time: u64,
        unit: TemporalUnit,
        sequence: &mut SequenceHeader,
    ) -> Result<(TemporalUnitBuf, u64), Failure> {
        let taken = self.take_source_metadata(time)?;
        let static_hdr10 = self.av1_static_hdr10.as_deref();
        let written = with_av1_metadata(unit, sequence, &taken.metadata, static_hdr10)
            .map_err(|reason| encoded_frame_failure(time, &reason))?;

        Ok((written, self.note_written(taken)?))
    }

    /// The metadata of the source frame at `time` milliseconds, for the
    /// next encoded frame written. Fails when the source has no frame at
    /// that time
    fn take_source_metadata(&mut self, time: u64) -> Result<TakenMetadata, Failure> {
        let at_its_time = self.unreturned.get_mut(&time);
        let Some(source_decoded) = at_its_time.and_then(VecDeque::pop_front) else {
            return Err(Failure::Stream(format!(
                "the encode returned a frame at {} that the source does not have",
                clock_text(time)
            )));
        };
        let Some(metadata) = self.kept.remove(&source_decoded) else {
            return Err(Failure::Stream(format!(
                "the metadata of the source frame at {} is not read yet",
                clock_text(time)
            )));
        };

        self.first_returned.get_or_insert(time);

        Ok(TakenMetadata {
            source_decoded,
            written: self.written_times.len() as u64,
            metadata,
        })
    }

    /// Notes that the encoded frame of `taken` is written. Its metadata
    /// goes into the metadata files. Returns its source frame's time in
    /// nanoseconds
    fn note_written(&mut self, taken: TakenMetadata) -> Result<u64, Failure> {
        let TakenMetadata {
            source_decoded,
            written,
            metadata,
        } = taken;
        if let Some(extracts) = &mut self.extracts {
            if let Some(rpu) = &metadata.rpu {
                extracts.rpu(written, rpu);
            }

            if let Some(message) = &metadata.hdr10plus {
                extracts.sei(written, message)?;
            }
        }

        if metadata.repeats_rpu {
            self.repeated_rpus.push(written as usize);
        }

        if metadata.repeats_hdr10plus {
            self.repeated_hdr10plus.push(written as usize);
        }

        let source_time = self.source_times[source_decoded as usize];
        self.written_times.push(source_time);

        Ok(source_time)
    }

    /// Ends the carry, and writes its metadata files. A source frame that
    /// never came back is a warning when it is shown before the first
    /// encoded frame. No decoder can show such a frame. Any other source
    /// frame that never came back fails the carry
    pub(crate) fn finish(mut self) -> Result<Carried, Failure> {
        self.end_source()?;
        let SourcePass::Ended(summary) = self.source else {
            unreachable!("the source has ended");
        };
        let Some(first_returned) = self.first_returned else {
            return Err(Failure::Stream(format!(
                "the encode returned no frame of {}",
                self.name
            )));
        };

        let (mut leading, mut left_out) = (0, 0);
        for (&time, frames) in &self.unreturned {
            match time < first_returned {
                true => leading += frames.len() as u64,
                false => left_out += frames.len() as u64,
            }
        }

        if left_out > 0 {
            return Err(Failure::Stream(format!(
                "the encode left out {} of {}",
                plural(left_out, ("frame", "frames")),
                self.name
            )));
        }

        require_rpus(self.requires_rpus, &summary)?;

        // a frame's place among the written frames in time order is its
        // display number
        let mut order: Vec<usize> = (0..self.written_times.len()).collect();
        order.sort_by_key(|&decoded| self.written_times[decoded]);
        let display = display_numbers(&order);
        let displayed = |decoded: &[usize]| {
            let mut frames: Vec<u64> = decoded.iter().map(|&n| display[n]).collect();
            frames.sort_unstable();
            frames
        };

        let mut repeated = Repeated {
            rpus: displayed(&self.repeated_rpus),
            hdr10plus: displayed(&self.repeated_hdr10plus),
        };
        if let Some(mut extracts) = self.extracts {
            let placed =
                (display.iter().zip(0..)).map(|(&display, decoded)| Placed { decoded, display });
            extracts.placed(placed.collect());
            let filled = extracts.write()?;
            repeated.rpus.extend(filled.rpus);
            repeated.hdr10plus.extend(filled.hdr10plus);
        }

        let mut warnings = Vec::new();
        if leading > 0 && !self.baked {
            warnings.push(leading_frames_warning(&self.name, leading));
        }

        warnings.extend(summary_warnings(&Summary {
            repeated,
            ..summary
        }));
        let times = order.iter().map(|&decoded| self.written_times[decoded]);

        Ok(Carried {
            warnings,
            times: times.collect(),
        })
    }
}

/// Writes the access unit `nals` into `out` as unit `decoded`, with
/// `metadata` added. The HDR10+ message goes before the first slice,
/// and the RPU after the last NAL unit.
///
/// `patch` holds what is written into a GPU encode. With static HDR10
/// values, the static values the encoder wrote are cut out of the unit.
/// The first unit and each IRAP unit take the static values ahead of their
/// first SEI. Discs and x265 put them there. With an SPS colour, each SPS
/// takes it
fn write_unit<W: UnitWriter>(
    out: &mut W,
    decoded: u64,
    nals: Unit,
    metadata: &FrameMetadata,
    patch: Option<&UnitPatch>,
) -> Result<(), Failure> {
    let is_slice = |nal: &Nal| nal.first().is_some_and(|b| NALUnit::is_type_slice(b >> 1));
    let slice = nals.iter().position(is_slice);
    let (head, tail) = nals.split_at(slice.unwrap_or(nals.len()));
    let is_sei = |nal: &Nal| nal.first().is_some_and(|b| b >> 1 == NAL_SEI_PREFIX);
    let first_sei = head.iter().position(is_sei);
    let (before_seis, from_first_sei) = head.split_at(first_sei.unwrap_or(head.len()));
    let static_hdr10_nals = patch.map_or(&[][..], |patch| &patch.static_hdr10_nals[..]);
    let sps_colour = patch.and_then(|patch| patch.sps_colour);
    let cuts_static_hdr10 = !static_hdr10_nals.is_empty();

    out.begin_unit(decoded)?;
    for nal in before_seis {
        write_with_sps_colour(out, nal, sps_colour)?;
    }

    if decoded == 0 || is_irap(nals) {
        for nal in static_hdr10_nals {
            out.nal(nal)?;
        }
    }

    for nal in from_first_sei {
        let trimmed = match cuts_static_hdr10 && is_sei(nal) {
            true => sei::without_static_hdr10(nal),
            false => Sei::Kept,
        };
        match trimmed {
            Sei::Kept | Sei::Unread => write_with_sps_colour(out, nal, sps_colour)?,
            Sei::Dropped => {}
            Sei::Trimmed(trimmed) => out.nal(&trimmed)?,
        }
    }

    if let Some(message) = &metadata.hdr10plus {
        if slice.is_none() {
            return Err(Failure::Stream(format!(
                "encoded frame {decoded} in stream order has no slice to put its HDR10+ metadata before"
            )));
        }

        out.nal(message)?;
    }

    for nal in tail {
        out.nal(nal)?;
    }

    if let Some(rpu) = &metadata.rpu {
        out.nal(rpu)?;
    }

    out.end_unit()
}

/// `unit`, an encoded AV1 temporal unit, with `metadata` written before
/// its shown frame. `sequence` is the sequence header in force before the
/// unit, and becomes the one in force after it. The unit keeps no RPU or
/// HDR10+ of its own. With `static_hdr10`, the unit keeps no metadata OBU
/// of a light level or of a mastering display. The OBUs of `static_hdr10`
/// then follow its last sequence header, when it has one. Fails on an RPU
/// longer than a decoder reads, on an RPU that cannot go into AV1, on
/// HDR10+ that cannot be read, and on a unit without one shown frame
fn with_av1_metadata(
    unit: TemporalUnit,
    sequence: &mut SequenceHeader,
    metadata: &FrameMetadata,
    static_hdr10: Option<&[ObuBuf]>,
) -> Result<TemporalUnitBuf, String> {
    let (rpu, hdr10plus) = t35::from_rpu_and_hdr10plus_sei(
        metadata.rpu.as_deref(),
        metadata.hdr10plus.as_deref(),
        Av1RpuSize::Decodable,
    )?;
    let edits = UnitEdits {
        rpu: MetadataEdit::writing(rpu.as_deref()),
        hdr10plus: MetadataEdit::writing(hdr10plus.as_deref()),
    };
    let written = obu::rewrite_metadata(unit, sequence, edits)?;

    match static_hdr10 {
        Some(obus) => obu::with_static_hdr10_obus(&written, obus),
        None => Ok(written),
    }
}

/// The failure of the encoded frame at `time` milliseconds, for `reason`
fn encoded_frame_failure(time: u64, reason: &str) -> Failure {
    Failure::Stream(format!(
        "the encoded frame at {}: {reason}",
        clock_text(time)
    ))
}

/// Writes `nal` into `out`. An SPS takes `colour` on the way
fn write_with_sps_colour<W: UnitWriter>(
    out: &mut W,
    nal: Nal,
    colour: Option<SpsColour>,
) -> Result<(), Failure> {
    let is_sps = nal.first().is_some_and(|b| b >> 1 == NAL_SPS);
    match colour.filter(|_| is_sps) {
        Some(colour) => out.nal(&sps::with_colour(nal, colour)?),
        None => out.nal(nal),
    }
}

/// Fails for a bare stream of `frames` frames that mkvmerge cannot read.
/// `for_mkvmerge` says whether the stream goes to mkvmerge. mkvmerge does
/// not recognise a stream of one frame
fn require_mkvmerge_readable(frames: u64, for_mkvmerge: bool) -> Result<(), Failure> {
    match (frames, for_mkvmerge) {
        (1, true) => Err(failed("mkvmerge cannot read a stream of one frame")),
        _ => Ok(()),
    }
}

fn failed(message: &str) -> Failure {
    Failure::Stream(message.to_owned())
}

/// The time ffmpeg writes the encode of a source frame at, in
/// milliseconds. `time` is the source frame's, in nanoseconds, and
/// `file_start` is where the encode put its file's start.
///
/// ffmpeg counts a file's times from the file's start and rounds them to
/// milliseconds. It then moves them by `file_start`, which it rounds on
/// its own. A file that starts off a whole millisecond can come out one
/// millisecond beside the source's rounded time. The copy's feed keeps
/// the source's times, and its `file_start` is 0.
///
/// A frame before the file's start is a leading frame of an open GOP.
/// ffmpeg returns no encode of it, and it keeps its own rounded time
// TODO: step 10 (the carry) times an MP4's source frames by the reader before the move, plus `file_start`, less ffprobe's file start in the track's ticks
fn encoded_millis(time: u64, file_start: i64) -> u64 {
    let since_start = i128::from(time) - i128::from(file_start);
    match u64::try_from(since_start) {
        // a start below 0 rounds to no more milliseconds than the time
        // since it, so the sum is not below 0
        Ok(since_start) => {
            nearest_millis(since_start).saturating_add_signed(nearest_signed_millis(file_start))
        }
        Err(_) => nearest_millis(time),
    }
}

/// Writes the encode of `pass` with its patch as a bare stream, and the
/// file of its frames' times. HEVC is written in Annex B, and AV1 in IVF.
/// Blocks until both are written. Returns the pass's warnings. `cancel` is
/// read once per frame
pub(crate) fn patch_gpu_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    match pass.codec {
        VideoCodec::Hevc => {
            patch_hevc_stream(pass, progress, cancel)?;
            Ok(Vec::new())
        }
        VideoCodec::Av1 => patch_av1_stream(pass, progress, cancel),
    }
}

/// `patch_gpu_stream` of an HEVC encode
fn patch_hevc_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), Failure> {
    let (encoded, encoded_track) = &pass.encoded;
    let mut encoded = Source::open(encoded, Some(*encoded_track))?;
    let mut progress = Progress::new(encoded.len(), progress);
    let patch = UnitPatch::of(pass.patch);
    let no_metadata = FrameMetadata::default();

    let mut out = AnnexBWriter(BufWriter::with_capacity(CHUNK, File::create(&pass.output)?));
    let tick = encoded.timestamp_scale();
    let parameter_sets = encoded.parameter_sets().to_vec();
    let mut times = Vec::new();
    let mut decoded = 0;
    while let Some(block) = encoded.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let nals = with_parameter_sets(block.nals, decoded == 0, &parameter_sets);
        write_unit(&mut out, decoded, &nals, &no_metadata, Some(&patch))?;

        times.push(block.timestamp * tick);
        decoded += 1;
        progress.at(encoded.bytes_read());
    }

    out.finish()?;
    require_mkvmerge_readable(decoded, pass.timestamps.is_some())?;

    if let Some(path) = &pass.timestamps {
        times.sort_unstable();
        write_timestamps(path, &times, pass.frame_duration)?;
    }

    progress.at(encoded.len());

    Ok(())
}

/// `patch_gpu_stream` of an AV1 encode. Each unit takes the static HDR10
/// values of the pass's patch. The IVF header takes the picture's size
/// from the scratch file. Its rate is one whose steps the frames lie on. A
/// frame's time counts those steps from 0, as in the bake's own IVF file.
/// Returns the warning of an extraction whose frames leave steps empty
fn patch_av1_stream(
    pass: &GpuStreamPass,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let (encoded, encoded_track) = &pass.encoded;
    let encoded_len = fs::metadata(encoded)?.len();
    let mut source = Av1Source::open(encoded, Some(*encoded_track))?;
    let mut progress = Progress::new(encoded_len, progress);
    let written = (pass.patch.static_hdr10).map(obu::static_hdr10_obus);
    let picture = ivf_picture(source.picture_size())?;
    let mut ivf = IvfUnitWriter::fitting_rate(ivf_file(&pass.output)?, picture, pass.frame_rate)?;
    let tick = source.timestamp_scale();
    let mut times = Vec::new();
    while let Some(block) = source.next()? {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }

        let time = block.timestamp * tick;
        let unit = match &written {
            Some(obus) => obu::with_static_hdr10_obus(block.unit, obus)
                .map_err(|reason| encoded_frame_failure(nearest_millis(time), &reason))?,
            // the encoder's own values stay
            None => block.unit.to_vec(),
        };
        ivf.time_next_unit(UnitTime::MatroskaNanos(time));
        ivf.temporal_unit(times.len() as u64, &unit)?;
        times.push(time);
        progress.at(source.bytes_read());
    }

    let (_, empty) = ivf.finish()?;
    if let Some(path) = &pass.timestamps {
        times.sort_unstable();
        write_timestamps(path, &times, pass.frame_duration)?;
    }

    progress.at(encoded_len);
    let extracted = empty.filter(|_| pass.output_is_extraction);
    let warning = extracted.map(|empty| empty.warning(&pass.output));

    Ok(warning.into_iter().collect())
}
