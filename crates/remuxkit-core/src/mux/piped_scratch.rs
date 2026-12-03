use std::io::{self, BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::ChildStdout;
use std::time::Duration;

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use muxkit::ebml::{children, read_float};
use muxkit::{TrackEntry, id};

use super::adts::SAMPLING_FREQUENCIES;
use crate::watched::Watch;

/// How far ffmpeg's output has come, in a line of its progress: the
/// microseconds from the first packet it wrote
const OUT_TIME: &str = "out_time_us=";

/// The CodecID of AAC
const AAC: &[u8] = b"A_AAC";

/// The samples of a frame of AAC in ADTS (ISO/IEC 13818-7, 6.2)
const SAMPLES_PER_FRAME: u128 = 1024;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The audio object type that says 6 more bits give the type, and the
/// sampling frequency index that says 24 bits give the rate (ISO/IEC
/// 14496-3, 1.6.2.1)
const ESCAPED_OBJECT_TYPE: u32 = 31;
const ESCAPED_RATE_INDEX: u32 = 15;

/// A scratch file that ffmpeg writes the kept tracks of a file into. It is
/// removed once it is dropped
pub(super) struct ScratchFile {
    path: PathBuf,
}

impl ScratchFile {
    pub(super) fn new(path: &Path) -> ScratchFile {
        ScratchFile {
            path: path.to_owned(),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `path` for the read of a file that is `nth` of the reads of the file. A
/// read takes a scratch file of its own: the first one `path`, and each
/// later one a name of `path` with its number
pub(crate) fn scratch_of_read(path: &Path, nth: usize) -> PathBuf {
    if nth == 0 {
        return path.to_owned();
    }

    let mut name = path.file_stem().unwrap_or_default().to_owned();
    name.push(format!(".{nth}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }

    path.with_file_name(name)
}

/// Tells `watch` how far ffmpeg's write of a scratch file has come, until
/// ffmpeg closes `progress`, the stdout on which it writes its progress.
/// The write counts for `file_length` bytes of the step's reads. The file
/// spans `span` in its own times, where its length is known.
///
/// The share told is that of the span which ffmpeg's output has come to.
/// It is told whether the step tells a read's place yet or not: the write
/// runs ahead of the step's first packet
pub(super) fn follow_the_write(
    progress: ChildStdout,
    span: Option<Duration>,
    file_length: u64,
    watch: &Watch,
) -> io::Result<()> {
    let mut told = 0;
    let mut lines = BufReader::new(progress);
    let mut line = String::new();
    while lines.read_line(&mut line)? > 0 {
        let micros = line.trim().strip_prefix(OUT_TIME);
        let micros = micros.and_then(|micros| micros.parse::<u64>().ok());
        line.clear();
        let (Some(micros), Some(span)) = (micros, span.filter(|span| !span.is_zero())) else {
            continue;
        };
        let come = Duration::from_micros(micros).min(span);
        let at = (u128::from(file_length) * come.as_nanos() / span.as_nanos()) as u64;
        if at > told {
            watch.tell(at - told);
            told = at;
        }
    }
    watch.tell(file_length - told);

    Ok(())
}

/// `entry`, an entry of ffmpeg's stream, without the Void elements in
/// which ffmpeg keeps room in a scratch file for what it writes at its end
/// [measured]. A Void holds nothing (RFC 8794, 11.3.2). mkvmerge writes
/// none, and nor does ffmpeg on a pipe
pub(super) fn without_kept_room(entry: &mut TrackEntry) {
    entry.set_child(id::VOID, None);
}

/// `entry`, an entry of ffmpeg's stream, as mkvmerge writes one of AAC.
/// Any other entry stays as it is.
///
/// A frame lasts 1024 samples at the rate the AudioSpecificConfig states,
/// cut to a whole nanosecond. mkvmerge states that DefaultDuration, and
/// ffmpeg states none [measured].
///
/// ffmpeg states an OutputSamplingFrequency that equals the
/// SamplingFrequency, which mkvmerge leaves out [measured]. Such a rate
/// says nothing of SBR
pub(super) fn aac_entry_as_mkvmerge_writes_it(entry: &mut TrackEntry) -> Result<(), muxkit::Error> {
    let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
    if codec_id.strip_suffix(b"\0").unwrap_or(codec_id) != AAC {
        return Ok(());
    }

    let stated_rate = entry.codec_private().and_then(core_rate);
    if let Some(rate) = stated_rate.filter(|rate| *rate > 0) {
        let nanos = SAMPLES_PER_FRAME * NANOS_PER_SECOND / u128::from(rate);
        entry.set_default_duration(Some(Duration::from_nanos(nanos as u64)));
    }

    let Some(audio) = entry.child(id::AUDIO) else {
        return Ok(());
    };
    let fields = children(audio)?;
    let rate_of = |field_id: id::Id| {
        let field = fields.iter().find(|field| field.header.id == field_id);
        field.and_then(|field| read_float(field.data).ok())
    };
    let rate = rate_of(id::SAMPLING_FREQUENCY);
    if rate.is_none() || rate_of(id::OUTPUT_SAMPLING_FREQUENCY) != rate {
        return Ok(());
    }

    let mut master = Vec::with_capacity(audio.len());
    for field in &fields {
        if field.header.id != id::OUTPUT_SAMPLING_FREQUENCY {
            master.extend_from_slice(field.bytes);
        }
    }
    entry.set_child(id::AUDIO, Some(&master));

    Ok(())
}

/// The rate the AudioSpecificConfig `config` states first: the rate of the
/// core, ahead of an extension's (ISO/IEC 14496-3, 1.6.2.1). `None` for a
/// config that is cut short
fn core_rate(config: &[u8]) -> Option<u32> {
    let mut r = BsIoSliceReader::from_slice(config);
    if r.read::<5, u32>().ok()? == ESCAPED_OBJECT_TYPE {
        r.skip_n(6).ok()?;
    }

    match r.read::<4, u32>().ok()? {
        ESCAPED_RATE_INDEX => r.read::<24, u32>().ok(),
        index => SAMPLING_FREQUENCIES.get(index as usize).copied(),
    }
}
