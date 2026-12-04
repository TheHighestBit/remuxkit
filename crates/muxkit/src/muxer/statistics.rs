use std::time::{Duration, SystemTime};

use crate::ebml::{Child, Rebuilt, children, read_uint, rebuild_to_end, write_element, write_uint};
use crate::id;
use crate::tags::{COUNTED_STATISTICS, STATISTICS_WRITER, Statistics};

/// The name of the tag that lists a track's statistics tags, for the next
/// muxer to replace
const STATISTICS_TAGS: &str = "_STATISTICS_TAGS";

/// TargetTypeValue of a Tag that describes a track, and the value of a
/// Targets that states none (RFC 9559, 5.1.8.1.1.1)
const TRACK_LEVEL: u64 = 50;

/// The tag MakeMKV gives a track for its place on the disc. MakeMKV lists
/// it among the statistics, and it is none
const SOURCE_ID: &str = "SOURCE_ID";

/// What a track's blocks add up to, as mkvmerge counts them
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Counted {
    /// A frame of a lace counts as a frame
    pub(super) frames: u64,
    /// Of the frames and of the BlockAdditionals
    pub(super) bytes: u64,
    /// The earliest block's time
    start: Option<Duration>,
    /// The latest block's end
    end: Duration,
    blocks: u64,
    /// The time of the block that starts last, and whether it says how
    /// long it lasts
    latest: Duration,
    latest_lasts: bool,
}

impl Counted {
    /// A block of `frames` frames and `bytes` bytes at `time`. `lasts` is
    /// how long it lasts by its duration or by its track's
    /// DefaultDuration, and `None` where neither says
    pub(super) fn add(&mut self, time: Duration, lasts: Option<Duration>, frames: u64, bytes: u64) {
        self.frames += frames;
        self.bytes += bytes;
        self.start = Some(self.start.map_or(time, |start| start.min(time)));
        self.end = (self.end).max(time.saturating_add(lasts.unwrap_or_default()));
        if self.blocks == 0 || time >= self.latest {
            (self.latest, self.latest_lasts) = (time, lasts.is_some());
        }
        self.blocks += 1;
    }

    /// Takes the block that starts last to last as long as the track's
    /// blocks lie apart on average, where nothing says how long it lasts.
    /// For a track of frames that follow one another, audio or video: its
    /// end is then the end of its last frame, and not that frame's start.
    /// mkvmerge reads a frame's length from the frame itself, codec by
    /// codec, which this crate does not. Nothing in RFC 9559 says how
    /// long such a block lasts
    pub(super) fn close(&mut self) {
        let Some(start) = self.start.filter(|_| !self.latest_lasts && self.blocks > 1) else {
            return;
        };

        let apart = self.latest.saturating_sub(start).as_nanos() / u128::from(self.blocks - 1);
        let apart = Duration::from_nanos(u64::try_from(apart).unwrap_or(u64::MAX));
        self.end = self.end.max(self.latest.saturating_add(apart));
    }

    /// When the latest block ends. `None` without a block
    pub(super) fn end(&self) -> Option<Duration> {
        self.start.map(|_| self.end)
    }

    /// From the earliest block's time to the latest block's end
    pub(super) fn lasts(&self) -> Duration {
        self.start
            .map_or(Duration::ZERO, |start| self.end.saturating_sub(start))
    }
}

/// Who writes the statistics
#[derive(Debug, Clone, Copy)]
pub(super) struct Writer<'a> {
    pub(super) app: &'a str,
    /// `None` leaves the date's tag out
    pub(super) date: Option<SystemTime>,
}

/// The SimpleTags of `counted`, for the end of a track's Tag.
/// `source_id` says that the Tag keeps a SOURCE_ID, which the list of the
/// statistics then names too, as mkvmerge writes it
fn write_statistics(out: &mut Vec<u8>, counted: &Counted, writer: Writer, source_id: bool) {
    let statistics = Statistics::counted(counted.frames, counted.bytes, counted.lasts());
    let date = writer.date.unwrap_or(SystemTime::UNIX_EPOCH);
    let names = COUNTED_STATISTICS.into_iter().chain(STATISTICS_WRITER);
    for name in names.filter(|name| writer.date.is_some() || !name.ends_with("_DATE_UTC")) {
        let value = statistics.value(name, date, writer.app).unwrap_or_default();
        write_simple_tag(out, name, &value);
    }

    let mut listed = COUNTED_STATISTICS.join(" ");
    if source_id {
        listed.push(' ');
        listed.push_str(SOURCE_ID);
    }
    write_simple_tag(out, STATISTICS_TAGS, &listed);
}

