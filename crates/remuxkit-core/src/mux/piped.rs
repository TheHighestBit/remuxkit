use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdout, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use muxkit::ebml::{children, read_uint, write_element, write_uint};
use muxkit::{
    BlockAdditionMapping, Chapters, Language, MatroskaStream, Packet, SegmentInfo, Tags,
    TrackEntry, Warning, id,
};

use super::MuxError;
use super::b_pictures::BPicturesRefused;
use super::piped_clock::{PipedClock, StepsAhead};
use super::piped_entry;
use super::piped_record::with_made_record;
use super::piped_scratch::{
    ScratchFile, aac_entry_as_mkvmerge_writes_it, follow_the_write, without_kept_room,
};
use super::piped_sound::{PipedSound, SoundClocks};
use super::piped_subtitles::{PipedSubtitles, SubtitlesAhead};
use crate::backends::blocking_spawn_child;
use crate::backends::ffmpeg::{
    Log, PipedStream, error_message, matroska_file_args, matroska_pipe_args, piped_command,
};
use crate::dovi::record_as_mkvmerge_writes_it;
use crate::languages;
use crate::tools::ToolProgram;
use crate::watched::Watch;

/// What ffmpeg's log says of a stream whose times it changed. ffmpeg
/// writes such a stream and exits with 0
const CHANGED_TIMES: &str = "Non-monotonic DTS";

/// How a line of ffmpeg's log starts that is of a subtitle stream it
/// writes. The segments of a PGS picture each have a decode time, earlier
/// than the picture is shown, and ffmpeg says of each that it changed it.
/// ffmpeg raises the time a picture is shown at only where that time is
/// earlier than the decode time of the packet before it
const OF_A_SUBTITLE_STREAM: &str = "[sost#";

/// What ffmpeg's log says where a read of the source fails midway. ffmpeg
/// ends the stream there and exits with 0 (`fftools/ffmpeg_demux.c`)
const DEMUX_ERROR: &str = "Error during demuxing";

/// What ffmpeg's log says of a stream at a step of the file's clock. With
/// `-copyts` ffmpeg says it only where it moved every later time of the
/// stream by an offset of its own
const MOVED_AT_A_STEP: &str = "timestamp discontinuity";

/// Half the period of a transport stream's clock: 2^32 ticks of 90 kHz.
/// libavformat adds 2^33 ticks to each time that lies more than 60 s below
/// the file's first time (`libavformat/demux.c`, `wrap_timestamp`). That
/// is right for a clock that wrapped, and wrong for one that stepped back.
/// A step ahead by more than half the period is a step back by less than
/// half
const HALF_A_CLOCK_PERIOD: Duration = Duration::from_nanos((1 << 32) * 1_000_000_000 / 90_000);

/// What ffmpeg's Matroska muxer says of a packet without a time. ffmpeg
/// ends its run there
const UNTIMED_PACKET: &str = "Can't write packet with unknown timestamp";

/// How near a file's end a packet without a time ends the file's tracks.
/// A file that is cut inside a frame ends with such a packet. A second
/// covers the deepest reorder of frames at film rates
const CUT_SHORT_TAIL: Duration = Duration::from_secs(1);

/// A packet without a time may leave one part in this many of the file's
/// length unread, and no more. Without this bound a file of a few seconds
/// is accepted with most of it missing
const CUT_SHORT_TAIL_SHARE: u32 = 20;

/// The TrackType of subtitles (RFC 9559, 5.1.4.1.3)
const SUBTITLES: u64 = 17;

/// The language of a track whose language is not known, in ISO 639-2 and
/// in BCP 47
const UNDETERMINED: &str = "und";

/// The DisplayUnit of a display size that is a ratio (RFC 9559,
/// 5.1.4.1.28.14)
const DISPLAY_ASPECT_RATIO: u64 = 3;

/// The flags of an entry. ffmpeg writes them by what its reader makes of
/// the file, and the plan sets each one the output has
const FLAGS: [id::Id; 7] = [
    id::FLAG_DEFAULT,
    id::FLAG_FORCED,
    id::FLAG_HEARING_IMPAIRED,
    id::FLAG_VISUAL_IMPAIRED,
    id::FLAG_TEXT_DESCRIPTIONS,
    id::FLAG_ORIGINAL,
    id::FLAG_COMMENTARY,
];

/// The CodecIDs of audio whose entry states a bit depth, as mkvmerge writes
/// it: PCM, and the codecs that keep every bit but TrueHD, MLP and ALAC
/// [measured]
const SAMPLED_CODEC_IDS: [&str; 3] = ["A_FLAC", "A_TTA1", "A_WAVPACK4"];

/// The CodecIDs of the pictures whose frames a Matroska file holds as its
/// CodecPrivate says: each NAL unit behind its length
const CONFIGURED_CODEC_IDS: [&str; 2] = ["V_MPEG4/ISO/AVC", "V_MPEGH/ISO/HEVC"];

