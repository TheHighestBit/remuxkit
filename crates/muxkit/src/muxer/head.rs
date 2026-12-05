use std::fmt;
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::time::SystemTime;

use crate::ebml::{Header, children, read_float, read_uint, write_element, write_uint};
use crate::id::{self, Id};
use crate::info::date_utc;
use crate::{Chapters, DocType, Error, Tags, TrackEntry, webm};

/// MuxingApp: the library that wrote the file
const MUXING_APP: &str = concat!("muxkit ", env!("CARGO_PKG_VERSION"));

/// The nanoseconds one tick lasts in a file with a video track and in a
/// WebM file, and Matroska's default
pub(super) const MILLISECOND: u64 = 1_000_000;

/// The most bytes an attachment holds. An element's size counts to 2^56 -
/// 2 (RFC 8794, 6.1), and the AttachedFile and the Attachments around the
/// data have to count theirs too
const MOST_ATTACHMENT_BYTES: u64 = 1 << 48;

/// Elements of Chapters that RFC 9559 does not have. A file that holds one
/// is of version 5: EditionDisplay, and ChapterSkipType in a ChapterAtom
const EDITION_DISPLAY: Id = 0x4520;
const CHAPTER_SKIP_TYPE: Id = 0x4588;

/// The nanoseconds one tick of the output lasts
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampScale {
    /// A millisecond with a video track, or with a track whose entry comes
    /// later, which may be one. Without either, a little under one sample
    /// of the audio track with the highest rate
    ByTracks,
    Nanos(NonZeroU64),
}

/// What a file says of itself, and how the muxer lays it out
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MuxerOptions {
    /// `DocType::WebM` writes a file by the WebM guidelines, which hold a
    /// muxer to more than RFC 9559 does.
    ///
    /// - A track is VP8, VP9 or AV1 video, or Vorbis or Opus audio. Any
    ///   other is refused.
    /// - A tick lasts a millisecond, and a `timestamp_scale` of anything
    ///   else is refused.
    /// - No block lies before the block written ahead of it. A packet that
    ///   would is refused, so the caller gives the packets of all tracks
    ///   in the order of their times.
    /// - The file has no SegmentUUID, no BlockAdditionMapping, no
    ///   statistics tags and no CodecState, and a DisplayUnit of pixels.
    ///   Its entries, its chapters and its tags lose the elements WebM
    ///   lists as unsupported, and a BlockGroup the children no field of
    ///   a packet names.
    pub doc_type: DocType,
    /// WritingApp. MuxingApp names this crate
    pub writing_app: String,
    pub title: Option<String>,
    /// DateUTC, and the date of the statistics. `None` writes neither
    pub date: Option<SystemTime>,
    /// `None` draws one
    pub segment_uuid: Option<[u8; 16]>,
    pub timestamp_scale: TimestampScale,
    /// Whether every track gets statistics tags, in place of any its tags
    /// hold. A WebM file gets none, and loses those its tags hold
    pub statistics: bool,
    /// The bytes of Void after Info and after Tracks, for edits in place.
    /// The muxer leaves that many or a few more
    pub room: u64,
}

impl MuxerOptions {
    /// A Matroska file dated now, with statistics, 1024 bytes of room and
    /// a TimestampScale by its tracks
    pub fn new(writing_app: impl Into<String>) -> MuxerOptions {
        MuxerOptions {
            doc_type: DocType::Matroska,
            writing_app: writing_app.into(),
            title: None,
            date: Some(SystemTime::now()),
            segment_uuid: None,
            timestamp_scale: TimestampScale::ByTracks,
            statistics: true,
            room: 1024,
        }
    }
}

/// A track's number in the output, from 1. A `Head` gives it, for that
/// head and its muxer
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TrackNumber(pub(super) u64);

impl TrackNumber {
    /// The TrackNumber the output's entry and blocks have
    pub fn get(self) -> u64 {
        self.0
    }

    /// The track's place in a list of the output's tracks
    pub(super) fn index(self) -> usize {
        (self.0 - 1) as usize
    }
}

/// A file the muxer attaches
#[derive(Debug)]
pub struct Attachment {
    pub name: String,
    pub media_type: String,
    pub description: Option<String>,
    /// `None` draws one, as does 0 or a FileUID an earlier attachment has
    pub uid: Option<u64>,
    pub data: AttachmentData,
}

/// An attachment's bytes
pub enum AttachmentData {
    Bytes(Vec<u8>),
    /// `length` bytes, read when the muxer writes the head
    Stream {
        length: u64,
        data: Box<dyn Read + Send>,
    },
}

impl AttachmentData {
    pub(super) fn length(&self) -> u64 {
        match self {
            AttachmentData::Bytes(bytes) => bytes.len() as u64,
            AttachmentData::Stream { length, .. } => *length,
        }
    }
}

