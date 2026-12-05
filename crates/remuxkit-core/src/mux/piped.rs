use std::fs::File;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use muxkit::ebml::read_uint;
use muxkit::{Chapters, MatroskaStream, Packet, SegmentInfo, Tags, TrackEntry, Warning, id};

use super::MuxError;
use super::held_pictures::HeldPictures;
use super::piped_clock::{ClockJumps, HALF_A_CLOCK_PERIOD, PipedClock};
use super::piped_decode_times::DecodeTimes;
use super::piped_entry::{self, as_the_output_takes_it};
use super::piped_ffmpeg::{Feed, Ffmpeg, FfmpegOutput, Heard, ReadOfStream};
use super::piped_joined::JoinedStream;
use super::piped_ogg::OggTrack;
use super::piped_record::with_made_record;
use super::piped_scratch::{
    ScratchFile, aac_entry_as_mkvmerge_writes_it, follow_the_write, without_kept_room,
};
use super::piped_sound::SoundClocks;
use super::piped_steps_back::{WrittenAhead, feed_with_steps_written_ahead};
use super::piped_subtitles::SubtitlesAhead;
use super::piped_text_copy::{WrittenTextCopy, write_text_copy};
use super::remuxing::{AskedOfPipe, MovedFrom, Remuxing};
use crate::backends::ffmpeg::{PipedInput, PipedStream, matroska_file_args, matroska_pipe_args};
use crate::tools::ToolProgram;
use crate::watched::Watch;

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

/// The ticks of a millisecond of a program stream's clock
const TICKS_PER_MILLISECOND: u64 = 90;

/// The nanoseconds of a millisecond
const NANOS_PER_MILLISECOND: i64 = 1_000_000;

/// The move of the file of `remuxing`, in nanoseconds, where `written` was
/// written ahead of its clock. A track's start in ffmpeg's stream is its
/// start in the file, plus the ticks added to its stream's times from its
/// first timed packet on. The earliest start is moved to 0. Where nothing
/// was added it is the move the plan gave.
///
/// The probe has a start that lies more than 60 s below the file's first
/// time a period of the clock later, as libavformat takes it. A time that
/// was added to lies past every time ahead of it, and ffmpeg's stream has
/// it as the clock has it. So such a track starts where the clock has its
/// first packet, plus the ticks added
fn moved_past_the_steps(remuxing: &Remuxing, written: &WrittenAhead) -> i64 {
    let start_millis = |from: &MovedFrom| {
        let added = from.stream_id.map_or(0, |id| written.added_at_first_of(id));
        let in_the_file = match added {
            0 => from.start_millis,
            _ => (from.start_millis_of_the_clock).unwrap_or(from.start_millis),
        };

        in_the_file + (added / TICKS_PER_MILLISECOND) as i64
    };
    let starts = remuxing.moved_from.iter().map(start_millis);

    match starts.min() {
        Some(earliest) => earliest.saturating_mul(-NANOS_PER_MILLISECOND),
        None => remuxing.moved_nanos,
    }
}

/// The failure of a read whose next time, `next`, lies more than half the
/// period of the clock after `latest`, the latest before it. libavformat
/// gives what follows a step back of a transport stream's or a program
/// stream's clock a period later, where the step lies more than 60 s below
/// the file's first time (`wrap_timestamp`, `libavformat/demux.c`). The read
/// closes such a step of a program stream's sound and picture as a jump
/// (`ClockJumps`)
fn stepped_back(latest: Duration, next: Duration) -> MuxError {
    MuxError::Failed(format!(
        "the source's times step back after {:.3} s, and ffmpeg's stream puts what follows {:.0} s \
         later",
        latest.as_secs_f64(),
        (next - latest).as_secs_f64()
    ))
}

