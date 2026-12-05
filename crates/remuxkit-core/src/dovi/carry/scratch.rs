use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use muxkit::copy::{Copier, CopyEdits};
use muxkit::{BlockAdditionMapping, CodecPrivateEdit, KeptTrack, MappingEdits, OutputTrack};

use super::super::ivf::{IvfHeader, IvfRate, IvfTiming, IvfWriter, ivf_side};
use super::super::matroska::with_parameter_sets;
use super::super::mp4_source::{BlocksBeforeZero, Mp4Movie};
use super::super::obu::SequenceHeader;
use super::super::source::{Av1Source, Source};
use super::super::writer::AnnexBWriter;
use super::super::{CHUNK, Failure, Progress, StreamFormat};
use super::{
    Carry, Carrying, Mp4SourceClock, SourceTimeCount, clock_text, failed, require_mkvmerge_readable,
};
use crate::backends::mkvmerge::nearest_millis;
use crate::fel::frame_times::write_frame_times;
use crate::mp4::nanos_of_nearest_tick;
use crate::spec::VideoCodec;

/// The track of an encode in the scratch Matroska file ffmpeg wrote
#[derive(Debug, Clone, Copy)]
struct ScratchTrack<'a> {
    path: &'a Path,
    /// The track's number in the file
    number: u64,
}

/// The carry `carry` asks for, outside the copy. It reads the source
/// track for its metadata, then the encoded track. Either track is HEVC or
/// AV1. The source track is in a Matroska file or an MP4 file. It writes
/// the encoded frames with their metadata. An HEVC encode is written as a
/// bare stream. An AV1 encode is written as a Matroska copy of the scratch
/// file for mkvmerge, or as IVF. The track's own extraction is written as
/// IVF beside the copy. A stream for mkvmerge also gets the file of its
/// frames' times. Blocks until the files are written. `cancel` is read once
/// per frame, and once per cluster in a Matroska copy
pub(crate) fn carry(
    carry: &Carry,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let (Some((encoded, encoded_track)), Some(output)) = (&carry.encoded, &carry.output) else {
        return Err(failed(
            "a carry outside the copy names no encoded file or no output",
        ));
    };
    let cancelled = || match cancel.load(Relaxed) {
        true => Err(Failure::Cancelled),
        false => Ok(()),
    };

    // the reads of an MP4 track borrow its movie
    let movie = (carry.mp4)
        .map(|clock| Mp4Movie::open(&carry.source).map(|movie| (movie, clock)))
        .transpose()?;
    let mp4 = movie.as_ref().map(|(movie, clock)| (movie, *clock));
    let source = PickedSource::open(carry, mp4)?;
    let count = match mp4 {
        Some((movie, clock)) if !carry.baked => mp4_source_time_count(movie, carry.track, clock)?,
        // a Matroska file's frames. A bake's frames keep the times the reader
        // gave the source's frames
        _ => SourceTimeCount::Matroska,
    };
    let mut carrying = Carrying::begin(carry, count)?;

    let source_len = source.len();
    let encoded_len = fs::metadata(encoded)?.len();
    let mut progress = Progress::new(source_len + encoded_len, progress);

    let mut source_bytes_read = |bytes| progress.at(bytes);
    match source {
        PickedSource::Hevc(source) => {
            read_hevc_source(&mut carrying, source, &cancelled, &mut source_bytes_read)?;
        }
        PickedSource::Av1(source) => {
            read_av1_source(&mut carrying, source, &cancelled, &mut source_bytes_read)?;
        }
    }

    carrying.end_source()?;

    let scratch = ScratchTrack {
        path: encoded,
        number: *encoded_track,
    };
    let mut scratch_bytes_read = |bytes| progress.at(source_len + bytes);
    let (hevc_frames, written_warnings) = match (carry.codec, carry.output_format) {
        (VideoCodec::Hevc, StreamFormat::Raw) => {
            let frames = write_hevc_stream(
                &mut carrying,
                scratch,
                output,
                &cancelled,
                &mut scratch_bytes_read,
            )?;
            (Some(frames), Vec::new())
        }
        (VideoCodec::Av1, StreamFormat::Matroska) => {
            let extraction = match &carry.extraction {
                Some(path) => Some((path.as_path(), ivf_header(carry, &carrying.source_times)?)),
                None => None,
            };
            let (mut warnings, timing) = copy_av1_matroska(
                &mut carrying,
                scratch,
                output,
                extraction,
                &carry.mappings,
                &cancelled,
                &mut scratch_bytes_read,
            )?;
            let extracted = carry.extraction.as_deref().zip(timing);
            warnings.extend(extracted.and_then(|(path, timing)| timing.warning(path)));
            (None, warnings)
        }
        (VideoCodec::Av1, StreamFormat::Ivf) => {
            let header = ivf_header(carry, &carrying.source_times)?;
            let timing = write_av1_ivf(
                &mut carrying,
                scratch,
                output,
                header,
                &cancelled,
                &mut scratch_bytes_read,
            )?;
            (None, timing.warning(output).into_iter().collect())
        }
        (codec, format) => {
            return Err(Failure::Stream(format!(
                "a carry outside the copy writes no {codec} stream as {format:?}"
            )));
        }
    };
    let carried = carrying.finish()?;
    // only a stream for mkvmerge has a file of its times
    if let Some(frames) = hevc_frames {
        require_mkvmerge_readable(frames, carry.timestamps.is_some())?;
    }

    if let Some(path) = &carry.timestamps {
        write_frame_times(path, &carried.times, carry.frame_duration)?;
    }

    progress.at(source_len + encoded_len);

    Ok([carried.warnings, written_warnings].concat())
}