impl fmt::Debug for AttachmentData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            AttachmentData::Bytes(_) => "Bytes",
            AttachmentData::Stream { .. } => "Stream",
        };

        write!(f, "{kind} of {} bytes", self.length())
    }
}

/// A track of a head
#[derive(Debug)]
pub(super) struct Added {
    /// `None` for a track whose entry comes later
    pub(super) entry: Option<TrackEntry>,
    pub(super) uid: u64,
    /// The bytes kept in Tracks for an entry that comes later
    pub(super) room: u64,
    /// Whether the entry that comes later is a picture's
    pub(super) picture: bool,
    /// The BlockAddIDs whose BlockMores the muxer leaves out
    pub(super) left_out: Vec<u64>,
}

/// What a file holds ahead of its first cluster
#[derive(Debug)]
pub struct Head {
    pub(super) options: MuxerOptions,
    pub(super) tracks: Vec<Added>,
    pub(super) chapters: Option<Chapters>,
    /// Tag elements, one after another
    pub(super) tags: Vec<u8>,
    pub(super) attachments: Vec<Attachment>,
}

impl Head {
    pub fn new(options: MuxerOptions) -> Head {
        Head {
            options,
            tracks: Vec::new(),
            chapters: None,
            tags: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// Adds a track after the tracks added so far. Its TrackNumber is
    /// written anew. Its UID is kept, or drawn when it has none, has 0, or
    /// an earlier track has it.
    ///
    /// Fails for a track of a codec that a WebM file does not hold, and
    /// for one whose frames are stored compressed, where the head is a
    /// WebM file's
    pub fn add_track(&mut self, mut entry: TrackEntry) -> Result<TrackNumber, Error> {
        if self.options.doc_type == DocType::WebM {
            webm::fit_entry(&mut entry)?;
        }
        let number = self.tracks.len() as u64 + 1;
        let uid = self.kept_or_new_track_uid(entry.uid())?;
        number_entry(&mut entry, number, uid);
        self.tracks.push(Added {
            entry: Some(entry),
            uid,
            room: 0,
            picture: false,
            left_out: Vec::new(),
        });

        Ok(TrackNumber(number))
    }

    /// The TrackUID the output gives `track`. `None` for a track of
    /// another head
    pub fn track_uid(&self, track: TrackNumber) -> Option<u64> {
        self.tracks.get(track.index()).map(|track| track.uid)
    }

    /// Keeps `room` bytes in Tracks for a track whose entry is not known
    /// yet. Its UID is `uid`, or drawn when that is `None`, 0, or an
    /// earlier track's. The tags and the chapters can name the track by it
    /// before the entry comes. `Muxer::replace_entry` gives the entry,
    /// before the track's first packet.
    ///
    /// A track reserved as a `picture` is a video track from the start. It
    /// is the first video track where no earlier track is one, and so it
    /// decides the clusters and the cue points ahead of its entry. Its
    /// entry has to be a video track's
    pub fn reserve_track(
        &mut self,
        room: u64,
        uid: Option<u64>,
        picture: bool,
    ) -> Result<TrackNumber, Error> {
        let uid = self.kept_or_new_track_uid(uid)?;
        self.tracks.push(Added {
            entry: None,
            uid,
            room,
            picture,
            left_out: Vec::new(),
        });

        Ok(TrackNumber(self.tracks.len() as u64))
    }

    /// The muxer leaves out each BlockMore of `track` whose BlockAddID is
    /// in `ids`
    pub fn leave_out_additions(&mut self, track: TrackNumber, ids: &[u64]) {
        if let Some(track) = self.tracks.get_mut(track.index()) {
            track.left_out.extend_from_slice(ids);
        }
    }

    pub fn set_chapters(&mut self, chapters: Chapters) {
        self.chapters = Some(chapters);
    }

    /// Adds the Tag elements of `tags` after those added so far
    pub fn add_tags(&mut self, tags: &Tags) {
        self.tags.extend_from_slice(tags.data());
    }

    /// Adds an attachment after those added so far. Returns its FileUID:
    /// its own, or one drawn when it has none, has 0, or an earlier
    /// attachment has it.
    ///
    /// Fails for a media type that is not printable ASCII, which is what a
    /// FileMediaType holds (RFC 9559, 5.1.6.1.3, and RFC 8794, 7.4), and
    /// for data of more bytes than an element's size counts
    pub fn add_attachment(&mut self, mut attachment: Attachment) -> Result<u64, Error> {
        let printable = |byte: u8| (0x20..=0x7E).contains(&byte);
        if !attachment.media_type.bytes().all(printable) {
            return Err(Error::Format(format!(
                "the media type {:?} of the attachment {:?} is not printable ASCII",
                attachment.media_type, attachment.name
            )));
        }
        if attachment.data.length() > MOST_ATTACHMENT_BYTES {
            return Err(Error::Format(format!(
                "the attachment {:?} is larger than an element can be",
                attachment.name
            )));
        }

        let uid = match attachment.uid {
            Some(uid) if uid != 0 && !self.has_file_uid(uid) => uid,
            _ => self.new_uid(Head::has_file_uid)?,
        };
        attachment.uid = Some(uid);
        self.attachments.push(attachment);

        Ok(uid)
    }

    /// `uid`, or one drawn when it is `None`, 0, or an earlier track's
    fn kept_or_new_track_uid(&self, uid: Option<u64>) -> Result<u64, Error> {
        match uid {
            Some(uid) if uid != 0 && !self.has_track_uid(uid) => Ok(uid),
            _ => self.new_uid(Head::has_track_uid),
        }
    }

    fn has_track_uid(&self, uid: u64) -> bool {
        self.tracks.iter().any(|track| track.uid == uid)
    }

    fn has_file_uid(&self, uid: u64) -> bool {
        let mut files = self.attachments.iter();
        files.any(|file| file.uid == Some(uid))
    }

    /// A UID that is not 0 and that `taken` does not hold, drawn at random
    fn new_uid(&self, taken: fn(&Head, u64) -> bool) -> Result<u64, Error> {
        loop {
            let mut bytes = [0; 8];
            getrandom::fill(&mut bytes).map_err(io::Error::from)?;
            let uid = u64::from_be_bytes(bytes);
            if uid != 0 && !taken(self, uid) {
                return Ok(uid);
            }
        }
    }
}

/// Gives `entry` the TrackNumber and the TrackUID of its track. A
/// TrackTimestampScale goes: the muxer writes each block at the time its
/// packet has, in the Segment's ticks, and a reader that knows the
/// element would scale that time again (RFC 9559, 11.2)
pub(super) fn number_entry(entry: &mut TrackEntry, number: u64, uid: u64) {
    set_uint(entry, id::TRACK_NUMBER, number);
    entry.set_uid(uid);
    if entry.child(id::TRACK_TIMESTAMP_SCALE).is_some() {
        entry.set_child(id::TRACK_TIMESTAMP_SCALE, None);
    }
}

/// Sets the child `id` of `entry` to `value`, in as few bytes as it takes
pub(super) fn set_uint(entry: &mut TrackEntry, id: Id, value: u64) {
    let zeros = (value.leading_zeros() / 8).min(7) as usize;
    entry.set_child(id, Some(&value.to_be_bytes()[zeros..]));
}

/// What a track is, by its entry's TrackType
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Video,
    Audio,
    Subtitle,
    Other,
}

impl Kind {
    pub(super) fn of(entry: &TrackEntry) -> Kind {
        let track_type = entry.child(id::TRACK_TYPE);
        match track_type.and_then(|data| read_uint(data).ok()) {
            Some(1) => Kind::Video,
            Some(2) => Kind::Audio,
            Some(17) => Kind::Subtitle,
            _ => Kind::Other,
        }
    }
}

/// The DefaultDuration of `entry`, in nanoseconds
pub(super) fn default_duration(entry: &TrackEntry) -> Option<u64> {
    let duration = entry.child(id::DEFAULT_DURATION);

    duration.and_then(|data| read_uint(data).ok())
}

/// The scale `asked` names for a file of `entries`. By its tracks that is
/// mkvmerge's: a millisecond with a video track, and without one a little
/// under one sample of the audio track with the highest rate. `late` says
/// that an entry comes later. It may be a video track's, and ffmpeg, which
/// feeds such a track, counts in milliseconds
pub(super) fn timestamp_scale<'a>(
    asked: TimestampScale,
    entries: impl Iterator<Item = &'a TrackEntry> + Clone,
    late: bool,
) -> u64 {
    if let TimestampScale::Nanos(scale) = asked {
        return scale.get();
    }
    if late || entries.clone().any(|entry| Kind::of(entry) == Kind::Video) {
        return MILLISECOND;
    }

    let rates = entries
        .filter(|entry| Kind::of(entry) == Kind::Audio)
        .map(sampling_frequency);
    match rates.reduce(f64::max) {
        Some(rate) if rate > 0.0 => ((1e9 / rate - 1.0).floor() as u64).max(1),
        _ => MILLISECOND,
    }
}

