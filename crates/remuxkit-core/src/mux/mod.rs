//! A new Matroska file written by remuxkit's own muxer

#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, BufWriter, Cursor, IntoInnerError, Read, Seek, SeekFrom};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use muxkit::ebml::children;
use muxkit::encoding::{ContentEncoding, unread_encoding};
use muxkit::{
    AddedAttachment, AttachedFile, Attachment, AttachmentData, BlockAdditionMapping, DocType,
    EntryEdits, Head, MatroskaFile, Muxer, MuxerOptions, Packet, Tags, TimestampScale, TrackEntry,
    TrackNumber, id,
};

use crate::backends::mkvmerge::font_media_type;
use crate::cover::attachment_media_type;
use crate::dovi::{Progress, job_outcome};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::spec::Edit;
use crate::watched::{Watch, Watched, heard_a_cancel};

/// The write buffer of the output
const WRITE_BUFFER: usize = 1 << 20;

/// The bytes of an attached file's start that its media type is told by
const START_BYTES: u64 = 64;

/// The media type of a kept attachment whose own a FileMediaType cannot
/// hold
const UNTOLD_MEDIA_TYPE: &str = "application/octet-stream";

/// The BlockAddID under which a WebM file's blocks hold ITU-T T.35
/// metadata, and the BlockAddIDType that says so in a Matroska file
const T35_BLOCK_ADD_ID: u64 = 4;
const T35_MAPPING_TYPE: u64 = 4;

/// A new Matroska file of tracks of one Matroska file, each as the file
/// has it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mux {
    pub(crate) input: PathBuf,
    pub(crate) output: PathBuf,
    /// The output's tracks, in its order
    pub(crate) tracks: Vec<MuxedTrack>,
    pub(crate) title: Edit<String>,
    pub(crate) keep_chapters: bool,
    /// The files attached. The output holds them ahead of the kept
    /// attachments, as mkvmerge and the copy do
    pub(crate) attached: Vec<AddedAttachment>,
    /// The places of the input's attachments the output keeps
    pub(crate) kept_attachments: Vec<u64>,
}

/// A track of the input that the output keeps
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MuxedTrack {
    /// The TrackNumber of its entry in the input
    pub(crate) number: u64,
    /// The track as messages name it, such as `2`
    pub(crate) label: String,
    /// The TrackUID the output gives it
    pub(crate) uid: u64,
    /// Whether the plan drew `uid`, for a track that has none in the
    /// input, or one that an earlier track of the output has
    pub(crate) drawn: bool,
    pub(crate) entry: EntryEdits,
}

/// Why a mux wrote no file
#[derive(Debug, thiserror::Error)]
pub(crate) enum MuxError {
    #[error("the mux was cancelled")]
    Cancelled,
    #[error(transparent)]
    Io(io::Error),
    #[error("{0}")]
    Failed(String),
}

impl From<io::Error> for MuxError {
    fn from(error: io::Error) -> MuxError {
        match heard_a_cancel(&error) {
            true => MuxError::Cancelled,
            false => MuxError::Io(error),
        }
    }
}

impl From<muxkit::Error> for MuxError {
    fn from(error: muxkit::Error) -> MuxError {
        match error {
            muxkit::Error::Io(error) => error.into(),
            other => MuxError::Failed(other.to_string()),
        }
    }
}

impl<W> From<IntoInnerError<W>> for MuxError {
    fn from(error: IntoInnerError<W>) -> MuxError {
        error.into_error().into()
    }
}

/// Bytes of the input, read through the one handle its kept attachments
/// share. A handle each would run a file of a few hundred fonts into the
/// system's limit of open files
struct Part {
    file: Arc<Mutex<File>>,
    at: u64,
    end: u64,
}

impl Read for Part {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let most = (self.end - self.at).min(bytes.len() as u64) as usize;
        if most == 0 {
            return Ok(0);
        }

        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        file.seek(SeekFrom::Start(self.at))?;
        let read = file.read(&mut bytes[..most])?;
        self.at += read as u64;

        Ok(read)
    }
}

/// What the packets given of a track add up to, counted as the muxer
/// counts what it writes
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Given {
    frames: u64,
    bytes: u64,
}

