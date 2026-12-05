mod aac;
mod avc;
mod caf;
pub(crate) mod divisor;
mod framing;
#[cfg(test)]
mod framings_tests;
mod golomb;
mod hevc;
mod ivf;
#[cfg(test)]
mod mp4_against_mkvextract_tests;
mod mp4_source;
#[cfg(test)]
mod mp4_source_tests;
mod mpeg_video;
mod ogg;
#[cfg(test)]
mod ogg_and_caf_tests;
mod output_formats;
mod pgs;
mod raw;
#[cfg(test)]
mod source_read_tests;
mod srt;
mod ssa;
#[cfg(test)]
mod subtitle_framings_tests;
#[cfg(test)]
mod test_streams;
mod text;
mod vobsub;
mod wav;
mod webvtt;

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::read_uint;
use muxkit::encoding::Decoder;
use muxkit::{AttachedFile, Error, MatroskaFile, Packet, SourceTrack, TrackEntry, Warning, id};

use self::framing::{Framing, Writer};
use crate::dovi::job_outcome;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::spec::same_path;
use crate::watched::{Watch, Watched, heard_a_cancel};

pub(crate) use self::mp4_source::read_mp4_cover;
pub use self::output_formats::{
    Route, extension, files_written, holds_times, refused_format, route,
};
pub(crate) use self::vobsub::set_stop_delay;
pub(crate) use self::wav::codec_in_wav;

/// The write buffer of each file written
const WRITE_BUFFER: usize = 1 << 20;

/// The TrackType of a subtitle track
const SUBTITLE_TRACK_TYPE: u64 = 17;

/// Why an extraction stopped
#[derive(Debug, thiserror::Error)]
pub(crate) enum ExtractError {
    #[error("the extraction was cancelled")]
    Cancelled,
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The source is not Matroska as the reader reads it
    #[error("{0}")]
    Source(String),
    /// A track cannot be extracted, or holds a frame its file cannot
    /// take. `track` names it as messages do
    #[error("track {track} {reason}")]
    Track { track: String, reason: String },
    /// The attachment at `place`, from 1, cannot be extracted
    #[error("attachment {place} {reason}")]
    Attachment { place: u64, reason: String },
    /// `first` and `second` name a track or an attachment
    #[error("{first} and {second} would both be written to {}", path.display())]
    SamePath {
        first: String,
        second: String,
        path: PathBuf,
    },
}

impl From<Error> for ExtractError {
    fn from(error: Error) -> ExtractError {
        match error {
            Error::Io(error) if heard_a_cancel(&error) => ExtractError::Cancelled,
            Error::Io(error) => ExtractError::Io(error),
            Error::Format(reason) => ExtractError::Source(reason),
            // `of_read` names a track that is written by its label
            Error::Track { number, reason } => {
                ExtractError::Source(format!("the track of TrackNumber {number} {reason}"))
            }
        }
    }
}

/// A track to extract, and the file it goes to
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackExtraction {
    /// The TrackNumber of the track's entry
    pub(crate) number: u64,
    /// The track as messages name it, such as `2` or `A0`
    pub(crate) label: String,
    pub(crate) path: PathBuf,
    /// The kind of file `path` is
    pub(crate) file: TrackFile,
}

/// The kind of file a track is extracted to
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackFile {
    /// The file format of the track's codec
    OfCodec,
    /// A Matroska file of the track alone, under the track's entry. Its
    /// frames are as the source stores them, each at its time. mkvmerge
    /// reads it in place of a track it would misread
    Matroska,
}

/// An attachment to extract, and the file it goes to
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachmentExtraction {
    /// The AttachedFile's place in the file, from 1
    pub(crate) place: u64,
    pub(crate) path: PathBuf,
}

/// What one read of a Matroska or an MP4 file writes
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SourceExtraction {
    pub(crate) source: PathBuf,
    /// How the tracks of `source` are read and timed
    pub(crate) container: SourceContainer,
    pub(crate) tracks: Vec<TrackExtraction>,
    pub(crate) attachments: Vec<AttachmentExtraction>,
}