/// The SamplingFrequency of an audio track's `entry`. Matroska's default
/// is 8000 Hz
fn sampling_frequency(entry: &TrackEntry) -> f64 {
    let audio = entry.child(id::AUDIO);
    let fields = audio.and_then(|data| children(data).ok());
    let rate = fields.and_then(|fields| {
        let rate = fields
            .iter()
            .find(|f| f.header.id == id::SAMPLING_FREQUENCY)?;
        read_float(rate.data).ok()
    });

    rate.filter(|rate| rate.is_finite()).unwrap_or(8000.0)
}

/// The EBML header of a file of `doc_type` and `version`. A reader of
/// version 2 reads what the muxer writes: nothing in it needs a later one
/// to be played
pub(super) fn write_ebml_header(out: &mut Vec<u8>, doc_type: DocType, version: u64) {
    let doc_type: &[u8] = match doc_type {
        DocType::Matroska => b"matroska",
        DocType::WebM => b"webm",
    };
    let mut fields = Vec::new();
    write_uint(&mut fields, id::EBML_VERSION, 1);
    write_uint(&mut fields, id::EBML_READ_VERSION, 1);
    write_uint(&mut fields, id::EBML_MAX_ID_LENGTH, 4);
    write_uint(&mut fields, id::EBML_MAX_SIZE_LENGTH, 8);
    write_element(&mut fields, id::DOC_TYPE, doc_type);
    write_uint(&mut fields, id::DOC_TYPE_VERSION, version);
    write_uint(&mut fields, id::DOC_TYPE_READ_VERSION, 2);
    write_element(out, id::EBML, &fields);
}