impl Given {
    fn add(&mut self, packet: &Packet<'_>) {
        let frames = packet.frames.iter().map(|frame| frame.len() as u64);
        let additions = packet.additions.iter().map(|(_, data)| data.len() as u64);

        self.frames += packet.frames.count() as u64;
        self.bytes += frames.chain(additions).sum::<u64>();
    }
}

/// A track the output keeps, as the mux of its packets needs it
struct Kept<'a> {
    planned: &'a MuxedTrack,
    /// Its number in the output
    number: TrackNumber,
    /// Its entry as the output has it, but for what the muxer sets itself
    entry: TrackEntry,
    /// Whether its entry has yet to say what the BlockMores of BlockAddID 4
    /// hold. Those of a WebM file hold ITU-T T.35 metadata, HDR10+ for
    /// one, and its entries do not say so. A Matroska file's have to: a
    /// reader goes by "the BlockAddIDType that is located in the
    /// TrackEntry" (RFC 9559, 5.1.3.5.2.3), and ffmpeg passes over a
    /// BlockMore it finds no mapping for. mkvmerge adds the mapping with
    /// the first such BlockMore (`src/input/r_matroska.cpp:331-349`)
    unmapped_t35: bool,
    given: Given,
}

/// What a job's output starts with
struct Start<'a> {
    head: Head,
    tracks: Vec<Kept<'a>>,
    /// Of what was left out
    warnings: Vec<String>,
}

/// The head of `job`'s output, read from `reader`: the title, the kept
/// tracks' entries under the plan's edits, the chapters and the tags
/// without what names a dropped track, and the attachments
fn start<'a>(
    job: &'a Mux,
    reader: &mut MatroskaFile<Watched<'_, '_>>,
) -> Result<Start<'a>, MuxError> {
    let mut warnings = Vec::new();
    let info = reader.info();
    let mut options = MuxerOptions::new(crate::APP);
    let title = match &job.title {
        Edit::Keep => info.title.clone(),
        Edit::Set(title) => Some(title.clone()),
        Edit::Clear => None,
    };
    options.title = title.filter(|title| !title.is_empty());
    // the input's own scale, so that every time passes unchanged
    if let Some(scale) = NonZeroU64::new(info.timestamp_scale) {
        options.timestamp_scale = TimestampScale::Nanos(scale);
    }
    let mut head = Head::new(options);
    let webm = reader.doc_type() == DocType::WebM;

    // a track whose encodings the reader cannot undo stays as it is
    // stored. The plan warns of an encoding the probe names
    // (`Warning::KeptEncoded`), and of no other
    let planned = |number: u64| job.tracks.iter().find(|track| track.number == number);
    let numbers: Vec<u64> = job.tracks.iter().map(|track| track.number).collect();
    reader.read_tracks(&numbers);
    let mut as_stored = Vec::new();
    for (number, reason) in reader.refused_encodings() {
        let Some(track) = planned(number) else {
            continue;
        };
        as_stored.push(number);
        let entry = reader.tracks().iter().find(|e| e.number() == Some(number));
        let encodings = entry.and_then(|entry| entry.child(id::CONTENT_ENCODINGS));
        let encodings = encodings.and_then(|data| ContentEncoding::read_all(data).ok());
        let named = encodings.unwrap_or_default();
        let named = named
            .iter()
            .any(|e| unread_encoding(e.kind, e.algorithm).is_some());
        if !named {
            warnings.push(format!(
                "track {} {reason}. The output holds it as it is stored",
                track.label
            ));
        }
    }
    reader.keep_encodings(&as_stored);

    // what names a track names it by the UID it has in the input. A track
    // whose UID the plan drew has none there that is its alone
    let kept_uids: Vec<u64> = (job.tracks.iter())
        .filter(|track| !track.drawn)
        .map(|track| track.uid)
        .collect();
    let mut tracks = Vec::with_capacity(job.tracks.len());
    for track in &job.tracks {
        let mut entries = reader.tracks().iter();
        let entry = entries.find(|entry| entry.number() == Some(track.number));
        let mut entry = entry.cloned().ok_or_else(|| {
            MuxError::Failed(format!("the source no longer has track {}", track.label))
        })?;
        for (flag, set) in &track.entry.flags {
            entry.set_flag(*flag, *set);
        }
        match &track.entry.name {
            Edit::Set(name) => entry.set_name(Some(name)),
            Edit::Clear => entry.set_name(None),
            Edit::Keep => {}
        }
        if let Some(language) = &track.entry.language {
            entry.set_language(language);
        }
        entry.retain_operation_tracks(&kept_uids)?;
        if track.drawn {
            entry.set_uid(track.uid);
        }

        let number = head.add_track(entry.clone())?;
        // verify expects the plan's UID of each track
        if head.track_uid(number) != Some(track.uid) {
            return Err(MuxError::Failed(format!(
                "track {} does not have the TrackUID it had when the job was planned",
                track.label
            )));
        }
        tracks.push(Kept {
            planned: track,
            number,
            unmapped_t35: webm && !entry.maps_block_add_id(T35_BLOCK_ADD_ID),
            entry,
            given: Given::default(),
        });
    }

    let kept_files = attachments(job, reader, &mut head, &mut warnings)?;

    // chapters that do not read whole are left out, and so is each tag
    // that does not, as the reader leaves out what it cannot read beside
    // the clusters
    let chapters = reader.chapters().filter(|_| job.keep_chapters).cloned();
    if let Some(mut chapters) = chapters {
        match chapters.retain_tracks(&kept_uids) {
            Ok(()) => head.set_chapters(chapters),
            Err(error) => warnings.push(format!(
                "the source's chapters do not read, and are left out: {error}"
            )),
        }
    }
    let tags = reader.tags().map(Tags::data).unwrap_or_default();
    for tag in children(tags).unwrap_or_default() {
        let edited = Tags::from_source(tag.bytes).and_then(|mut tag| {
            tag.retain_tracks(&kept_uids)?;
            if !job.keep_chapters {
                tag.remove_chapter_targets()?;
            }
            tag.retain_attachments(&kept_files)?;
            Ok(tag)
        });
        match edited {
            Ok(tag) if tag.is_empty() => {}
            Ok(tag) => head.add_tags(&tag),
            Err(error) => warnings.push(format!(
                "a tag of the source does not read, and is left out: {error}"
            )),
        }
    }

    Ok(Start {
        head,
        tracks,
        warnings,
    })
}