fn write_simple_tag(out: &mut Vec<u8>, name: &str, value: &str) {
    let mut fields = Vec::with_capacity(name.len() + value.len() + 8);
    write_element(&mut fields, id::TAG_NAME, name.as_bytes());
    write_element(&mut fields, id::TAG_STRING, value.as_bytes());
    write_element(out, id::SIMPLE_TAG, &fields);
}

/// A Tag as far as the statistics read it
#[derive(Debug)]
struct Read<'a> {
    tag: Child<'a>,
    /// TargetTypeValue, 50 where none is stated
    level: u64,
    tracks: Vec<u64>,
    /// How many editions, chapters and attachments it names
    others: usize,
    /// Whether its Targets state a TargetType
    typed: bool,
    /// The TagName and the TagString of each SimpleTag it holds itself,
    /// in the order of its SimpleTags
    simple: Vec<(&'a [u8], &'a [u8])>,
}

/// `tag` as the statistics read it. `None` for a Tag that does not read
/// that far, which is then written as it is
fn read(tag: Child<'_>) -> Option<Read<'_>> {
    let mut read = Read {
        tag,
        level: TRACK_LEVEL,
        tracks: Vec::new(),
        others: 0,
        typed: false,
        simple: Vec::new(),
    };
    for field in children(tag.data).ok()? {
        match field.header.id {
            id::TARGETS => {
                for target in children(field.data).ok()? {
                    match target.header.id {
                        id::TARGET_TYPE_VALUE => read.level = read_uint(target.data).ok()?,
                        id::TARGET_TYPE => read.typed = true,
                        id::TAG_TRACK_UID => read.tracks.push(read_uint(target.data).ok()?),
                        id::TAG_EDITION_UID | id::TAG_CHAPTER_UID | id::TAG_ATTACHMENT_UID => {
                            read.others += 1;
                        }
                        _ => {}
                    }
                }
            }
            id::SIMPLE_TAG => {
                let (mut name, mut value): (&[u8], &[u8]) = (&[], &[]);
                for field in children(field.data).ok()? {
                    match field.header.id {
                        id::TAG_NAME => name = field.data,
                        id::TAG_STRING => value = field.data,
                        _ => {}
                    }
                }
                read.simple.push((name, value));
            }
            _ => {}
        }
    }

    Some(read)
}

/// `tags`, the Tag elements of a file, with the statistics of `tracks` in
/// place of those the tags hold, as mkvmerge writes them. Each track is
/// its UID and what its blocks add up to. Without a `writer` the tags lose
/// the statistics they hold, and get none.
///
/// - A track's statistics go to the end of the Tag that describes the
///   track alone and states no TargetType, and to a new Tag where there is
///   none. mkvmerge looks for such a Tag (`src/common/track_statistics.cpp`).
/// - A Tag that describes one of the tracks loses the SimpleTags its
///   `_STATISTICS_TAGS` lists, and those that say who counted them. Its
///   other SimpleTags stay, and so does a SOURCE_ID, though MakeMKV lists
///   it. A Tag left with none is left out.
/// - A Tag that does not read is written as it is. The file is written by
///   then, and no Tag is worth it
pub(super) fn with_statistics(
    tags: &[u8],
    tracks: &[(u64, Counted)],
    writer: Option<Writer>,
) -> Vec<u8> {
    let elements = children(tags).unwrap_or_default();
    let read: Vec<Option<Read>> = (elements.iter())
        .map(|tag| read(*tag).filter(|_| tag.header.id == id::TAG))
        .collect();
    // the tracks of the output a Tag describes, at the level of a track
    let described = |tag: &Read| -> Vec<u64> {
        let named = tag.tracks.iter().copied();
        let ours = named.filter(|uid| tracks.iter().any(|(track, _)| track == uid));
        match tag.level == TRACK_LEVEL {
            true => ours.collect(),
            false => Vec::new(),
        }
    };

    // the names each track's tags list as statistics
    let mut listed: Vec<(u64, &[u8])> = Vec::new();
    for tag in read.iter().flatten() {
        let described = described(tag);
        let lists = tag
            .simple
            .iter()
            .filter(|(name, _)| *name == STATISTICS_TAGS.as_bytes());
        for (_, value) in lists {
            let names = value.split(|byte| *byte == b' ');
            for name in names.filter(|name| !name.is_empty()) {
                listed.extend(described.iter().map(|uid| (*uid, name)));
            }
        }
    }
    let replaced = |described: &[u64], name: &[u8]| {
        let ours = COUNTED_STATISTICS.into_iter().chain(STATISTICS_WRITER);
        let ours = ours.chain([STATISTICS_TAGS]).any(|n| n.as_bytes() == name);
        let listed =
            (listed.iter()).any(|(uid, listed)| described.contains(uid) && *listed == name);

        name != SOURCE_ID.as_bytes() && (ours || listed)
    };

    let mut out = Vec::with_capacity(tags.len() + tracks.len() * 256);
    let mut given: Vec<u64> = Vec::new();
    for (element, tag) in elements.iter().zip(&read) {
        let described = tag.as_ref().map(described).unwrap_or_default();
        let Some(tag) = tag.as_ref().filter(|_| !described.is_empty()) else {
            // what `Tags` holds is Tag elements, and a child that is none
            // goes
            if element.header.id == id::TAG {
                out.extend_from_slice(element.bytes);
            }
            continue;
        };

        // the Tag of one track alone, of no TargetType, takes that track's
        // statistics
        let alone = tag.tracks.len() == 1 && tag.others == 0 && !tag.typed;
        let takes = described
            .first()
            .filter(|uid| alone && !given.contains(uid));
        let counted = takes.and_then(|uid| tracks.iter().find(|(track, _)| track == uid));
        let counted = counted.zip(writer);
        let kept = |name: &[u8]| !replaced(&described, name);
        let source_id = tag
            .simple
            .iter()
            .any(|(name, _)| *name == SOURCE_ID.as_bytes());
        if !tag.simple.iter().any(|(name, _)| kept(name)) && counted.is_none() {
            continue;
        }

        let mut simple = tag.simple.iter();
        let mut body = Vec::with_capacity(tag.tag.bytes.len() + 256);
        let rebuilt = rebuild_to_end(&mut body, tag.tag.header, tag.tag.data, |out, rebuilt| {
            match rebuilt {
                Rebuilt::Child(child) if child.header.id == id::SIMPLE_TAG => {
                    // the SimpleTags come in the order they were read in
                    let name = simple.next().map_or(&[][..], |(name, _)| name);
                    if kept(name) {
                        out.extend_from_slice(child.bytes);
                    }
                }
                Rebuilt::Child(child) => out.extend_from_slice(child.bytes),
                Rebuilt::End => {
                    if let Some(((_, counted), writer)) = counted {
                        write_statistics(out, counted, writer, source_id);
                    }
                }
            }
            Ok(())
        });
        match rebuilt {
            Ok(header) => {
                header.write(&mut out);
                out.extend(body);
                given.extend(counted.map(|((uid, _), _)| *uid));
            }
            Err(_) => out.extend_from_slice(element.bytes),
        }
    }

    let Some(writer) = writer else {
        return out;
    };
    for (uid, counted) in tracks.iter().filter(|(uid, _)| !given.contains(uid)) {
        let mut targets = Vec::new();
        write_uint(&mut targets, id::TARGET_TYPE_VALUE, TRACK_LEVEL);
        write_uint(&mut targets, id::TAG_TRACK_UID, *uid);
        let mut tag = Vec::new();
        write_element(&mut tag, id::TARGETS, &targets);
        write_statistics(&mut tag, counted, writer, false);
        write_element(&mut out, id::TAG, &tag);
    }

    out
}