/// The DocTypeVersion of a file with `chapters`: 4, the version of RFC
/// 9559, or 5 for chapters that hold an element of that version
pub(super) fn doc_type_version(chapters: Option<&Chapters>) -> u64 {
    let newer = chapters.is_some_and(|chapters| {
        let editions = children(chapters.data()).unwrap_or_default();
        editions.iter().any(|edition| {
            let fields = children(edition.data).unwrap_or_default();
            fields.iter().any(|field| match field.header.id {
                EDITION_DISPLAY => true,
                id::CHAPTER_ATOM => skips(field.data),
                _ => false,
            })
        })
    });

    if newer { 5 } else { 4 }
}

/// Whether the ChapterAtom of `data`, or one inside it, has a
/// ChapterSkipType
fn skips(data: &[u8]) -> bool {
    let fields = children(data).unwrap_or_default();
    fields.iter().any(|field| match field.header.id {
        CHAPTER_SKIP_TYPE => true,
        id::CHAPTER_ATOM => skips(field.data),
        _ => false,
    })
}

/// What Info says, but for the Duration
#[derive(Debug, Clone)]
pub(super) struct InfoFields {
    pub(super) timestamp_scale: u64,
    pub(super) writing_app: String,
    pub(super) title: Option<String>,
    pub(super) date: Option<SystemTime>,
    /// `None` in a WebM file, which has none
    pub(super) segment_uuid: Option<[u8; 16]>,
}

impl InfoFields {
    /// Info's data, with `duration` in ticks at its end where there is one
    pub(super) fn data(&self, duration: Option<f64>) -> Vec<u8> {
        let mut data = Vec::new();
        write_uint(&mut data, id::TIMESTAMP_SCALE, self.timestamp_scale);
        write_element(&mut data, id::MUXING_APP, MUXING_APP.as_bytes());
        write_element(&mut data, id::WRITING_APP, self.writing_app.as_bytes());
        if let Some(date) = self.date {
            write_element(&mut data, id::DATE_UTC, &date_utc(date).to_be_bytes());
        }
        if let Some(title) = &self.title {
            write_element(&mut data, id::TITLE, title.as_bytes());
        }
        if let Some(uuid) = &self.segment_uuid {
            write_element(&mut data, id::SEGMENT_UUID, uuid);
        }
        if let Some(duration) = duration {
            write_element(&mut data, id::DURATION, &duration.to_be_bytes());
        }

        data
    }
}

/// The bytes of an AttachedFile ahead of its data: its header, its fields
/// and the header of its FileData
pub(super) fn attached_file_start(file: &Attachment) -> Vec<u8> {
    let mut fields = Vec::new();
    if let Some(description) = &file.description {
        write_element(&mut fields, id::FILE_DESCRIPTION, description.as_bytes());
    }
    write_element(&mut fields, id::FILE_NAME, file.name.as_bytes());
    write_element(&mut fields, id::FILE_MEDIA_TYPE, file.media_type.as_bytes());
    write_uint(&mut fields, id::FILE_UID, file.uid.unwrap_or(0));
    let length = file.data.length();
    Header::new(id::FILE_DATA, length).write(&mut fields);

    let mut start = Vec::with_capacity(fields.len() + 12);
    Header::new(id::ATTACHED_FILE, fields.len() as u64 + length).write(&mut start);
    start.extend(fields);
    start
}