/// The container of the file an extraction reads
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SourceContainer {
    #[default]
    Matroska,
    /// An MP4 file, read by remuxkit's MP4 reader. Its attachments are its
    /// `covr` images
    Mp4 {
        /// Nanoseconds added to each track's times after its edit list. It
        /// is the move mkvmerge makes of the job's tracks of the file
        moved_nanos: i64,
    },
}

/// One frame of a track, its ContentEncodings undone
#[derive(Debug, Clone, Copy, Default)]
struct DecodedFrame<'a> {
    data: &'a [u8],
    /// Nanoseconds. The frames of a laced block share its duration evenly
    timestamp: i64,
    keyframe: bool,
    /// Nanoseconds. A frame of a laced block has its share. 0 without a
    /// BlockDuration or a DefaultDuration
    duration: u64,
    /// The CodecState of the frame's BlockGroup, as the reader gives it.
    /// Only the group's first frame has it
    codec_state: Option<&'a [u8]>,
    /// The first BlockAdditional of the frame's BlockGroup, as the reader
    /// gives it
    additions: Option<&'a [u8]>,
    /// Nanoseconds of padding at the frame's end, from its BlockGroup's
    /// DiscardPadding. Only a block's last frame has it
    discard_padding: i64,
}

impl DecodedFrame<'_> {
    /// The part of the frame from 0 on. `None` for a frame that ends at or
    /// before 0. A frame that starts before 0 starts at 0, shortened by the
    /// part before 0. A frame of no duration ends where it starts. So an SRT
    /// cue of no duration before 0 is left out, though the next cue's start
    /// would end it
    fn kept_from_0(self) -> Option<Self> {
        if self.timestamp >= 0 {
            return Some(self);
        }

        let end = i128::from(self.timestamp) + i128::from(self.duration);
        let duration = u64::try_from(end).ok().filter(|&end| end > 0)?;

        Some(DecodedFrame {
            timestamp: 0,
            duration,
            ..self
        })
    }
}

/// A track whose frames are written
struct TrackFrames {
    number: u64,
    /// The track as messages name it
    label: String,
}

/// A track checked for its extraction
struct Checked {
    track: TrackFrames,
    framing: Framing,
    /// The file the frames go into
    frames_path: PathBuf,
}

/// One track being written
struct Writing {
    track: TrackFrames,
    writer: Writer<BufWriter<File>>,
}