/// A file that neither of remuxkit's readers reads. ffmpeg reads it and
/// writes its kept tracks as a Matroska stream on a pipe
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remuxing {
    pub(crate) path: PathBuf,
    /// ffmpeg's options for the read of the file
    pub(crate) input_options: Vec<String>,
    /// The codec ffmpeg writes a stream of the file in, by the stream's
    /// index. A stream without one is written as the file has it
    pub(crate) codecs: Vec<(u64, &'static str)>,
    /// The nanoseconds each time of the file is moved by
    pub(crate) moved_nanos: i64,
    /// Where the file starts, in nanoseconds of its own times. ffmpeg's
    /// stream keeps the file's times
    pub(crate) starts_nanos: u64,
    /// Where the file ends, in nanoseconds of its own times. `None` where
    /// its length is not known. Its read tells how far it has come by it
    pub(crate) ends_nanos: Option<u64>,
    /// What the plan knows of each kept sound stream of the file
    pub(crate) sound: Vec<PipedSound>,
    /// The kind of a file of subtitles, whose packets the output takes as
    /// mkvmerge writes them. `None` for a file of another kind
    pub(crate) subtitles: Option<PipedSubtitles>,
    /// The scratch Matroska file that ffmpeg writes the read's tracks to,
    /// where the pipe cannot carry them. ffmpeg's Matroska muxer writes
    /// AAC in ADTS only to an output it can seek back in
    pub(crate) scratch: Option<PathBuf>,
    /// The Dolby Vision record made of the first RPU of a stream whose
    /// RPUs the file declares no record of, by the stream's index
    pub(crate) dolby_vision: Vec<(u64, BlockAdditionMapping)>,
    /// The clock of the file's times
    pub(crate) clock: PipedClock,
    /// The streams that the pipe carries only because each of their frames
    /// is shown in the order it is decoded in. A B picture in one of them
    /// fails the read
    pub(crate) in_decode_order: Vec<u64>,
}

/// A kept track of a piped file, as the reader of it is asked for it
pub(super) struct AskedOfPipe<'j> {
    /// The stream's index in the file
    pub(super) stream: u64,
    /// The track as the job's messages name it
    pub(super) label: &'j str,
}

/// What ffmpeg's stream is read from
enum FfmpegOutput {
    Pipe(ChildStdout),
    /// A scratch file that ffmpeg has written
    Scratch(File),
}

impl Read for FfmpegOutput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            FfmpegOutput::Pipe(pipe) => pipe.read(bytes),
            FfmpegOutput::Scratch(file) => file.read(bytes),
        }
    }
}

/// ffmpeg's stream. Each read of it hears the cancel
struct Heard<'w, 'a> {
    pipe: FfmpegOutput,
    watch: &'w Watch<'a>,
}

impl Read for Heard<'_, '_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.watch.hear()?;
        let read = self.pipe.read(bytes);
        // a cancel kills ffmpeg, which ends a read of its pipe that waits
        self.watch.hear()?;

        read
    }
}

/// What ffmpeg's log says of a run that writes a file on a pipe
#[derive(Default)]
pub(super) struct PipeLog {
    log: Log,
    /// The first line that says ffmpeg changed a time of sound or picture
    changed_times: Option<String>,
    /// The first line that says ffmpeg changed a time of subtitles
    changed_subtitle_time: Option<String>,
    /// The first line that says a read of the source failed
    demux_error: Option<String>,
    /// The first line that says ffmpeg moved the times after a step of the
    /// file's clock
    moved_at_a_step: Option<String>,
}

/// What the read of ffmpeg's stream met, which its log does not say
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ReadOfStream {
    /// Whether the stream stopped near enough to the file's end that a
    /// packet without a time there is the file's last frame
    pub(super) at_the_end: bool,
    /// Whether a packet of a subtitle track lay at or before the packet
    /// before it on that track
    pub(super) subtitle_did_not_rise: bool,
}

impl PipeLog {
    /// Takes one line of the log
    pub(super) fn read(&mut self, line: &str) {
        match line.trim_start().starts_with(OF_A_SUBTITLE_STREAM) {
            true => keep_first(&mut self.changed_subtitle_time, line, CHANGED_TIMES),
            false => keep_first(&mut self.changed_times, line, CHANGED_TIMES),
        }
        keep_first(&mut self.demux_error, line, DEMUX_ERROR);
        keep_first(&mut self.moved_at_a_step, line, MOVED_AT_A_STEP);
        self.log.read(line);
    }

    /// How the run ended that exited with `code`, whose stream read as
    /// `read` says.
    ///
    /// It fails for a run that failed, for one whose read of the source
    /// failed midway, and for one that moved the times after a step of the
    /// file's clock. It fails for a run that changed a time of sound or
    /// picture. It fails for a run that changed a time of subtitles, where
    /// a subtitle's time did not rise.
    ///
    /// A run that stopped near the file's end at a packet without a time
    /// read all the file gives: `true`, and the job warns of it
    pub(super) fn outcome(&self, code: Option<i32>, read: ReadOfStream) -> Result<bool, MuxError> {
        let untimed = |error: &String| error.contains(UNTIMED_PACKET);
        let ends_untimed = read.at_the_end && self.log.errors.iter().any(untimed);
        if code != Some(0) && !ends_untimed {
            return Err(failed(&self.log));
        }

        if let Some(line) = &self.demux_error {
            let reason = format!("ffmpeg could not read all of the source: {line}");
            return Err(MuxError::Failed(reason));
        }

        if let Some(line) = &self.moved_at_a_step {
            let reason = format!("the source's times step, and ffmpeg moved what follows: {line}");
            return Err(MuxError::Failed(reason));
        }

        let subtitle_time =
            (self.changed_subtitle_time.as_ref()).filter(|_| read.subtitle_did_not_rise);
        match self.changed_times.as_ref().or(subtitle_time) {
            Some(line) => Err(MuxError::Failed(format!(
                "ffmpeg changed a time of the source as it read it: {line}"
            ))),
            None => Ok(code != Some(0)),
        }
    }
}

