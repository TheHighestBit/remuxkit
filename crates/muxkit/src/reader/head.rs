use std::collections::HashSet;
use std::ops::Range;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::chapters::{self, ChapterRow, ChapterShape, ChapterUids};
use crate::ebml::{
    Header, Rebuilt, children, read_float, read_int, read_uint, readable_children, rebuild_to_end,
};
use crate::read::DEFAULT_TIMESTAMP_SCALE;
use crate::tags::{
    TagEdits, named_tracks, of_tracks, retargeted, simple_tags_of_track, without_simple_tags,
    without_targets,
};
use crate::tracks::{write_chapter_child, write_retargeted_chapter_child};
use crate::{Error, id, webm};

/// The children of `data` that read, as the bytes they take, and why the
/// rest does not read. An element whose children all read has no such
/// reason
pub(super) fn readable(data: &[u8]) -> (&[u8], Option<String>) {
    let reason = children(data).err().map(|error| error.to_string());
    let read = readable_children(data);
    let end = read.last().map_or(0, |last| last.at + last.bytes.len());

    (&data[..end], reason)
}

/// The seconds from 1970-01-01 to 2001-01-01, where DateUTC counts from
const MATROSKA_EPOCH_SECS: u64 = 978_307_200;

/// The DocType of a file's EBML header
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocType {
    Matroska,
    WebM,
}

impl DocType {
    /// The DocType of the EBML header whose data is `data`. A header that
    /// names none, or another, is taken for Matroska
    pub(super) fn of_header(data: &[u8]) -> DocType {
        let fields = children(data).unwrap_or_default();
        let named = fields.iter().find(|field| field.header.id == id::DOC_TYPE);

        match named.map(|field| text(field.data)).as_deref() {
            Some("webm") => DocType::WebM,
            _ => DocType::Matroska,
        }
    }
}

/// What Info says of a file
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SegmentInfo {
    pub title: Option<String>,
    /// The nanoseconds one tick lasts
    pub timestamp_scale: u64,
    pub duration: Option<Duration>,
    pub muxing_app: Option<String>,
    pub writing_app: Option<String>,
    pub date: Option<SystemTime>,
    pub segment_uuid: Option<[u8; 16]>,
}

impl Default for SegmentInfo {
    /// What a file without an Info says
    fn default() -> SegmentInfo {
        SegmentInfo {
            title: None,
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            duration: None,
            muxing_app: None,
            writing_app: None,
            date: None,
            segment_uuid: None,
        }
    }
}

impl SegmentInfo {
    /// What the Info whose data is `data` says. A field that does not read
    /// is one the Info does not give, as is each field behind a child that
    /// does not read.
    ///
    /// Fails for a TimestampScale that is 0, which RFC 9559, 5.1.2.9, rules
    /// out, or that does not read. Every time counts by it, so such a file
    /// is broken, and no default stands in for a scale that is there
    pub(super) fn from_data(data: &[u8]) -> Result<SegmentInfo, Error> {
        let mut info = SegmentInfo::default();
        let mut duration_ticks = None;
        for field in readable_children(data) {
            match field.header.id {
                id::TITLE => info.title = Some(text(field.data)),
                id::TIMESTAMP_SCALE => info.timestamp_scale = scale(field.data)?,
                id::DURATION => duration_ticks = read_float(field.data).ok(),
                id::MUXING_APP => info.muxing_app = Some(text(field.data)),
                id::WRITING_APP => info.writing_app = Some(text(field.data)),
                id::DATE_UTC => info.date = read_int(field.data).ok().and_then(date),
                id::SEGMENT_UUID => info.segment_uuid = <[u8; 16]>::try_from(field.data).ok(),
                _ => {}
            }
        }

        // Duration counts in ticks, as a float
        let nanos = duration_ticks.map(|ticks| ticks * info.timestamp_scale as f64);
        info.duration = nanos
            .filter(|nanos| nanos.is_finite() && *nanos >= 0.0)
            .map(|nanos| Duration::from_nanos(nanos.round() as u64));

        Ok(info)
    }
}