/// Writes the tracks and the attachments of `extraction` in one read of its
/// source. Every track is checked before any file is created. `cancel` is
/// heard at each read of a Matroska file's bytes, and once a frame of an
/// MP4 file. Returns the files' warnings, and those of a source that is
/// damaged or cut short
pub(crate) fn extract(
    extraction: &SourceExtraction,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, ExtractError> {
    match extraction.container {
        SourceContainer::Matroska => extract_matroska(extraction, progress, cancel),
        SourceContainer::Mp4 { moved_nanos } => {
            mp4_source::extract_mp4(extraction, moved_nanos, progress, cancel)
        }
    }
}

/// `extract` of a Matroska file
fn extract_matroska(
    extraction: &SourceExtraction,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, ExtractError> {
    // subtitles are read by the file's cue points where those list each of
    // their blocks. Cue points that then lead to no block are wrong, and
    // the files are written again from the read of every cluster
    if let Some(warnings) = extract_matroska_by(extraction, progress, cancel, true)? {
        return Ok(warnings);
    }
    let by_the_walk = extract_matroska_by(extraction, progress, cancel, false)?;

    Ok(by_the_walk.unwrap_or_default())
}

/// `extract` of a Matroska file, by its cue points where `by_cues` and
/// they list each block of the tracks. `None` once a cue point leads to no
/// block of its track: the files then hold what was written until then
fn extract_matroska_by(
    extraction: &SourceExtraction,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
    by_cues: bool,
) -> Result<Option<Vec<String>>, ExtractError> {
    let file = File::open(&extraction.source)?;
    let len = file.metadata()?.len();
    let watch = Watch::new(cancel, len, progress);
    let mut reader = MatroskaFile::open(Watched::new(file, &watch))?;
    // what the reader left out beside the clusters, such as Chapters that
    // do not read, is no part of what an extraction writes. What it left
    // out of Info or Tracks is
    let left_out = reader.take_warnings();
    let of_tracks = |warning: &&Warning| match warning {
        Warning::LeftOut { id, .. } => [id::TRACKS, id::TRACK_ENTRY].contains(id),
        _ => false,
    };
    let tracks_left_out = left_out.iter().find(of_tracks).map(ToString::to_string);
    // a track that goes into a Matroska file of its own goes as the source
    // stores it, under the entry the source has
    let as_stored = |request: &&TrackExtraction| request.file == TrackFile::Matroska;
    let as_stored: Vec<u64> = (extraction.tracks.iter())
        .filter(as_stored)
        .map(|request| request.number)
        .collect();
    reader.keep_encodings(&as_stored);

    let mut checked = Vec::with_capacity(extraction.tracks.len());
    let mut taken: Vec<(String, PathBuf)> = Vec::new();
    for request in &extraction.tracks {
        let refused = |reason| ExtractError::Track {
            track: request.label.clone(),
            reason,
        };
        let mut entries = reader.tracks().iter();
        let entry = entries
            .find(|entry| entry.number() == Some(request.number))
            .ok_or_else(|| {
                refused(match &tracks_left_out {
                    Some(left_out) => format!("is not among the tracks that read: {left_out}"),
                    None => "is not in the file".to_owned(),
                })
            })?;
        let track = SourceTrack::from_entry(entry.data())?;
        // the reader undoes the encodings it can, and its entry then names
        // none. One that is left names what the reader cannot undo
        let decoder = Decoder::new(&track.encodings).map_err(refused)?;
        checked.push(check_track(
            request,
            entry.data(),
            &track,
            decoder,
            &mut taken,
        )?);
    }

    let mut attached = Vec::with_capacity(extraction.attachments.len());
    for request in &extraction.attachments {
        let file = attachment_at(reader.attachments(), request.place)?;
        take_attachment_path(&mut taken, request)?;
        attached.push((file, &request.path));
    }

    for (file, path) in attached {
        let mut out = BufWriter::with_capacity(WRITE_BUFFER, File::create(path)?);
        reader.copy_attachment(&file, &mut out)?;
        out.flush()?;
    }

    let mut warnings = Vec::new();
    if !checked.is_empty() {
        // every time counts by Info's TimestampScale, which an Info that
        // does not read whole may have lost
        let of_times = |warning: &&Warning| match warning {
            Warning::LeftOut { id, .. } => *id == id::INFO,
            _ => false,
        };
        warnings.extend(left_out.iter().filter(of_times).map(ToString::to_string));
        watch.telling.set(true);
        let Some(written) = write_tracks(&mut reader, checked, by_cues)? else {
            return Ok(None);
        };
        warnings.extend(written);
    }
    watch.tell_the_end();

    Ok(Some(warnings))
}

/// The attachment at `place`, from 1, among `files`. Fails when the file
/// has none there, or one without data
fn attachment_at(files: &[AttachedFile], place: u64) -> Result<AttachedFile, ExtractError> {
    let found = files.iter().find(|file| file.place == place);

    found
        .filter(|file| file.data.is_some())
        .cloned()
        .ok_or_else(|| ExtractError::Attachment {
            place,
            reason: "is not in the file".to_owned(),
        })
}

/// Notes `files` as `name`'s. Fails when another took one of them
fn take_paths(
    taken: &mut Vec<(String, PathBuf)>,
    name: &str,
    files: &[PathBuf],
) -> Result<(), ExtractError> {
    for file in files {
        if let Some((other, _)) = taken.iter().find(|(_, path)| same_path(path, file)) {
            return Err(ExtractError::SamePath {
                first: other.clone(),
                second: name.to_owned(),
                path: file.clone(),
            });
        }
    }

    taken.extend(files.iter().map(|file| (name.to_owned(), file.clone())));

    Ok(())
}

/// Notes the path of `request` as its attachment's. Fails when another
/// took it
fn take_attachment_path(
    taken: &mut Vec<(String, PathBuf)>,
    request: &AttachmentExtraction,
) -> Result<(), ExtractError> {
    let name = format!("attachment {}", request.place);

    take_paths(taken, &name, std::slice::from_ref(&request.path))
}

/// `request`, a track whose entry's data is `entry`, checked for its file.
/// The entry gives `track`. `decoder` is of the encodings the reader left
/// on it, which its file's format has to undo itself. The paths it takes
/// go into `taken`. Fails for a codec with no file format
fn check_track(
    request: &TrackExtraction,
    entry: &[u8],
    track: &SourceTrack,
    decoder: Decoder,
    taken: &mut Vec<(String, PathBuf)>,
) -> Result<Checked, ExtractError> {
    let refused = |reason| ExtractError::Track {
        track: request.label.clone(),
        reason,
    };
    let framing = match request.file {
        TrackFile::OfCodec => Framing::of(track, &decoder, &request.path).map_err(refused)?,
        // the rule of when the frames came decoded under an entry that
        // declared encodings. The reader gives such a track as it is
        // stored, under its entry, so the rule is the job's alone now
        TrackFile::Matroska if !track.encodings.is_empty() => {
            return Err(refused(
                "is encoded, and goes into no Matroska file of its own".to_owned(),
            ));
        }
        TrackFile::Matroska => Framing::Matroska {
            entry: entry.to_vec(),
        },
    };
    let files = framing.files(&request.path);
    take_paths(taken, &format!("track {}", request.label), &files)?;

    Ok(Checked {
        track: TrackFrames {
            number: request.number,
            label: request.label.clone(),
        },
        framing,
        frames_path: files[0].clone(),
    })
}

/// The writer of the `checked` track, with its file made
fn open_writer(checked: Checked) -> Result<Writing, ExtractError> {
    let out = BufWriter::with_capacity(WRITE_BUFFER, File::create(&checked.frames_path)?);
    let track = checked.track;

    Ok(Writing {
        writer: Writer::new(checked.framing, track.number, &track.label, out)?,
        track,
    })
}

/// The writers of the `checked` tracks, each with its file made
fn open_writers(checked: Vec<Checked>) -> Result<Vec<Writing>, ExtractError> {
    checked.into_iter().map(open_writer).collect()
}

/// The file of one track, written from the packets that another step reads
/// and gives it. An extraction reads a track from its source. A track whose
/// packets a step changes on their way into the output is written from
/// those packets instead, so that its file holds what the output holds
pub(crate) struct TrackWriter {
    writing: Writing,
}

/// What the frames of the IVF file of a `TrackWriter` count their times in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IvfSteps {
    /// The steps of the track's frame rate, as an extraction of the track
    /// counts them
    OfTheTrack,
    /// The steps of the rate given, a numerator and a denominator: the rate
    /// of the IVF file the track is read from
    Of((u32, u32)),
    /// The steps the caller gives the frames once the file is written. The
    /// file is written at the rate given till then, where there is one
    GivenByTheCaller(Option<(u32, u32)>),
}

impl TrackWriter {
    /// Makes the file of `request`, a track whose entry is `entry`. The
    /// entry is the one that fits the packets `write` is given. An IVF
    /// file's frames count their times in `ivf_steps`. Fails for a codec with
    /// no file format
    pub(crate) fn create(
        request: &TrackExtraction,
        entry: &TrackEntry,
        ivf_steps: IvfSteps,
    ) -> Result<TrackWriter, ExtractError> {
        let refused = |reason| ExtractError::Track {
            track: request.label.clone(),
            reason,
        };
        let track = SourceTrack::from_entry(entry.data())?;
        let decoder = Decoder::new(&track.encodings).map_err(refused)?;
        let mut checked = check_track(request, entry.data(), &track, decoder, &mut Vec::new())?;
        if let Framing::Ivf(header, _) = &mut checked.framing {
            *header = match ivf_steps {
                IvfSteps::OfTheTrack => *header,
                IvfSteps::Of(rate) => header.at_rate(rate),
                IvfSteps::GivenByTheCaller(rate) => rate
                    .map_or(*header, |rate| header.at_rate(rate))
                    .retimed_by_the_caller(),
            };
        }

        Ok(TrackWriter {
            writing: open_writer(checked)?,
        })
    }

    /// Writes the frames of `packet`, each at the time the packet gives it
    pub(crate) fn write(&mut self, packet: &Packet) -> Result<(), ExtractError> {
        self.writing.write_packet(packet, Duration::ZERO)
    }

    /// Ends the file. Returns its warnings
    pub(crate) fn finish(self) -> Result<Vec<String>, ExtractError> {
        finish_writers(vec![self.writing])
    }
}

/// Ends the file of each of `writing`. Returns the files' warnings
fn finish_writers(writing: Vec<Writing>) -> Result<Vec<String>, ExtractError> {
    let mut warnings = Vec::new();
    for track in writing {
        warnings.extend(track.writer.finish(&track.track.label)?);
    }

    Ok(warnings)
}

/// `error` of a read of the tracks of `writing`, with the track it names
/// named as messages name it
fn of_read(error: Error, writing: &[Writing]) -> ExtractError {
    let label_of = |number| {
        let track = writing.iter().find(|w| w.track.number == number);
        track.map(|w| w.track.label.clone())
    };

    match error {
        Error::Track { number, reason } => match label_of(number) {
            Some(track) => ExtractError::Track { track, reason },
            None => Error::Track { number, reason }.into(),
        },
        error => error.into(),
    }
}

/// How many blocks the track of `entry` has, where it is a subtitle track
/// whose statistics are the file's own: the tag that counts its frames
/// names the file's WritingApp as the app that counted them. Statistics
/// another app counted came with the track from another file, and may
/// count blocks that this file does not have.
///
/// A reader goes by a file's cue points for a track only where they list
/// this many blocks of it (`MatroskaFile::read_by_cues`). That pays for
/// subtitles, which are a few blocks among the many of a film: the walk of
/// the clusters for them reads the head of every block
pub(crate) fn subtitle_blocks_counted<R: Read + Seek>(
    file: &MatroskaFile<R>,
    entry: &TrackEntry,
) -> Option<u64> {
    let track_type = entry.child(id::TRACK_TYPE);
    if track_type.and_then(|data| read_uint(data).ok()) != Some(SUBTITLE_TRACK_TYPE) {
        return None;
    }

    let statistics = file.tags()?.simple_tags_of_track(entry.uid()?);
    let value = |name: &str| {
        let tag = statistics.iter().find(|(tag, _)| tag == name);
        tag.map(|(_, value)| value.as_str())
    };
    let app = file.info().writing_app.as_deref()?;
    if value("_STATISTICS_WRITING_APP") != Some(app) {
        return None;
    }

    value("NUMBER_OF_FRAMES")?.parse().ok()
}

/// Writes the frames of the `checked` tracks from the clusters `reader`
/// reads, or by the file's cue points where `by_cues` and they list each
/// block of the tracks. Returns the files' warnings, and those of the
/// read. `None` once a cue point leads to no block of its track. The
/// source hears the cancel and tells the progress, at each read of its
/// bytes
fn write_tracks(
    reader: &mut MatroskaFile<Watched>,
    checked: Vec<Checked>,
    by_cues: bool,
) -> Result<Option<Vec<String>>, ExtractError> {
    let mut writing = open_writers(checked)?;
    let numbers: Vec<u64> = writing.iter().map(|w| w.track.number).collect();
    // subtitles alone are read by the file's cue points, where those list
    // each of their blocks
    let counted = numbers.iter().map(|number| {
        let mut entries = reader.tracks().iter();
        let entry = entries.find(|entry| entry.number() == Some(*number))?;
        Some((*number, subtitle_blocks_counted(reader, entry)?))
    });
    let counted: Option<Vec<(u64, u64)>> = counted.collect();
    let by_cues = match counted.filter(|counted| by_cues && !counted.is_empty()) {
        Some(counted) => reader.read_by_cues(&counted)?,
        None => false,
    };
    if !by_cues {
        reader.read_tracks(&numbers);
    }
    // a file that is written keeps the source's times. The move is taken
    // off each packet again, so the reader makes the one that needs no look
    // at the clusters for a block before 0
    let moved_by = reader.move_by_the_most();
    loop {
        // the read of the next packet fails here, where nothing of the
        // reader is borrowed yet
        match reader.next_time() {
            Ok(_) => {}
            Err(_) if reader.a_cue_point_led_astray() => return Ok(None),
            Err(error) => return Err(of_read(error, &writing)),
        }
        let read = reader.next_packet();
        let Some((number, packet)) = read.map_err(|error| of_read(error, &writing))? else {
            break;
        };
        for track in writing.iter_mut().filter(|w| w.track.number == number) {
            track.write_packet(&packet, moved_by)?;
        }
    }

    let mut warnings: Vec<String> = (reader.take_warnings().iter())
        .map(ToString::to_string)
        .collect();
    warnings.extend(finish_writers(writing)?);

    Ok(Some(warnings))
}

/// The data of the attachment at `place`, from 1, of the Matroska file
/// `source`. Fails for one of more than `most` bytes
pub(crate) fn read_attachment(
    source: &Path,
    place: u64,
    most: u64,
) -> Result<Vec<u8>, ExtractError> {
    let mut reader = MatroskaFile::open(File::open(source)?)?;
    let file = attachment_at(reader.attachments(), place)?;
    let length = (file.data.as_ref()).map_or(0, |data| data.end.saturating_sub(data.start));
    if length > most {
        return Err(ExtractError::Attachment {
            place,
            reason: "is too large to read".to_owned(),
        });
    }

    let mut bytes = Vec::new();
    reader.copy_attachment(&file, &mut bytes)?;

    Ok(bytes)
}

/// `extract` as a step of a job
pub(crate) fn run(extraction: &SourceExtraction, sink: &Sink) -> Result<JobOutcome, JobError> {
    match extract(extraction, &mut |p| sink.progress(p), sink.cancel()) {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
        Err(ExtractError::Cancelled) => Err(JobError::Cancelled),
        Err(ExtractError::Io(error)) => Err(JobError::ExtractIo(error)),
        Err(error) => {
            let message = error.to_string();
            sink.error(message.clone());
            Err(JobError::Extract {
                errors: vec![message],
            })
        }
    }
}

impl Writing {
    /// Hands the frames of `packet` to the writer, at the source's times:
    /// the reader moved each time later by `moved_by`. The frames of a
    /// laced block share its duration evenly
    fn write_packet(&mut self, packet: &Packet, moved_by: Duration) -> Result<(), ExtractError> {
        let frames = packet.frames.count();
        let count = frames as i128;
        let nanos = |duration: Duration| i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX);
        let duration = packet.duration.map_or(0, nanos);
        let timestamp = nanos(packet.time) - nanos(moved_by);
        // the first BlockAdditional, whatever its BlockAddID
        let additions = packet
            .additions
            .iter()
            .next()
            .map(|(_, additional)| additional);
        let discard_padding = packet.discard_padding.unwrap_or(0);

        let last = frames.saturating_sub(1);
        for (index, data) in packet.frames.iter().enumerate() {
            let offset = (index as i128).saturating_mul(duration) / count;
            self.writer.frame(DecodedFrame {
                data,
                timestamp: clamped(timestamp.saturating_add(offset)),
                keyframe: packet.keyframe,
                duration: u64::try_from(duration / count).unwrap_or(u64::MAX),
                codec_state: packet.codec_state.filter(|_| index == 0),
                additions,
                discard_padding: if index == last { discard_padding } else { 0 },
            })?;
        }

        Ok(())
    }
}