/// Keeps `line` of ffmpeg's log in `kept`, where it says `says` and `kept`
/// holds no line yet. The line is kept without the addresses of its
/// contexts
fn keep_first(kept: &mut Option<String>, line: &str, says: &str) {
    if kept.is_none() && line.contains(says) {
        *kept = Some(error_message(line));
    }
}

fn read_log(stderr: ChildStderr) -> PipeLog {
    let mut read = PipeLog::default();
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        read.read(&String::from_utf8_lossy(&line));
        line.clear();
    }

    read
}

/// The ffmpeg of a pipe, with the thread that reads its log. A message
/// of it does not name the file: the mux names an extra in each message
/// of its read
struct Ffmpeg {
    /// A cancel kills it from another thread
    child: Arc<Mutex<Child>>,
    log: Option<JoinHandle<PipeLog>>,
}

impl Ffmpeg {
    /// The child, also after a thread panicked with the lock held
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for ffmpeg, which has closed its stdout, and gives how its run
    /// ended (`PipeLog::outcome`). `stream` is what the read of its stream
    /// met
    fn finish(&mut self, stream: ReadOfStream) -> Result<bool, MuxError> {
        let read = self.log.take().and_then(|log| log.join().ok());
        let code = self.child().wait().ok().and_then(|status| status.code());

        read.map_or(Ok(false), |read| read.outcome(code, stream))
    }

    /// The failure of a read of the pipe that `error` stopped. ffmpeg's
    /// own errors say more than a stream that ends early does
    fn stopped(&mut self, error: muxkit::Error) -> MuxError {
        let error = MuxError::from(error);
        if matches!(error, MuxError::Cancelled) {
            return error;
        }

        // ffmpeg may wait on a pipe that nothing reads any more
        let _ = self.child().kill();
        let read = self.log.take().and_then(|log| log.join().ok());
        let _ = self.child().wait();
        match read {
            Some(read) if read.log.error_count > 0 => failed(&read.log),
            _ => match error {
                MuxError::Failed(reason) => {
                    MuxError::Failed(format!("ffmpeg's stream of the source: {reason}"))
                }
                other => other,
            },
        }
    }
}

/// The failure of an ffmpeg whose log is `log`
fn failed(log: &Log) -> MuxError {
    let errors = log.failure_errors();
    let reason = match errors.is_empty() {
        true => "it gave no reason".to_owned(),
        false => errors.join("; "),
    };

    MuxError::Failed(format!("ffmpeg did not read the source: {reason}"))
}

/// The failure of a read whose next time, `next`, lies more than half the
/// period of a transport stream's clock after `latest`, the latest before
/// it
fn stepped_back(latest: Duration, next: Duration) -> MuxError {
    MuxError::Failed(format!(
        "the source's times step back after {:.3} s, and ffmpeg's stream puts what follows {:.0} s \
         later",
        latest.as_secs_f64(),
        (next - latest).as_secs_f64()
    ))
}