/// The read of a file through ffmpeg's pipe: the tracks the reader was
/// asked for, in the pipe's order, at the times the file's move gives them.
/// A packet the move puts before 0 is left out, but of a track at decode
/// times (`DecodeTimes`). A subtitle that ffmpeg's stream has before 0 is
/// left out
pub(super) struct PipedFile<'w, 'a> {
    stream: JoinedStream<Heard<'w, 'a>>,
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
    decode_times: DecodeTimes,
    pictures: HeldPictures,
    /// The read of an Ogg file's one track
    ogg: Option<OggTrack>,
    /// What was written ahead of a program stream's clock on ffmpeg's
    /// stdin. The read closes each step back written as a jump
    clock_written_ahead: Arc<Mutex<WrittenAhead>>,
    /// The copy of the text that ffmpeg read, which is removed with the
    /// read. It follows the stream and ffmpeg, so ffmpeg lets go of it
    /// first
    _text_copy: Option<WrittenTextCopy>,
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
        let of_stream = |named: &[(u64, &'static str)], stream: u64| {
            let mut named = named.iter();
            named.find(|(of, _)| *of == stream).map(|(_, name)| *name)
        };
        let streams: Vec<PipedStream> = (asked.iter())
            .map(|asked| PipedStream {
                stream: asked.stream,
                codec: of_stream(&remuxing.codecs, asked.stream),
                filter: of_stream(&remuxing.filters, asked.stream),
                keeps_frames_ahead_of_a_keyframe: remuxing
                    .keeps_frames_ahead_of_a_keyframe(asked.stream),
            })
            .collect();
        let scratch = remuxing.scratch.as_deref().map(ScratchFile::new);
        // the copy is dropped after `ffmpeg`, which reads it
        let text_copy = (remuxing.text_copy.as_ref())
            .map(|copy| write_text_copy(&remuxing.path, copy))
            .transpose()?;
        let read = text_copy
            .as_ref()
            .map_or(&*remuxing.path, WrittenTextCopy::path);
        // remuxkit writes a program stream to ffmpeg's stdin, with its clock
        // written on ahead past each step back
        let clock_written_ahead = Arc::new(Mutex::new(WrittenAhead::default()));
        let (input, feed) = match remuxing.clock {
            PipedClock::ProgramStream => {
                let file = File::open(read)
                    .map_err(|error| format!("the source could not be read: {error}"))
                    .map_err(MuxError::Failed)?;
                let written = Arc::clone(&clock_written_ahead);
                let feed: Feed =
                    Box::new(move |stdin| feed_with_steps_written_ahead(file, stdin, &written));
                (PipedInput::ProgramStreamOnStdin, Some(feed))
            }
            _ => (PipedInput::File(read), None),
        };
        let options = &remuxing.input_options;
        let args = match &scratch {
            Some(scratch) => matroska_file_args(input, options, &streams, scratch.path()),
            None => matroska_pipe_args(input, options, &streams),
        };
        let labels = (asked.iter())
            .map(|asked| (asked.stream, asked.label.to_owned()))
            .collect();
        let (mut ffmpeg, stdout) = Ffmpeg::start(ffmpeg, &args, feed, labels, watch)?;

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
        // ffmpeg writes its stream's head once it has read a packet of each
        // stream it maps, so the times written ahead of each are known
        let moved_nanos = {
            let written = (clock_written_ahead.lock()).unwrap_or_else(PoisonError::into_inner);
            moved_past_the_steps(remuxing, &written)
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
        let format_lines = text_copy
            .as_ref()
            .map_or(&[][..], WrittenTextCopy::format_lines);
        let ogg = match (remuxing.clock, entries.first_mut()) {
            (PipedClock::OggGranules, Some(entry)) => {
                let uid = uids.first().copied().flatten();
                OggTrack::new(entry, uid, &remuxing.path, remuxing.ogg_packets)
            }
            _ => Ok(None),
        };
        let ogg = match ogg {
            Ok(ogg) => ogg,
            Err(error) => return Err(ffmpeg.stopped(error)),
        };
        let subtitles = match remuxing.subtitles {
            Some(file) => match SubtitlesAhead::new(file, &mut entries, format_lines) {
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
        let decode_times = DecodeTimes::new(&entries);
        let labels: Vec<&str> = asked.iter().map(|asked| asked.label).collect();
        // after `decode_times`, which takes ffmpeg's CodecIDs
        let pictures = HeldPictures::new(&mut entries, &streams, &labels, remuxing, file_length)?;
        let jumps = ClockJumps::new(remuxing.clock, &entries, moved_nanos);
        let stream = JoinedStream::new(stream, jumps);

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
            moved_nanos,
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
            decode_times,
            pictures,
            ogg,
            clock_written_ahead,
            _text_copy: text_copy,
            _scratch: scratch,
        })
    }

    /// Holds the frames that wait for their times, of a track timed by its
    /// headers, to `most_held_bytes` at the most. The read fails past it.
    /// The packets held after a jump of the file's clock are held to as many
    /// bytes (`JoinedStream::hold_at_most`)
    pub(super) fn hold_at_most(&mut self, most_held_bytes: u64) {
        self.pictures.hold_at_most(most_held_bytes);
        self.stream.hold_at_most(most_held_bytes);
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

    /// The stream's chapters. An Ogg file has none. The plan keeps mkvmerge
    /// for an Opus or a Vorbis stream whose comments name chapters, and
    /// mkvmerge reads no chapters of a FLAC stream's comments
    pub(super) fn chapters(&self) -> Option<&Chapters> {
        if self.ogg.is_some() {
            return None;
        }

        self.stream.chapters()
    }

    /// The stream's tags. An Ogg file's are the ones mkvmerge writes of its
    /// comments
    pub(super) fn tags(&self) -> Option<&Tags> {
        if let Some(ogg) = &self.ogg {
            return ogg.tags();
        }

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
    /// fails the read. A failure that ffmpeg's log tells before then fails
    /// the read at the next packet (`Ffmpeg::fail_where_heard`)
    fn settle(&mut self) -> Result<(), MuxError> {
        while !self.ended {
            if self
                .subtitles
                .as_ref()
                .is_some_and(|ahead| ahead.ahead().is_some())
            {
                break;
            }

            self.ffmpeg.fail_where_heard(ReadOfStream {
                at_the_end: false,
                subtitle_did_not_rise: self.subtitle_times.did_not_rise,
            })?;
            self.stream.place_next(&mut self.ffmpeg, &self.labels)?;
            let time = match self.stream.next_time() {
                Ok(time) => time,
                Err(error) => return Err(self.ffmpeg.stopped(error)),
            };
            // the stream's reader gives a block before the stream's start
            // at 0, which is not where the file has it. A Vorbis stream of
            // an Ogg file starts so, and is counted from 0
            let mut warnings = self.stream.take_warnings();
            let ogg = &mut self.ogg;
            warnings.retain(|met| {
                !ogg.as_mut()
                    .is_some_and(|ogg| ogg.takes_a_start_before_0(met))
            });
            // a subtitle before 0 is left out, as a SubRip cue or a script's
            // event that starts there
            let before_0 = |met: &Warning| matches!(met, Warning::BeforeStart { .. });
            let subtitle_before_0 = self.subtitles.is_some() && warnings.iter().any(before_0);
            warnings.retain(|met| !(subtitle_before_0 && before_0(met)));
            if let Some(met) = warnings.first() {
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
                self.sound.check_end_tags_cut()?;
                if let Some(ogg) = &self.ogg {
                    ogg.check_packets_given()?;
                }

                return Ok(());
            };
            // a packet of an Ogg file read ahead is not the last one
            if self.ogg.as_ref().is_some_and(OggTrack::holds_a_packet) {
                break;
            }
            // the first packet of the read has nothing to be compared with
            if let Some(latest) = self.latest
                && self.clock.wraps()
                && time > latest + HALF_A_CLOCK_PERIOD
            {
                return Err(stepped_back(latest, time));
            }

            let place = self.next_place()?;
            // the stream gives the subtitle before 0 at 0
            if subtitle_before_0 {
                match self.stream.next_packet() {
                    Ok(Some(_)) => {
                        if let Some(left_out) = self.left_out.get_mut(place) {
                            *left_out += 1;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }
                continue;
            }

            self.latest = Some(self.latest.map_or(time, |latest| latest.max(time)));
            let moved = self.decode_times.moved(place, time, self.moved_nanos);
            if moved.is_some() {
                // a packet of sound that holds no whole frame is left out
                match self.sound.left_out_without_a_frame(&mut self.stream, moved) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }
                // so is a FLAC file's last packet whose frame does not read
                match self
                    .sound
                    .left_out_as_an_unread_last_frame(&mut self.stream)
                {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }

                if let Some(ogg) = self.ogg.as_mut() {
                    match self.stream.next_packet() {
                        Ok(Some((_, packet))) => ogg.read_ahead(&packet)?,
                        Ok(None) => {}
                        Err(error) => return Err(self.ffmpeg.stopped(error)),
                    }
                    continue;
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
        let latest = self.stream.latest_read().unwrap_or(self.starts);
        let left = ends.saturating_sub(latest);
        let short = left <= CUT_SHORT_TAIL && left <= length / CUT_SHORT_TAIL_SHARE;

        short.then_some(left)
    }

    /// The time of the packet `next_packet` gives next. `None` at the end
    pub(super) fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        self.settle_blocks()?;
        if let Some((_, time)) = self.sound.next_block(self.ended) {
            return Ok(Some(time));
        }
        if let Some((_, time)) = self.pictures.next_frame() {
            return Ok(Some(time));
        }
        if let Some((place, time)) = self.pictures.next_other() {
            return self.sound.time_of(place, time).map(Some);
        }
        if let Some((_, time)) = self.subtitles.as_ref().and_then(SubtitlesAhead::ahead) {
            return Ok(self.moved(time));
        }
        if let Some(time) = self.ogg.as_ref().and_then(OggTrack::time_ahead) {
            return Ok(Some(time));
        }
        if self.ended {
            return Ok(None);
        }

        let time = match self.stream.next_time() {
            Ok(time) => time,
            Err(error) => return Err(self.ffmpeg.stopped(error)),
        };
        let place = self.next_place()?;
        let moved_nanos = self.moved_nanos;
        let time = time.and_then(|time| self.decode_times.moved(place, time, moved_nanos));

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
    /// blocks.
    ///
    /// Where the next packet is one of a sound track's first frames whose
    /// times ffmpeg's stream does not have right, reads on until their times
    /// are known (`HeldStart`).
    ///
    /// Where the next packet is of a track timed by its headers, reads on
    /// until the time of the track's next frame is known. An I or P frame's
    /// time comes with the next I or P frame.
    ///
    /// While a run of an AVI's H.264 waits for its next keyframe, the
    /// packets of the other tracks wait with it, and go out among its frames
    /// by their times (`AviPictures`)
    fn settle_blocks(&mut self) -> Result<(), MuxError> {
        loop {
            self.settle()?;
            if self.ended {
                self.pictures.end(&self.labels)?;
            }
            let ahead = self.subtitles.as_ref().and_then(SubtitlesAhead::ahead);
            if self.ended || ahead.is_some() || self.sound.next_block(false).is_some() {
                return Ok(());
            }
            if self.pictures.next_frame().is_some() || self.pictures.next_other().is_some() {
                return Ok(());
            }

            let place = self.next_place()?;
            // a track of PCM that ends before the file does gives its last
            // block once the stream's next packet lies a second past it, and
            // its block ahead of a gap in it before that packet. A track's
            // first frames held go out 2 s past them
            let time = match self.stream.next_time() {
                Ok(time) => time,
                Err(error) => return Err(self.ffmpeg.stopped(error)),
            };
            let moved_nanos = self.moved_nanos;
            if let Some(time) =
                time.and_then(|time| self.decode_times.moved(place, time, moved_nanos))
                && self.sound.end_held_behind(place, time)
            {
                continue;
            }
            // a picture timed by its headers waits for the frames after it,
            // and an AVI's picture for the frame after it
            if self.pictures.times(place) {
                let label = self.labels.get(place).map_or("", String::as_str);
                match self.stream.next_packet() {
                    Ok(Some((_, packet))) => {
                        let at = self.decode_times.moved(place, packet.time, moved_nanos);
                        self.pictures.take(place, &packet, at, label)?;
                    }
                    Ok(None) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }
                continue;
            }
            if !self.sound.holds(place) && !self.pictures.holds_a_run() {
                return Ok(());
            }
            if !self.sound.holds(place) {
                match self.stream.next_packet() {
                    Ok(Some((number, packet))) => {
                        let at = self.decode_times.moved(place, packet.time, moved_nanos);
                        let at = at.unwrap_or_default();
                        self.pictures.hold_other(place, number, &packet, at)?;
                    }
                    Ok(None) => {}
                    Err(error) => return Err(self.ffmpeg.stopped(error)),
                }
                continue;
            }

            match self.stream.next_packet() {
                Ok(Some((_, packet))) => {
                    let time = self.decode_times.moved(place, packet.time, moved_nanos);
                    let restated = self.restated.get(place) == Some(&true);
                    let time = time.unwrap_or_default();
                    self.sound.take(place, time, &packet, restated);
                }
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
        if let Some((place, _)) = self.pictures.next_frame() {
            return Ok(self.streams.get(place).copied());
        }
        if let Some((place, _)) = self.pictures.next_other() {
            return Ok(self.streams.get(place).copied());
        }
        if let Some((number, _)) = self.subtitles.as_ref().and_then(SubtitlesAhead::ahead) {
            return Ok(self.stream_of(number));
        }
        if self.ogg.as_ref().is_some_and(OggTrack::holds_a_packet) {
            return Ok(self.streams.first().copied());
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
        if let Some(packet) = self.ogg.as_mut().and_then(|ogg| ogg.take(the_end)) {
            let span = (self.starts, self.ends);
            let lengths = (self.file_length, self.written_ahead);
            tell_share(self.watch, &mut self.told, lengths, span, packet.time);
            return Ok(self.streams.first().map(|stream| (*stream, packet)));
        }
        if let Some((place, time)) = self.pictures.next_frame() {
            let span = (self.starts, self.ends);
            let lengths = (self.file_length, self.written_ahead);
            tell_share(self.watch, &mut self.told, lengths, span, time);
            let stream = self.streams.get(place).copied();
            let frame = self.pictures.give_frame(place);
            return Ok(stream.zip(frame));
        }
        let ahead = match self.subtitles.as_mut().and_then(SubtitlesAhead::take) {
            Some(ahead) => Some(ahead),
            None => self.pictures.take_other(),
        };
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
        self.decode_times
            .record_packet_time(place, packet.time, label)?;
        if self.restated.get(place) == Some(&true) {
            piped_entry::last_by_the_restated_default(&mut packet);
        }

        let span = (self.starts, self.ends);
        let lengths = (self.file_length, self.written_ahead);
        tell_share(self.watch, &mut self.told, lengths, span, packet.time);

        // `settle` left out each packet the move puts before 0, but of a
        // track at decode times, which goes out at 0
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
        let written = (self.clock_written_ahead.lock()).unwrap_or_else(PoisonError::into_inner);
        let jumps = self.stream.take_jump_warnings(&self.labels, &written.steps);
        drop(written);
        warnings.extend(jumps);
        warnings.extend(self.pictures.take_warnings(&self.labels));

        warnings
    }
}