fn clamped(value: i128) -> i64 {
    value.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use muxkit::id;

    use super::test_streams::{Case, entry, file, tracks_of};
    use super::*;
    use crate::testing::{Element, cluster, matroska, simple_block};

    fn track(number: u64, codec_id: &str) -> SourceTrack {
        SourceTrack {
            number,
            codec_id: codec_id.to_owned(),
            ..SourceTrack::default()
        }
    }

    /// `extract` of each of `requested` from a file of `entries` and one
    /// block of track 1. Returns the result and the files written
    fn extracted(
        entries: Vec<Element>,
        requested: &[u64],
        cancel: bool,
    ) -> (Result<Vec<String>, ExtractError>, Vec<Vec<u8>>) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        let case = Case {
            name: "in",
            entries,
            clusters: vec![cluster(0, vec![simple_block(1, 0, &[1])])],
            outputs: Vec::new(),
        };
        std::fs::write(&input, file(&case)).unwrap();
        let paths = (requested.iter().enumerate())
            .map(|(n, &number)| (number, dir.path().join(format!("{n}.out"))));
        let extraction = tracks_of(&input, paths);
        let result = extract(&extraction, &mut |_| {}, &AtomicBool::new(cancel));
        let written = (extraction.tracks.iter())
            .filter_map(|e| std::fs::read(&e.path).ok())
            .collect();

        (result, written)
    }

    #[test]
    fn the_raw_codecs_take_their_exact_ids() {
        for codec_id in [
            "A_AC3",
            "A_EAC3",
            "A_DTS",
            "A_MPEG/L1",
            "A_MPEG/L2",
            "A_MPEG/L3",
            "A_MLP",
            "A_TRUEHD",
        ] {
            let framing = Framing::of(&track(1, codec_id), &Decoder::default(), Path::new("out"));
            assert!(matches!(framing, Ok(Framing::Raw { .. })), "{codec_id}");
        }

        for codec_id in ["A_AC3/BSID9", "A_DTS/EXPRESS", "A_MPEG/L2.5", "V_THEORA"] {
            let refused = Framing::of(&track(1, codec_id), &Decoder::default(), Path::new("out"));
            assert!(refused.is_err(), "{codec_id}");
        }
    }

    #[test]
    fn a_track_that_cannot_be_extracted_fails_before_any_file_is_made() {
        let encrypted = Element::Master(
            id::CONTENT_ENCODINGS,
            vec![Element::Master(
                id::CONTENT_ENCODING,
                vec![Element::uint(id::CONTENT_ENCODING_TYPE, 1)],
            )],
        );
        for refused in [
            entry(2, 2, "A_DTS/EXPRESS", Vec::new()),
            entry(2, 2, "A_AC3", vec![encrypted]),
            entry(2, 2, "A_FLAC", Vec::new()),
            entry(2, 2, "A_PCM/INT/LIT", Vec::new()),
        ] {
            let entries = vec![entry(1, 2, "A_AC3", Vec::new()), refused];
            let (result, written) = extracted(entries, &[1, 2], false);
            let refused_track = |track: &str| track == "2";
            assert!(
                matches!(&result, Err(ExtractError::Track { track, .. }) if refused_track(track)),
                "{result:?}"
            );
            assert!(written.is_empty());
        }

        let entries = vec![entry(1, 2, "A_AC3", Vec::new())];
        let (result, written) = extracted(entries.clone(), &[1, 3], false);
        assert_eq!(
            result.unwrap_err().to_string(),
            "track 3 is not in the file"
        );
        assert!(written.is_empty());

        let (result, written) = extracted(entries, &[1, 1], false);
        assert!(result.is_ok(), "two files of one track");
        assert_eq!(written.len(), 2);
    }

    #[test]
    fn an_attachment_is_written_from_its_file_data() {
        let attached = |name: &str, data: &[u8]| {
            Element::Master(
                id::ATTACHED_FILE,
                vec![
                    Element::Data(id::FILE_NAME, name.as_bytes().to_vec()),
                    Element::Data(id::FILE_DATA, data.to_vec()),
                ],
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        let segment = vec![
            Element::Master(id::ATTACHMENTS, vec![attached("a.txt", b"first")]),
            cluster(0, Vec::new()),
            Element::Master(id::ATTACHMENTS, vec![attached("b.png", b"second")]),
        ];
        std::fs::write(&input, matroska(segment)).unwrap();
        let extraction = |place| SourceExtraction {
            source: input.clone(),
            attachments: vec![AttachmentExtraction {
                place,
                path: dir.path().join(format!("{place}.out")),
            }],
            ..SourceExtraction::default()
        };

        extract(&extraction(2), &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(dir.path().join("2.out")).unwrap(), b"second");
        let missing = extract(&extraction(3), &mut |_| {}, &AtomicBool::new(false));
        assert_eq!(
            missing.unwrap_err().to_string(),
            "attachment 3 is not in the file"
        );

        assert_eq!(read_attachment(&input, 1, 5).unwrap(), b"first");
        assert!(read_attachment(&input, 2, 5).is_err(), "more than the most");
    }

    #[test]
    fn a_cancelled_extraction_stops() {
        let entries = vec![entry(1, 2, "A_AC3", Vec::new())];
        let (result, _) = extracted(entries.clone(), &[1], true);
        assert!(matches!(result, Err(ExtractError::Cancelled)));

        let (result, written) = extracted(entries, &[1], false);
        assert!(result.unwrap().is_empty());
        assert_eq!(written, [[1]]);
    }
}