impl Drop for Ffmpeg {
    fn drop(&mut self) {
        let mut child = self.child();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// The read of a file through ffmpeg's pipe: the tracks the reader was
/// asked for, in the pipe's order, at the times the file's move gives them.
/// A packet the move puts before 0 is left out
pub(super) struct PipedFile<'w, 'a> {
    stream: MatroskaStream<Heard<'w, 'a>>,
    ffmpeg: Ffmpeg,
    /// The index, in the file, of each track of the pipe. The pipe numbers
    /// its tracks from 1 in this order
    streams: Vec<u64>,
    labels: Vec<String>,
    /// The entry of each track of the pipe, as the output takes it
    entries: Vec<TrackEntry>,
    /// Whether the output states each track of the pipe a DefaultDuration
    /// in place of ffmpeg's
    restated: Vec<bool>,
    /// The TrackUID ffmpeg gave each track of the pipe. The stream's tags
    /// name a track by it
    uids: Vec<Option<u64>>,
    moved_nanos: i64,
    /// How many packets of each track the move put before 0
    left_out: Vec<u64>,
    subtitle_times: SubtitleTimes,
    /// The packets of a file of subtitles, read one ahead
    subtitles: Option<SubtitlesAhead>,
    ended: bool,
    /// How far ahead of the file's end the stream stopped, where the file
    /// ended with a packet without a time
    ended_untimed: Option<Duration>,
    /// The latest time of a packet of the stream, as ffmpeg's stream has
    /// it. `None` ahead of the first packet
    latest: Option<Duration>,
    file_length: u64,
    /// Where the file starts, in its own times
    starts: Duration,
    /// Where the file ends, in its own times
    ends: Option<Duration>,
    /// The bytes of the step's reads that ffmpeg's write of a scratch file
    /// counts for, ahead of the read of the file. 0 for a read of the pipe
    written_ahead: u64,
    /// The furthest byte of the file told of
    told: u64,
    watch: &'w Watch<'a>,
    /// How each track of the pipe times its packets
    sound: SoundClocks,
    clock: PipedClock,
    steps: StepsAhead,
    b_pictures: BPicturesRefused,
    /// The scratch file read, which is removed with the read. It is the
    /// last field, so the stream and ffmpeg let go of it first
    _scratch: Option<ScratchFile>,
}

/// The times of the packets of a pipe's subtitle tracks, as far as the
/// read of the pipe came
struct SubtitleTimes {
    /// Whether each track of the pipe is of subtitles
    of_subtitles: Vec<bool>,
    /// The time of the latest packet of each track of the pipe
    latest: Vec<Option<Duration>>,
    /// Whether a packet of a subtitle track lay at or before the packet
    /// before it on that track
    did_not_rise: bool,
}

impl SubtitleTimes {
    /// Takes `time` as the latest time of track `place` of the pipe, where
    /// the track is of subtitles
    fn record_packet_time(&mut self, place: usize, time: Duration) {
        if self.of_subtitles.get(place) != Some(&true) {
            return;
        }

        if let Some(latest) = self.latest.get_mut(place) {
            self.did_not_rise |= latest.is_some_and(|latest| time <= latest);
            *latest = Some(time);
        }
    }
}

/// Tells `watch` how far a read of a file of `file_length` bytes came, at
/// `time`. That is the share of the file's span, from its start to its end,
/// that `time` came to, after the `written_ahead` bytes that the write of a
/// scratch file counted for. `told` holds the bytes told before
fn tell_share(
    watch: &Watch<'_>,
    told: &mut u64,
    (file_length, written_ahead): (u64, u64),
    (starts, ends): (Duration, Option<Duration>),
    time: Duration,
) {
    if let Some(ends) = ends.filter(|ends| *ends > starts) {
        let span = (ends - starts).as_nanos();
        let come = time.saturating_sub(starts).as_nanos().min(span);
        let at = written_ahead + (u128::from(file_length) * come / span) as u64;
        if watch.telling.get() && at > *told {
            watch.tell(at - *told);
            *told = at;
        }
    }
}

impl<'w, 'a> PipedFile<'w, 'a> {
    /// Starts the ffmpeg that writes the streams `asked` of the file of
    /// `remuxing`, and reads its stream up to the first packet. The file is
    /// `file_length` bytes long.
    ///
    /// Where the read has a scratch file, ffmpeg writes the stream there,
    /// and the read of the file waits for ffmpeg's end. The write tells the
    /// progress of the read's first `file_length` bytes, and the read of
    /// the file the progress of as many more. A cancel kills ffmpeg
    pub(super) fn open(
        ffmpeg: &ToolProgram,
        remuxing: &Remuxing,
        asked: &[AskedOfPipe<'_>],
        file_length: u64,
        watch: &'w Watch<'a>,
    ) -> Result<PipedFile<'w, 'a>, MuxError> {
        let codec_of = |stream: u64| {
            let mut codecs = remuxing.codecs.iter();
            codecs
                .find(|(of, _)| *of == stream)
                .map(|(_, codec)| *codec)
        };
        let streams: Vec<PipedStream> = (asked.iter())
            .map(|asked| PipedStream {
                stream: asked.stream,
                codec: codec_of(asked.stream),
            })
            .collect();
        let scratch = remuxing.scratch.as_deref().map(ScratchFile::new);
        let (path, options) = (&remuxing.path, &remuxing.input_options);
        let args = match &scratch {
            Some(scratch) => matroska_file_args(path, options, &streams, scratch.path()),
            None => matroska_pipe_args(path, options, &streams),
        };
        let mut command = piped_command(ffmpeg, &[], &args);
        command.stdin(Stdio::null());
        let mut child = blocking_spawn_child(&mut command).map_err(|error| {
            MuxError::Failed(format!("ffmpeg did not start to read the source: {error}"))
        })?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let log = thread::spawn(move || read_log(stderr));
        let child = Arc::new(Mutex::new(child));
        watch.kill_at_cancel(&child);
        let mut ffmpeg = Ffmpeg {
            child,
            log: Some(log),
        };
        // a cancel ahead of the kill's watch kills no ffmpeg. The drop of
        // `ffmpeg` kills this one
        watch.hear()?;

        let starts = Duration::from_nanos(remuxing.starts_nanos);
        let ends = remuxing.ends_nanos.map(Duration::from_nanos);
        let output = match &scratch {
            None => FfmpegOutput::Pipe(stdout),
            Some(scratch) => {
                // ffmpeg's stdout carries its progress, and ends with ffmpeg
                let span = ends.map(|ends| ends.saturating_sub(starts));
                follow_the_write(stdout, span, file_length, watch)?;
                watch.hear()?;
                match File::open(scratch.path()) {
                    Ok(file) => FfmpegOutput::Scratch(file),
                    Err(error) => return Err(ffmpeg.stopped(error.into())),
                }
            }
        };
        let pipe = Heard {
            pipe: output,
            watch,
        };
        let stream = match MatroskaStream::open(pipe) {
            Ok(stream) => stream,
            Err(error) => return Err(ffmpeg.stopped(error)),
        };
        let mut entries = Vec::with_capacity(asked.len());
        let mut uids = Vec::with_capacity(asked.len());
        for (place, of_pipe) in asked.iter().enumerate() {
            let number = place as u64 + 1;
            let mut written = stream.tracks().iter();
            let entry = written.find(|entry| entry.number() == Some(number));
            uids.push(entry.and_then(TrackEntry::uid));
            let entry =
                entry.ok_or_else(|| muxkit::Error::Format(format!("it has no track {number}")));
            let entry = entry
                .and_then(as_the_output_takes_it)
                .and_then(|mut entry| {
                    without_kept_room(&mut entry);
                    aac_entry_as_mkvmerge_writes_it(&mut entry)?;
                    with_made_record(&mut entry, &remuxing.dolby_vision, of_pipe.stream);
                    Ok(entry)
                });
            match entry {
                Ok(entry) => entries.push(entry),
                Err(error) => return Err(ffmpeg.stopped(error)),
            }
        }

        let streams: Vec<u64> = asked.iter().map(|asked| asked.stream).collect();
        let sound = SoundClocks::new(&mut entries, &streams, &remuxing.sound, &remuxing.path);
        let sound = match sound {
            Ok(sound) => sound,
            Err(error) => return Err(ffmpeg.stopped(error)),
        };
        let subtitles = match remuxing.subtitles {
            Some(file) => match SubtitlesAhead::new(file, &mut entries) {
                Ok(ahead) => Some(ahead),
                Err(reason) => return Err(MuxError::Failed(reason)),
            },
            None => None,
        };

        let of_subtitles: Vec<bool> = (entries.iter())
            .map(|entry| {
                let track_type = entry.child(id::TRACK_TYPE);
                track_type.and_then(|data| read_uint(data).ok()) == Some(SUBTITLES)
            })
            .collect();
        let restated: Vec<bool> = (entries.iter().zip(1u64..))
            .map(|(entry, number)| {
                let mut written = stream.tracks().iter();
                let written = written.find(|written| written.number() == Some(number));
                written.and_then(TrackEntry::default_duration) != entry.default_duration()
            })
            .collect();
        let steps = StepsAhead::new(remuxing.clock, &entries);
        let b_pictures = BPicturesRefused::new(&entries, &streams, &remuxing.in_decode_order)?;

        Ok(PipedFile {
            stream,
            ffmpeg,
            streams,
            labels: asked.iter().map(|asked| asked.label.to_owned()).collect(),
            entries,
            restated,
            subtitle_times: SubtitleTimes {
                of_subtitles,
                latest: vec![None; asked.len()],
                did_not_rise: false,
            },
            subtitles,
            uids,
            moved_nanos: remuxing.moved_nanos,
            left_out: vec![0; asked.len()],
            ended: false,
            ended_untimed: None,
            latest: None,
            file_length,
            starts,
            ends,
            written_ahead: scratch.as_ref().map_or(0, |_| file_length),
            told: scratch.as_ref().map_or(0, |_| file_length),
            watch,
            sound,
            clock: remuxing.clock,
            steps,
            b_pictures,
            _scratch: scratch,
        })
    }

    /// The entry of the stream at index `stream` of the file
    pub(super) fn entry(&self, stream: u64) -> Option<&TrackEntry> {
        let place = self.streams.iter().position(|of| *of == stream)?;

        self.entries.get(place)
    }

    /// The TrackUID that the stream's tags name the stream at index
    /// `stream` of the file by
    pub(super) fn uid_in_stream(&self, stream: u64) -> Option<u64> {
        let place = self.streams.iter().position(|of| *of == stream)?;

        self.uids.get(place).copied().flatten()
    }

    pub(super) fn info(&self) -> &SegmentInfo {
        self.stream.info()
    }

    pub(super) fn chapters(&self) -> Option<&Chapters> {
        self.stream.chapters()
    }

    pub(super) fn tags(&self) -> Option<&Tags> {
        self.stream.tags()
    }

    /// The bytes of the step's reads that the read counts for: the file's,
    /// and as many more for ffmpeg's write of a scratch file
    pub(super) fn file_length(&self) -> u64 {
        self.written_ahead + self.file_length
    }

    /// `time` of the file as the output has it. `None` for a time the move
    /// puts before 0
    fn moved(&self, time: Duration) -> Option<Duration> {
        let nanos = i128::try_from(time.as_nanos()).ok()?;
        let moved = nanos + i128::from(self.moved_nanos);

        u64::try_from(moved).ok().map(Duration::from_nanos)
    }

    /// Reads on to the next packet the output takes. A file of subtitles
    /// has that packet read ahead, since a rule of its kind may leave a
    /// packet out. At the stream's end it waits for ffmpeg, whose failure
    /// fails the read
    fn settle(&mut self) -> Result<(), MuxError> {
        while !self.ended {
            if self
                .subtitles
                .as_ref()
                .is_some_and(|ahead| ahead.ahead().is_some())
            {
                break;
            }

            let time = match self.stream.next_time() {
                Ok(time) => time,
                Err(error) => return Err(self.ffmpeg.stopped(error)),
            };
            // the stream's reader gives a block before the stream's start
            // at 0, which is not where the file has it
            if let Some(met) = self.stream.take_warnings().first() {
                let reason = match met {
                    Warning::BeforeStart { by, .. } => {
                        format!(
                            "a packet lies {by:?} before 0, and a Matroska file has no time there"
                        )
                    }
                    other => other.to_string(),
                };
                return Err(self.ffmpeg.stopped(muxkit::Error::Format(reason)));
            }
            let Some(time) = time else {
                self.ended = true;
                let tail = self.cut_short_tail();
                let read = ReadOfStream {
                    at_the_end: tail.is_some(),
                    subtitle_did_not_rise: self.subtitle_times.did_not_rise,
                };
                let ends_untimed = self.ffmpeg.finish(read)?;
                self.ended_untimed = tail.filter(|_| ends_untimed);
                return Ok(());
            };
            // the first packet of the read has nothing to be compared with
            if let Some(latest) = self.latest
                && self.clock.wraps()
                && time > latest + HALF_A_CLOCK_PERIOD
            {
                return Err(stepped_back(latest, time));
            }

            let place = self.next_place()?;
            let label = self.labels.get(place).map_or("", String::as_str);
            self.steps.record_packet_time(place, time, label)?;
            self.latest = Some(self.latest.map_or(time, |latest| latest.max(time)));
            if self.moved(time).is_some() {
                // a packet of sound that holds no whole frame is left out
                match self.sound.left_out_without_a_frame(&mut self.stream) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }

                let Some(subtitles) = self.subtitles.as_mut() else {
                    break;
                };

                // a rule of the file's kind may leave the packet out
                match self.stream.next_packet() {
                    Ok(Some((number, packet))) => {
                        if !subtitles.read_ahead(number, &packet) {
                            let place = usize::try_from(number).unwrap_or(0).wrapping_sub(1);
                            self.subtitle_times.record_packet_time(place, packet.time);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }
                continue;
            }

            match self.stream.next_packet() {
                Ok(Some((number, packet))) => {
                    let place = usize::try_from(number).unwrap_or(0).wrapping_sub(1);
                    self.subtitle_times.record_packet_time(place, packet.time);
                    if let Some(left_out) = self.left_out.get_mut(place) {
                        *left_out += 1;
                    }
                }
                Ok(None) => {}
                Err(error) => return Err(self.ffmpeg.stopped(error)),
            }
        }

        Ok(())
    }

    /// How far ahead of the file's end the stream stopped, where that is no
    /// more than a cut inside the file's last frame leaves. That is a
    /// second at the most, and a twentieth of the file's length at the
    /// most. Both are in the file's own times, so the move of the kept
    /// tracks does not change them
    fn cut_short_tail(&self) -> Option<Duration> {
        let ends = self.ends?;
        let length = ends.saturating_sub(self.starts);
        let left = ends.saturating_sub(self.latest.unwrap_or(self.starts));
        let short = left <= CUT_SHORT_TAIL && left <= length / CUT_SHORT_TAIL_SHARE;

        short.then_some(left)
    }

    /// The time of the packet `next_packet` gives next. `None` at the end
    pub(super) fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        self.settle_blocks()?;
        if let Some((_, time)) = self.sound.next_block(self.ended) {
            return Ok(Some(time));
        }
        if let Some((_, time)) = self.subtitles.as_ref().and_then(SubtitlesAhead::ahead) {
            return Ok(self.moved(time));
        }
        if self.ended {
            return Ok(None);
        }

        let time = match self.stream.next_time() {
            Ok(time) => time.and_then(|time| self.moved(time)),
            Err(error) => return Err(self.ffmpeg.stopped(error)),
        };
        let place = self.next_place()?;

        time.map(|time| self.sound.time_of(place, time)).transpose()
    }

    /// The place among the pipe's tracks of the track of the stream's next
    /// packet
    fn next_place(&mut self) -> Result<usize, MuxError> {
        match self.stream.next_track() {
            Ok(number) => {
                let place = number.and_then(|number| usize::try_from(number).ok());
                Ok(place.unwrap_or(0).wrapping_sub(1))
            }
            Err(error) => Err(self.ffmpeg.stopped(error)),
        }
    }

    /// `settle`, and where the stream's next packet is of a track of PCM,
    /// reads on until a block of the track is whole. The PCM of a block may
    /// come in several packets of the stream. A packet may hold several
    /// blocks
    fn settle_blocks(&mut self) -> Result<(), MuxError> {
        loop {
            self.settle()?;
            let ahead = self.subtitles.as_ref().and_then(SubtitlesAhead::ahead);
            if self.ended || ahead.is_some() || self.sound.next_block(false).is_some() {
                return Ok(());
            }

            let place = self.next_place()?;
            if !self.sound.cuts_blocks(place) {
                return Ok(());
            }

            match self.stream.next_packet() {
                Ok(Some((_, packet))) => self.sound.take_pcm(place, &packet),
                Ok(None) => {}
                Err(error) => return Err(self.ffmpeg.stopped(error)),
            }
        }
    }

    /// The index, in the file, of the stream of the next packet
    pub(super) fn next_track(&mut self) -> Result<Option<u64>, MuxError> {
        self.settle_blocks()?;
        if let Some((place, _)) = self.sound.next_block(self.ended) {
            return Ok(self.streams.get(place).copied());
        }
        if let Some((number, _)) = self.subtitles.as_ref().and_then(SubtitlesAhead::ahead) {
            return Ok(self.stream_of(number));
        }
        if self.ended {
            return Ok(None);
        }

        match self.stream.next_track() {
            Ok(number) => Ok(number.and_then(|number| self.stream_of(number))),
            Err(error) => Err(self.ffmpeg.stopped(error)),
        }
    }

    /// The index, in the file, of the pipe's track `number`
    fn stream_of(&self, number: u64) -> Option<u64> {
        let place = usize::try_from(number.checked_sub(1)?).ok()?;

        self.streams.get(place).copied()
    }

    /// The next packet, with the index of its stream in the file
    pub(super) fn next_packet(&mut self) -> Result<Option<(u64, Packet<'_>)>, MuxError> {
        self.settle_blocks()?;
        let the_end = self.ended;
        if let Some((place, time)) = self.sound.next_block(the_end) {
            let span = (self.starts, self.ends);
            let lengths = (self.file_length, self.written_ahead);
            tell_share(self.watch, &mut self.told, lengths, span, time);
            let stream = self.streams.get(place).copied();
            let block = self.sound.give_block(place, the_end);
            return Ok(stream.zip(block));
        }
        let ahead = self.subtitles.as_mut().and_then(SubtitlesAhead::take);
        if ahead.is_none() && self.ended {
            return Ok(None);
        }

        let moved_nanos = self.moved_nanos;
        let next = match ahead {
            Some(ahead) => Some(ahead),
            None => match self.stream.next_packet() {
                Ok(next) => next,
                Err(error) => return Err(self.ffmpeg.stopped(error)),
            },
        };
        let Some((number, mut packet)) = next else {
            return Ok(None);
        };
        let place = usize::try_from(number).unwrap_or(0).wrapping_sub(1);
        let Some(stream) = self.streams.get(place) else {
            let reason = format!("ffmpeg's stream has a packet of a track {number}");
            return Err(MuxError::Failed(reason));
        };
        self.subtitle_times.record_packet_time(place, packet.time);
        let label = self.labels.get(place).map_or("", String::as_str);
        self.b_pictures.count(place, &packet, label)?;
        if self.restated.get(place) == Some(&true) {
            piped_entry::last_by_the_restated_default(&mut packet);
        }

        let span = (self.starts, self.ends);
        let lengths = (self.file_length, self.written_ahead);
        tell_share(self.watch, &mut self.told, lengths, span, packet.time);

        // `settle` left out each packet the move puts before 0
        let nanos = packet.time.as_nanos() as i128 + i128::from(moved_nanos);
        packet.time = Duration::from_nanos(u64::try_from(nanos).unwrap_or(0));
        self.sound.count(place, &mut packet)?;

        Ok(Some((*stream, packet)))
    }

    /// What the read left out
    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(left) = self.ended_untimed.take() {
            warnings.push(format!(
                "ffmpeg read the source to {} ms before its end, where a frame has no time. Its \
                 tracks end there",
                left.as_millis()
            ));
        }

        for (label, left_out) in self.labels.iter().zip(&mut self.left_out) {
            let packets = match std::mem::take(left_out) {
                0 => continue,
                1 => "1 packet".to_owned(),
                count => format!("{count} packets"),
            };
            warnings.push(format!(
                "track {label}: {packets} before the output's start left out"
            ));
        }
        warnings.extend(self.sound.take_warnings(&self.labels));

        warnings
    }
}

/// `written`, an entry of ffmpeg's stream, as the output takes it.
///
/// It states no flag. The plan sets each flag the output has.
///
/// Its language is in both of its forms. ffmpeg writes the code of ISO
/// 639-2 alone. Where ffmpeg lists the codes of a transport stream's
/// descriptor, `eng,fre`, the first is the track's language. A code that
/// names no language is `und`, as mkvmerge writes it.
///
/// Its display size is in pixels, as mkvmerge writes it. ffmpeg writes an
/// anamorphic picture's display size as a ratio.
///
/// It states a bit depth for PCM, FLAC, TTA and WavPack, as mkvmerge writes
/// it. ffmpeg writes the width of its decoder's samples for any other
/// audio: 32 for AC-3.
///
/// Its Dolby Vision record is as mkvmerge writes one
/// (`record_as_mkvmerge_writes_it`).
///
/// The DefaultDuration of an MPEG-1 or MPEG-2 picture, a display size that
/// is not known and the CodecPrivate of MPEG audio are as mkvmerge writes
/// them (`piped_entry`).
///
/// Fails for a track of H.264 or HEVC without a CodecPrivate. ffmpeg makes
/// one of a transport stream's frames with its `extract_extradata` filter.
/// A build without that filter writes the frames as the stream has them,
/// behind start codes, which no reader of the output takes
pub(super) fn as_the_output_takes_it(written: &TrackEntry) -> Result<TrackEntry, muxkit::Error> {
    let mut data = Vec::with_capacity(written.data().len());
    for child in children(written.data())? {
        if child.header.id != id::BLOCK_ADDITION_MAPPING {
            data.extend_from_slice(child.bytes);
            continue;
        }

        let fields = children(child.data)?;
        let of_type = fields
            .iter()
            .find(|field| field.header.id == id::BLOCK_ADD_ID_TYPE);
        let id_type = of_type.and_then(|field| read_uint(field.data).ok());
        let mut mapping = Vec::with_capacity(child.data.len());
        for field in fields {
            let record = (field.header.id == id::BLOCK_ADD_ID_EXTRA_DATA)
                .then(|| record_as_mkvmerge_writes_it(id_type?, field.data))
                .flatten();
            match record {
                Some(record) => write_element(&mut mapping, field.header.id, &record),
                None => mapping.extend_from_slice(field.bytes),
            }
        }
        write_element(&mut data, id::BLOCK_ADDITION_MAPPING, &mapping);
    }

    let mut entry = TrackEntry::from_source(&data)?;
    for flag in FLAGS {
        entry.set_child(flag, None);
    }

    let text = |data: &[u8]| {
        let text = String::from_utf8_lossy(data);
        text.trim_end_matches('\0').to_owned()
    };
    if let Some(codes) = written.child(id::LANGUAGE).map(text) {
        let first = codes.split(',').next().unwrap_or_default();
        let undetermined = || (UNDETERMINED.to_owned(), UNDETERMINED.to_owned());
        let (iso_639_2, bcp47) =
            languages::matroska_forms_of_a_language(first).unwrap_or_else(undetermined);
        entry.set_language(&Language { iso_639_2, bcp47 });
    }

    let in_pixels = written.child(id::VIDEO).map(display_size_in_pixels);
    if let Some(video) = in_pixels.transpose()?.flatten() {
        entry.set_child(id::VIDEO, Some(&video));
    }
    piped_entry::leave_out_an_unknown_display_unit(&mut entry)?;
    piped_entry::restate_the_mpeg_video_default_duration(&mut entry);
    piped_entry::leave_out_the_codec_private_of_mpeg_audio(&mut entry);

    let codec_id = written.child(id::CODEC_ID).map(text).unwrap_or_default();
    let configured = written
        .codec_private()
        .is_some_and(|private| !private.is_empty());
    if CONFIGURED_CODEC_IDS.contains(&&codec_id[..]) && !configured {
        let reason = format!("ffmpeg gave its {codec_id} track no CodecPrivate");
        return Err(muxkit::Error::Format(reason));
    }

    let sampled = codec_id.starts_with("A_PCM/") || SAMPLED_CODEC_IDS.contains(&&codec_id[..]);
    if let Some(audio) = written.child(id::AUDIO).filter(|_| !sampled) {
        let mut master = Vec::with_capacity(audio.len());
        for child in children(audio)? {
            if child.header.id != id::BIT_DEPTH {
                master.extend_from_slice(child.bytes);
            }
        }
        entry.set_child(id::AUDIO, Some(&master));
    }

    Ok(entry)
}

/// `video`, the data of an entry's Video master, with its display size in
/// pixels, where the master gives it as a ratio. `None` where the master
/// gives it in pixels.
///
/// The display height is the picture's height, its crops taken off. The
/// display width is the width the ratio gives that height, to the nearest
/// pixel. mkvmerge writes 1047 by 576 for a picture of 720 by 576 at
/// 20:11. A DisplayUnit of pixels is the default (RFC 9559, 5.1.4.1.28.14)
fn display_size_in_pixels(video: &[u8]) -> Result<Option<Vec<u8>>, muxkit::Error> {
    let fields = children(video)?;
    let value = |id: id::Id| {
        let field = fields.iter().find(|field| field.header.id == id);
        field.and_then(|field| read_uint(field.data).ok())
    };
    if value(id::DISPLAY_UNIT) != Some(DISPLAY_ASPECT_RATIO) {
        return Ok(None);
    }

    let crops = value(id::PIXEL_CROP_TOP).unwrap_or(0) + value(id::PIXEL_CROP_BOTTOM).unwrap_or(0);
    let height = value(id::PIXEL_HEIGHT).and_then(|height| height.checked_sub(crops));
    let ratio = value(id::DISPLAY_WIDTH).zip(value(id::DISPLAY_HEIGHT));
    let (Some(height), Some((wide, high))) = (height, ratio.filter(|(_, high)| *high > 0)) else {
        return Ok(None);
    };
    let width = (2 * height * wide + high) / (2 * high);
    let mut master = Vec::with_capacity(video.len());
    for field in &fields {
        match field.header.id {
            id::DISPLAY_UNIT => {}
            id::DISPLAY_WIDTH => write_uint(&mut master, id::DISPLAY_WIDTH, width),
            id::DISPLAY_HEIGHT => write_uint(&mut master, id::DISPLAY_HEIGHT, height),
            _ => master.extend_from_slice(field.bytes),
        }
    }

    Ok(Some(master))
}