/// The TimestampScale whose data is `data`. Fails for one that does not
/// read, and for 0
fn scale(data: &[u8]) -> Result<u64, Error> {
    let untimed = |why: String| Error::Format(format!("{why}, so no block has a time"));
    let scale = read_uint(data)
        .map_err(|error| untimed(format!("the TimestampScale cannot be read ({error})")))?;

    match scale {
        0 => Err(untimed("the TimestampScale is 0".to_owned())),
        scale => Ok(scale),
    }
}

/// The time a DateUTC of `nanos` names: nanoseconds from 2001-01-01.
/// `None` for one the system's clock cannot hold
fn date(nanos: i64) -> Option<SystemTime> {
    let epoch = UNIX_EPOCH + Duration::from_secs(MATROSKA_EPOCH_SECS);
    let since = Duration::from_nanos(nanos.unsigned_abs());

    match nanos < 0 {
        true => epoch.checked_sub(since),
        false => epoch.checked_add(since),
    }
}

/// A string element's value. A string may end in NULs
fn text(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);

    text.trim_end_matches('\0').to_owned()
}

/// A Chapters element. It holds a source's as bytes, so nothing in it is
/// lost
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapters {
    data: Vec<u8>,
}

impl Chapters {
    /// The Chapters whose data is `data`, as a source holds it. Fails when
    /// the data does not read as children
    pub fn from_source(data: &[u8]) -> Result<Chapters, Error> {
        children(data)?;

        Ok(Chapters {
            data: data.to_vec(),
        })
    }

    /// The element's data: its EditionEntry children, one after another
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn shape(&self) -> ChapterShape {
        chapters::shape(&self.data)
    }

    /// The Chapters that hold `rows` as one plain list, in the order of
    /// their times. Rows at one time keep their order.
    ///
    /// A row with the UID of a chapter of `source` is that chapter with
    /// the row's start and name. It keeps what else the chapter holds. A
    /// changed name keeps the languages of the old one. A cleared name
    /// takes the chapter's ChapterDisplay away.
    ///
    /// A row without a UID is a new chapter. Its UID is drawn, and its
    /// name is in an undetermined language. Without a name it has no
    /// ChapterDisplay.
    ///
    /// A plain list of `source` keeps what else its edition holds. Over
    /// chapters that are no plain list, and over none, the list is one
    /// edition of nothing but its chapters. Chapters that start with a
    /// CRC-32 still start with one.
    ///
    /// Rows that only rename the chapters of `source` keep each end. Any
    /// other edit goes by the shape of the ends of `source`. Where each
    /// chapter ends at the start of the next, the rows do too. The last
    /// row then ends where the last chapter of `source` ends, and states
    /// no end where it starts after that. Ends stated in another way are
    /// all removed.
    ///
    /// No row gives Chapters that are empty.
    ///
    /// Fails for a row whose UID is no chapter of the plain list of
    /// `source`. Fails for two rows of one UID. Fails for a name that
    /// holds a zero byte, which ends a name in the file. Fails for a
    /// start past the 584 years a ChapterTimeStart counts. Fails where
    /// the system gives no random number for a new chapter's UID
    pub fn of_rows(source: Option<&Chapters>, rows: &[ChapterRow]) -> Result<Chapters, Error> {
        let source = source.map_or(&[][..], Chapters::data);

        Ok(Chapters {
            data: chapters::data_of_rows(source, rows)?,
        })
    }

    /// The UIDs of the editions and of the chapters, a chapter inside a
    /// chapter too. They are what `Tags::retain_chapters` keeps the tags
    /// of
    pub fn uids(&self) -> ChapterUids {
        chapters::uids(&self.data)
    }