/// How ffmpeg's encode counts the times of track `track` of `movie`, which
/// the carry reads at `clock`. ffmpeg takes the file's start off a frame at
/// the nearest tick of the track (`ffmpeg_demux.c`, `ts_fixup`)
fn mp4_source_time_count(
    movie: &Mp4Movie,
    track: u64,
    clock: Mp4SourceClock,
) -> Result<SourceTimeCount, Failure> {
    let timescale = movie.timescale_of(track)?;
    let start = nanos_of_nearest_tick(clock.ffprobe_start_micros, timescale);

    Ok(SourceTimeCount::Mp4 {
        counted_from: clock.moved_nanos.saturating_add(start),
        timescale,
    })
}

/// The source track of a carry, picked in its file
enum PickedSource<'m> {
    Hevc(Source<'m>),
    Av1(Av1Source<'m>),
}

impl<'m> PickedSource<'m> {
    /// The source track of `carry`, of the source's codec. A track of an MP4
    /// file is read out of the movie of `mp4`, at the times of its clock. A
    /// block that clock leaves before 0 fails the read
    fn open(
        carry: &Carry,
        mp4: Option<(&'m Mp4Movie, Mp4SourceClock)>,
    ) -> Result<PickedSource<'m>, Failure> {
        let track = Some(carry.track);
        let fail = BlocksBeforeZero::Fail;

        Ok(match (carry.source_codec, mp4) {
            (VideoCodec::Hevc, None) => PickedSource::Hevc(Source::open(&carry.source, track)?),
            (VideoCodec::Av1, None) => PickedSource::Av1(Av1Source::open(&carry.source, track)?),
            (VideoCodec::Hevc, Some((movie, clock))) => {
                PickedSource::Hevc(movie.hevc_source(track, clock.moved_nanos, fail)?)
            }
            (VideoCodec::Av1, Some((movie, clock))) => {
                PickedSource::Av1(movie.av1_source(track, clock.moved_nanos, fail)?)
            }
        })
    }

    /// The bytes the reads of the track go through: a Matroska file's
    /// length, or the bytes of an MP4 track's blocks
    fn len(&self) -> u64 {
        match self {
            PickedSource::Hevc(source) => source.len(),
            PickedSource::Av1(source) => source.len(),
        }
    }
}

/// Gives `carrying` the frames of `source`, the HEVC source track of a
/// carry, block by block. `cancelled` is asked once per frame.
/// `source_bytes_read` is told how many bytes of the track's reads are done
fn read_hevc_source(
    carrying: &mut Carrying,
    mut source: Source<'_>,
    cancelled: &dyn Fn() -> Result<(), Failure>,
    source_bytes_read: &mut dyn FnMut(u64),
) -> Result<(), Failure> {
    let tick = source.timestamp_scale();
    while let Some(block) = source.next()? {
        cancelled()?;
        carrying.source_hevc_frame(block.timestamp * tick, &block.nals)?;
        source_bytes_read(source.bytes_read());
    }

    Ok(())
}

/// Gives `carrying` the temporal units of `source`, the AV1 source track of
/// a carry, block by block, each block one temporal unit. The sequence
/// header in force starts as the one among the track's config OBUs.
/// `cancelled` is asked once per frame. `source_bytes_read` is told how many
/// bytes of the track's reads are done
fn read_av1_source(
    carrying: &mut Carrying,
    mut source: Av1Source<'_>,
    cancelled: &dyn Fn() -> Result<(), Failure>,
    source_bytes_read: &mut dyn FnMut(u64),
) -> Result<(), Failure> {
    let mut sequence = SequenceHeader::in_source_av1c(source.av1c()).map_err(Failure::Stream)?;
    let tick = source.timestamp_scale();
    while let Some(block) = source.next()? {
        cancelled()?;
        carrying.source_av1_unit(block.timestamp * tick, block.unit, &mut sequence)?;
        source_bytes_read(source.bytes_read());
    }

    Ok(())
}

/// Writes the HEVC track `encoded` with the metadata `carrying` holds as a
/// bare stream to `output`. `cancelled` is asked once per frame.
/// `scratch_bytes_read` is told how many bytes of the scratch file are
/// read. Returns how many frames are written
fn write_hevc_stream(
    carrying: &mut Carrying,
    encoded: ScratchTrack,
    output: &Path,
    cancelled: &dyn Fn() -> Result<(), Failure>,
    scratch_bytes_read: &mut dyn FnMut(u64),
) -> Result<u64, Failure> {
    let mut source = Source::open(encoded.path, Some(encoded.number))?;
    let mut out = AnnexBWriter(BufWriter::with_capacity(CHUNK, File::create(output)?));
    let tick = source.timestamp_scale();
    let parameter_sets = source.parameter_sets().to_vec();
    let mut decoded = 0;
    while let Some(block) = source.next()? {
        cancelled()?;
        let nals = with_parameter_sets(block.nals, decoded == 0, &parameter_sets);
        carrying.encoded_hevc_frame(nearest_millis(block.timestamp * tick), &nals, &mut out)?;

        decoded += 1;
        scratch_bytes_read(source.bytes_read());
    }

    out.finish()?;

    Ok(decoded)
}

/// Copies the scratch file of the AV1 track `encoded` to `output`, with
/// that track alone. Its frames take the metadata `carrying` holds, and
/// its entry takes `mappings`. Each block keeps ffmpeg's time. The track's
/// UID is read from the file, since ffmpeg draws it as it writes. The
/// frames also go to the IVF file of `extraction`, under its header and
/// the rate it holds, as `write_av1_ivf` writes them. `cancelled` is asked
/// once per cluster. `scratch_bytes_read` is told how many bytes of the
/// scratch file are read. Returns the copy's warnings, and what the job
/// warns of in the IVF file's frame times
fn copy_av1_matroska(
    carrying: &mut Carrying,
    encoded: ScratchTrack,
    output: &Path,
    extraction: Option<(&Path, (IvfHeader, IvfRate))>,
    mappings: &[BlockAdditionMapping],
    cancelled: &dyn Fn() -> Result<(), Failure>,
    scratch_bytes_read: &mut dyn FnMut(u64),
) -> Result<(Vec<String>, Option<IvfTiming>), Failure> {
    let source = Av1Source::open(encoded.path, Some(encoded.number))?;
    let mut sequence = SequenceHeader::in_encoded_av1c(source.av1c()).map_err(Failure::Stream)?;
    let kept = KeptTrack {
        number: encoded.number,
        uid: source.track_uid(),
        rewritten: true,
        mappings: MappingEdits {
            remove: Vec::new(),
            add: mappings.to_vec(),
            max_block_addition_id: (!mappings.is_empty()).then_some(1),
        },
        codec_private: CodecPrivateEdit::Keep,
        ..Default::default()
    };
    let edits = CopyEdits {
        tracks: vec![OutputTrack::Kept(kept)],
        ..CopyEdits::default()
    };

    let mut ivf = match extraction {
        Some((path, (header, rate))) => {
            let out = BufWriter::with_capacity(CHUNK, File::create(path)?);
            Some((IvfWriter::new(out, header)?, header, rate))
        }
        None => None,
    };
    let earliest_source_time = carrying.source_times.iter().copied().min().unwrap_or(0);
    let mut frame_numbers = Vec::new();
    let mut copier = Copier::open(encoded.path, output, edits, &crate::CALLER)?;
    while copier.read_next_cluster()? {
        cancelled()?;
        let tick = copier.timestamp_scale();
        while let Some(block) = copier.next_block()? {
            let (track, decoded) = (block.track, block.decoded);
            let time = nearest_millis(block.timestamp * tick);
            let (unit, source_time) =
                carrying.encoded_av1_unit(time, block.frame, &mut sequence)?;
            if let Some((ivf, header, _)) = &mut ivf {
                let frame_number =
                    ivf_frame_number(header, earliest_source_time, source_time, time)?;
                ivf.write_frame(frame_number, &unit)?;
                frame_numbers.push(frame_number);
            }

            copier.replace(track, decoded, unit)?;
        }

        scratch_bytes_read(copier.input_position());
    }

    let timing = match ivf {
        Some((ivf, _, rate)) => {
            ivf.finish()?.flush()?;
            Some(rate.timing(&frame_numbers))
        }
        None => None,
    };

    Ok((copier.finish()?, timing))
}

/// Writes the AV1 track `encoded` with the metadata `carrying` holds as
/// IVF to `output`, under `header`. `ivf_header` gave the header `rate`: a
/// frame rate whose steps every source frame lies on, counted from the
/// earliest, or a time base. A frame's time is its source frame's, in
/// those steps from 0. The extraction counts the time of a Matroska frame
/// so too. `cancelled` is asked once per frame. `scratch_bytes_read` is
/// told how many bytes of the scratch file are read. Returns what the job
/// warns of in the frames' times
fn write_av1_ivf(
    carrying: &mut Carrying,
    encoded: ScratchTrack,
    output: &Path,
    (header, rate): (IvfHeader, IvfRate),
    cancelled: &dyn Fn() -> Result<(), Failure>,
    scratch_bytes_read: &mut dyn FnMut(u64),
) -> Result<IvfTiming, Failure> {
    let mut source = Av1Source::open(encoded.path, Some(encoded.number))?;
    let mut sequence = SequenceHeader::in_encoded_av1c(source.av1c()).map_err(Failure::Stream)?;
    let out = BufWriter::with_capacity(CHUNK, File::create(output)?);
    let mut ivf = IvfWriter::new(out, header)?;
    let tick = source.timestamp_scale();
    let earliest_source_time = carrying.source_times.iter().copied().min().unwrap_or(0);
    let mut frame_numbers = Vec::new();
    while let Some(block) = source.next()? {
        cancelled()?;
        let time = nearest_millis(block.timestamp * tick);
        let (unit, source_time) = carrying.encoded_av1_unit(time, block.unit, &mut sequence)?;
        let frame_number = ivf_frame_number(&header, earliest_source_time, source_time, time)?;
        ivf.write_frame(frame_number, &unit)?;
        frame_numbers.push(frame_number);

        scratch_bytes_read(source.bytes_read());
    }

    ivf.finish()?.flush()?;

    Ok(rate.timing(&frame_numbers))
}

/// The time in an IVF file under `header` of the encoded frame at `time`
/// milliseconds, whose source frame lies at `source_time` nanoseconds. It
/// is in the header's steps from 0. The earliest source frame lies at
/// `earliest_source_time`. Fails on a source frame off those steps
fn ivf_frame_number(
    header: &IvfHeader,
    earliest_source_time: u64,
    source_time: u64,
    time: u64,
) -> Result<u64, Failure> {
    header
        .frame_time(earliest_source_time, source_time)
        .ok_or_else(|| {
            Failure::Stream(format!(
                "the frame at {} lies between two steps of the IVF file's frame rate",
                clock_text(time)
            ))
        })
}

/// The IVF header of the encode of `carry`, and the rate it holds. The
/// header holds the encoded picture's size, and the rate of the source
/// frames at `source_times` nanoseconds (`IvfRate`). The track's own frame
/// rate is tried first. Fails on a picture the header cannot hold
fn ivf_header(carry: &Carry, source_times: &[u64]) -> Result<(IvfHeader, IvfRate), Failure> {
    let ivf_rate = IvfRate::of(carry.frame_rate, source_times);
    let (rate, scale) = ivf_rate.rate_and_scale();
    let (width, height) = carry.picture.encoded;
    let header = IvfHeader {
        width: ivf_side(width.into())?,
        height: ivf_side(height.into())?,
        rate,
        scale,
    };

    Ok((header, ivf_rate))
}