/// A file to attach, opened
struct Attached<'a> {
    added: &'a AddedAttachment,
    file: File,
    length: u64,
    /// The bytes the file starts with, which tell its media type
    start: Vec<u8>,
    /// The FileUID of the kept attachment the file is over again
    twin: Option<u64>,
}

/// Adds the attachments of `job` to `head`: the attached files, then the
/// kept ones of the input in its order. Returns the FileUIDs of the
/// input's attachments that the output holds a file under.
///
/// Two rules are mkvmerge's, which wrote these files before:
///
/// - a kept attachment's legacy font media type takes its current name
///   (`src/input/r_matroska.cpp:923`);
/// - a kept attachment that is an attached file over again is stored
///   once, as the attached file. It is one that has the attached file's
///   name, no description as that has none, and its bytes. mkvmerge goes
///   by the size and looks at no byte, and it takes the path it was given
///   for the attached file's name, so its rule holds for a file attached
///   by its bare name alone (`src/merge/mkvmerge.cpp:1764`,
///   `src/merge/output_control.cpp:386-394`). Here the file that is
///   stored takes the kept attachment's FileUID, so that a tag of the
///   attachment still names it, where mkvmerge draws a new one.
fn attachments(
    job: &Mux,
    reader: &mut MatroskaFile<Watched<'_, '_>>,
    head: &mut Head,
    warnings: &mut Vec<String>,
) -> Result<Vec<u64>, MuxError> {
    let kept = |file: &&AttachedFile| job.kept_attachments.contains(&file.place);
    let kept: Vec<AttachedFile> = (reader.attachments().iter())
        .filter(kept)
        // a probe lists no attachment without data
        .filter(|file| file.data.as_ref().is_some_and(|data| data.end > data.start))
        .cloned()
        .collect();
    let length_of = |file: &AttachedFile| file.data.as_ref().map_or(0, |d| d.end - d.start);
    let described =
        |file: &AttachedFile| file.description.as_deref().is_some_and(|d| !d.is_empty());

    let mut attached = Vec::with_capacity(job.attached.len());
    for added in &job.attached {
        let path = added.path.display();
        let named = |error: io::Error| io::Error::new(error.kind(), format!("{path}: {error}"));
        let mut file = File::open(&added.path).map_err(named)?;
        let length = file.metadata().map_err(named)?.len();
        // mkvmerge attaches no empty file, and a probe lists none
        if length == 0 {
            return Err(MuxError::Failed(format!("the file {path} is empty")));
        }
        let mut start = Vec::with_capacity(START_BYTES as usize);
        let read = (&mut file).take(START_BYTES).read_to_end(&mut start);
        read.map_err(named)?;

        // the kept attachment the file is over again, where no file
        // before it is that one
        let taken = |uid: Option<u64>| attached.iter().any(|a: &Attached| a.twin == uid);
        let alike = kept.iter().filter(|file| {
            let same_name = file.name.as_deref() == Some(added.name.as_str());
            same_name && length_of(file) == length && !described(file) && file.uid.is_some()
        });
        let mut twin = None;
        for file in alike.filter(|file| !taken(file.uid)) {
            let mut bytes = Vec::with_capacity(length as usize);
            reader.copy_attachment(file, &mut bytes)?;
            if std::fs::read(&added.path).map_err(named)? == bytes {
                twin = file.uid;
                break;
            }
        }
        attached.push(Attached {
            added,
            file,
            length,
            start,
            twin,
        });
    }

    let mut kept_files = Vec::new();
    let twins: Vec<u64> = attached.iter().filter_map(|a| a.twin).collect();
    for file in attached {
        let media_type = attachment_media_type(&file.added.path, &file.start);
        let uid = head.add_attachment(Attachment {
            name: file.added.name.clone(),
            media_type: media_type.to_owned(),
            description: None,
            uid: file.twin,
            data: AttachmentData::Stream {
                length: file.length,
                data: Box::new(Cursor::new(file.start).chain(file.file)),
            },
        })?;
        if file.twin == Some(uid) {
            kept_files.push(uid);
        }
    }

    let stored_already = |file: &&AttachedFile| file.uid.is_some_and(|uid| twins.contains(&uid));
    let mut rest = kept.iter().filter(|file| !stored_already(file)).peekable();
    if rest.peek().is_none() {
        return Ok(kept_files);
    }
    let source = Arc::new(Mutex::new(File::open(&job.input)?));
    for file in rest {
        let Some(data) = file.data.clone() else {
            continue;
        };
        let name = file.name.clone().unwrap_or_default();
        let stated = file.media_type.as_deref().unwrap_or_default();
        let printable = stated.bytes().all(|byte| (0x20..=0x7E).contains(&byte));
        let media_type = match printable {
            true => font_media_type(stated),
            false => {
                warnings.push(format!(
                    "the attachment {name:?} has the media type {stated:?}, which no \
                     FileMediaType holds. It is written as {UNTOLD_MEDIA_TYPE}"
                ));
                UNTOLD_MEDIA_TYPE
            }
        };
        let part = Part {
            file: Arc::clone(&source),
            at: data.start,
            end: data.end,
        };
        let uid = head.add_attachment(Attachment {
            name,
            media_type: media_type.to_owned(),
            description: file.description.clone().filter(|d| !d.is_empty()),
            uid: file.uid,
            data: AttachmentData::Stream {
                length: data.end - data.start,
                data: Box::new(part),
            },
        })?;
        if file.uid == Some(uid) {
            kept_files.push(uid);
        }
    }

    Ok(kept_files)
}