    /// Removes each ChapterTrackUID that is not in `kept`, from every
    /// ChapterTrack that names a kept track too. A ChapterTrack that names
    /// no kept track stays as it is: without it its chapter would apply to
    /// every track. Fails for chapters that do not read that far
    pub fn retain_tracks(&mut self, kept: &[u64]) -> Result<(), Error> {
        let mut data = Vec::new();
        let header = Header::new(id::CHAPTERS, 0);
        // a CRC-32 the element starts with is counted again
        rebuild_to_end(
            &mut data,
            header,
            &self.data,
            |out, rebuilt| match rebuilt {
                Rebuilt::Child(child) => {
                    write_chapter_child(out, child, &|uid| kept.contains(&uid))
                }
                Rebuilt::End => Ok(()),
            },
        )?;
        self.data = data;

        Ok(())
    }

    /// Keeps of the chapters what a WebM file holds: each edition's
    /// chapters with their UIDs, their times and their names. What says
    /// that an edition is ordered, hidden or the default goes, and so does
    /// what says that a chapter is hidden, is disabled or belongs to a
    /// track. A WebM file's muxer does this itself. Fails for chapters
    /// that do not read
    pub fn retain_webm_elements(&mut self) -> Result<(), Error> {
        self.data = webm::chapters(&self.data)?;

        Ok(())
    }

    /// Whether the Chapters hold no edition
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Gives each ChapterTrackUID of `from` the value `to`, for a track
    /// whose TrackUID the output changes. Fails for chapters that do not
    /// read that far
    pub fn retarget_track(&mut self, from: u64, to: u64) -> Result<(), Error> {
        let mut data = Vec::new();
        let header = Header::new(id::CHAPTERS, 0);
        // a CRC-32 the element starts with is counted again
        rebuild_to_end(
            &mut data,
            header,
            &self.data,
            |out, rebuilt| match rebuilt {
                Rebuilt::Child(child) => write_retargeted_chapter_child(out, child, from, to),
                Rebuilt::End => Ok(()),
            },
        )?;
        self.data = data;

        Ok(())
    }
}

/// The Tag elements of a source, as bytes, so nothing in them is lost
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    data: Vec<u8>,
}

impl Tags {
    /// The Tags whose data is `data`, as a source holds it. Fails when the
    /// data does not read as children
    pub fn from_source(data: &[u8]) -> Result<Tags, Error> {
        let mut tags = Tags::default();
        tags.add(data)?;

        Ok(tags)
    }

    /// Adds the Tag elements of another Tags element of the source, whose
    /// data is `data`. A file may hold several
    pub(super) fn add(&mut self, data: &[u8]) -> Result<(), Error> {
        for child in children(data)? {
            if child.header.id == id::TAG {
                self.data.extend_from_slice(child.bytes);
            }
        }

        Ok(())
    }

    /// Whether the Tags hold no Tag
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The Tag elements, one after another
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Removes each TagTrackUID that is not in `kept`. A Tag that loses
    /// every track it named is left out: without them it would describe
    /// every track. One that names no track, or track 0, stays
    pub fn retain_tracks(&mut self, kept: &[u64]) -> Result<(), Error> {
        let kept: HashSet<u64> = kept.iter().copied().collect();

        self.without(&TagEdits::new(&kept, None, None))
    }

    /// Removes each TagEditionUID and each TagChapterUID that names none
    /// of `kept`, the editions and the chapters a file holds. A UID of 0
    /// names every one a file has, so it goes for a file without
    /// chapters. A Tag that loses every edition or every chapter it named
    /// is left out: without them it would describe every one
    pub fn retain_chapters(&mut self, kept: &ChapterUids) -> Result<(), Error> {
        let every_track = named_tracks(&self.data)?;

        self.without(&TagEdits::new(&every_track, Some(kept), None))
    }

    /// Removes each TagAttachmentUID that is not in `kept`. A Tag that
    /// loses every attachment it named is left out
    pub fn retain_attachments(&mut self, kept: &[u64]) -> Result<(), Error> {
        let every_track = named_tracks(&self.data)?;
        let kept: HashSet<u64> = kept.iter().copied().collect();

        self.without(&TagEdits::new(&every_track, None, Some(&kept)))
    }

    /// The name and the string of each SimpleTag of the Tags that name
    /// track `uid` and nothing else: what a file says of the one track,
    /// its statistics among it. In the file's order
    pub fn simple_tags_of_track(&self, uid: u64) -> Vec<(String, String)> {
        simple_tags_of_track(&self.data, uid)
    }

    /// The Tags that go with the tracks `uids` into another file: each Tag
    /// that names one of them, without its TagTrackUIDs of other tracks. A
    /// Tag that names no track stays behind, as does one of TagTrackUID 0,
    /// which stands for every track of the file it is in. So does a Tag
    /// that names an edition, a chapter or an attachment too: those stay
    /// with their file
    pub fn of_tracks(&self, uids: &[u64]) -> Result<Tags, Error> {
        let uids: HashSet<u64> = uids.iter().copied().collect();

        Ok(Tags {
            data: of_tracks(&self.data, &uids)?,
        })
    }

    /// Gives each TagTrackUID of `from` the value `to`, for a track whose
    /// TrackUID the output changes
    pub fn retarget_track(&mut self, from: u64, to: u64) -> Result<(), Error> {
        self.data = retargeted(&self.data, from, to)?;

        Ok(())
    }

    /// Removes each SimpleTag named one of `names` from each Tag that
    /// names one of the tracks `uids`, for a track whose frames the output
    /// writes anew: what such a tag says of the old frames, their encoder
    /// for one, does not hold for the new. A SimpleTag inside another
    /// stays. A Tag left with no SimpleTag is left out
    pub fn remove_simple_tags_of_tracks(
        &mut self,
        names: &[&str],
        uids: &[u64],
    ) -> Result<(), Error> {
        let uids: HashSet<u64> = uids.iter().copied().collect();
        self.data = without_simple_tags(&self.data, names, &uids)?;

        Ok(())
    }

    /// Keeps of the Tags what a WebM file holds. A SimpleTag inside a
    /// SimpleTag goes. A Tag that names an edition, a chapter or an
    /// attachment is left out: WebM has no element that names one, and
    /// without it the Tag would describe the whole file. A WebM file's
    /// muxer does this itself. Fails for a Tag that does not read
    pub fn retain_webm_elements(&mut self) -> Result<(), Error> {
        self.data = webm::tags(&self.data)?;

        Ok(())
    }

    /// The Tags without the targets `edits` drop
    fn without(&mut self, edits: &TagEdits) -> Result<(), Error> {
        self.data = without_targets(&self.data, edits)?;

        Ok(())
    }
}

/// An attachment of a source
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AttachedFile {
    /// Its place among the source's attachments, from 1
    pub place: u64,
    pub uid: Option<u64>,
    pub name: Option<String>,
    pub media_type: Option<String>,
    pub description: Option<String>,
    /// Where its data lies in the source. `None` without data
    pub data: Option<Range<u64>>,
}

impl AttachedFile {
    /// The file at `place` whose fields but its data are `fields`, and
    /// whose data lies at `data` in the source
    pub(super) fn from_fields(place: u64, fields: &[u8], data: Option<Range<u64>>) -> AttachedFile {
        let fields = children(fields).unwrap_or_default();
        let text_of = |id| {
            let field = fields.iter().find(|field| field.header.id == id);
            field.map(|field| text(field.data))
        };
        let uid = fields.iter().find(|field| field.header.id == id::FILE_UID);

        AttachedFile {
            place,
            uid: uid.and_then(|field| read_uint(field.data).ok()),
            name: text_of(id::FILE_NAME),
            media_type: text_of(id::FILE_MEDIA_TYPE),
            description: text_of(id::FILE_DESCRIPTION),
            data,
        }
    }
}