/// Writes the output of `job`. Blocks until the file is written. Each read
/// of the input hears `cancel`, and tells `progress` the share of the
/// input read. Returns the warnings of what the reader met in the input
/// and went on from, such as an end that is cut off.
///
/// A frame the reader cannot give, such as one of a zlib track that does
/// not inflate, fails the mux, and the message names the track. Leaving
/// the frame out would lose it without a word that anyone reads, and
/// mkvmerge wrote the file as far as that frame. The track can be dropped
pub(crate) fn mux(
    job: &Mux,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, MuxError> {
    // a file with a block before 0 has every track moved later, as
    // mkvmerge moves it. Few files hold one, and the look for it reads the
    // head of each block of the first half minute, a film's first 200 MB.
    // So the file is written as one that holds none, and written again
    // from its start, with the look, once such a block shows
    if let Some(warnings) = written(job, progress, cancel, false)? {
        return Ok(warnings);
    }

    Ok(written(job, progress, cancel, true)?.unwrap_or_default())
}

/// Writes the output of `job`, with the look for a block before 0 ahead
/// of the packets when `looked`. Without it, `None` once the read of the
/// packets meets such a block: the output then holds what was written
/// until then, at times that are not moved
fn written(
    job: &Mux,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
    looked: bool,
) -> Result<Option<Vec<String>>, MuxError> {
    let file = File::open(&job.input)?;
    let len = file.metadata()?.len();
    let watch = Watch {
        cancel,
        progress: RefCell::new(Progress::new(len, progress)),
        telling: Cell::new(false),
        furthest: Cell::new(0),
    };
    let watched = Watched {
        file,
        at: 0,
        watch: &watch,
    };
    // the reader buffers its own reads
    let mut reader = MatroskaFile::open(watched)?;
    let Start {
        head,
        mut tracks,
        mut warnings,
    } = start(job, &mut reader)?;
    if looked {
        reader.moved_by()?;
    } else {
        reader.look_as_blocks_are_read();
    }

    let output = BufWriter::with_capacity(WRITE_BUFFER, File::create(&job.output)?);
    let mut muxer = Muxer::start(output, head)?;
    watch.telling.set(true);
    loop {
        // the reader names a track by its TrackNumber, and a message by
        // the label the job has for it
        let next = reader.next_packet().map_err(|error| match error {
            muxkit::Error::Track { number, reason } => {
                let track = job.tracks.iter().find(|track| track.number == number);
                let label = track.map_or_else(|| number.to_string(), |t| t.label.clone());
                MuxError::Failed(format!("track {label} {reason}"))
            }
            other => other.into(),
        })?;
        let Some((number, packet)) = next else {
            break;
        };
        // a file has few tracks, and a list of them is searched faster
        // than a map is
        let found = tracks.iter_mut().find(|t| t.planned.number == number);
        let Some(track) = found else {
            continue;
        };
        if track.unmapped_t35 && packet.additions.get(T35_BLOCK_ADD_ID).is_some() {
            track.entry.add_mapping(&BlockAdditionMapping {
                id_value: Some(T35_BLOCK_ADD_ID),
                name: None,
                id_type: T35_MAPPING_TYPE,
                extra_data: Vec::new(),
            });
            muxer.replace_entry(track.number, track.entry.clone())?;
            track.unmapped_t35 = false;
        }
        muxer.write(track.number, &packet)?;
        track.given.add(&packet);
        if reader.met_a_block_before_0() {
            return Ok(None);
        }
    }
    // the block may be a dropped track's, behind the last packet given
    if reader.met_a_block_before_0() {
        return Ok(None);
    }
    let met = reader.take_warnings();
    warnings.extend(met.iter().map(ToString::to_string));

    let finished = muxer.finish()?;
    finished.output.into_inner()?;
    // the statistics the output states are the muxer's own count. This
    // one is of what the reader gave
    let counted = finished.tracks.iter().map(|track| Given {
        frames: track.frames,
        bytes: track.bytes,
    });
    for (track, counted) in tracks.iter().zip(counted) {
        if counted != track.given {
            return Err(MuxError::Failed(format!(
                "the source gave {} frames of {} bytes of track {}, and the output counts {} of \
                 {}",
                track.given.frames,
                track.given.bytes,
                track.planned.label,
                counted.frames,
                counted.bytes
            )));
        }
    }

    Ok(Some(warnings))
}

/// `mux` as a step of a job
pub(crate) fn run(job: &Mux, sink: &Sink) -> Result<JobOutcome, JobError> {
    match mux(job, &mut |share| sink.progress(share), sink.cancel()) {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
        Err(MuxError::Cancelled) => Err(JobError::Cancelled),
        Err(MuxError::Io(error)) => Err(JobError::MuxIo(error)),
        Err(error) => {
            let message = error.to_string();
            sink.error(message.clone());
            Err(JobError::Mux {
                errors: vec![message],
            })
        }
    }
}
