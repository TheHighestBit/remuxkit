use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use super::Error;
use super::chapters::ChapterUids;
use super::ebml::{
    Child, Header, children, crc_32_holds, first_child, read_uint, rebuild, write_master,
    write_uint,
};
use super::id::{self, Id};

/// The names of the statistics counted from a track's blocks, in the
/// order a Tag holds them
pub(super) const COUNTED_STATISTICS: [&str; 4] =
    ["BPS", "DURATION", "NUMBER_OF_FRAMES", "NUMBER_OF_BYTES"];

/// The names of the tags that say what counted a track's statistics, and
/// when
pub(super) const STATISTICS_WRITER: [&str; 2] =
    ["_STATISTICS_WRITING_APP", "_STATISTICS_WRITING_DATE_UTC"];

/// What a track's blocks add up to
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Statistics {
    frames: u64,
    bytes: u64,
    /// From the first block's time to the last block's end
    lasts: Duration,
}

impl Statistics {
    /// What a track of `frames` frames and `bytes` bytes adds up to, from
    /// its first block's time to its last block's end
    pub(super) fn counted(frames: u64, bytes: u64, lasts: Duration) -> Statistics {
        Statistics {
            frames,
            bytes,
            lasts,
        }
    }

    /// Over the duration in whole milliseconds. 0 for a millisecond or less
    fn bits_per_second(&self) -> u64 {
        let duration = self.lasts;
        if duration <= Duration::from_millis(1) {
            return 0;
        }

        self.bytes * 8000 / duration.as_millis() as u64
    }

    /// The value of the SimpleTag `name`, the statistics written at `date`
    /// by `app`. `None` when it names no statistic
    pub(super) fn value(&self, name: &str, date: SystemTime, app: &str) -> Option<String> {
        let value = match name {
            "BPS" => self.bits_per_second().to_string(),
            // 01:02:03.040000000
            "DURATION" => {
                let duration = self.lasts;
                let seconds = duration.as_secs();
                let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
                let (seconds, nanoseconds) = (seconds % 60, duration.subsec_nanos());
                format!("{hours:02}:{minutes:02}:{seconds:02}.{nanoseconds:09}")
            }
            "NUMBER_OF_FRAMES" => self.frames.to_string(),
            "NUMBER_OF_BYTES" => self.bytes.to_string(),
            "_STATISTICS_WRITING_APP" => app.to_owned(),
            // 2001-02-03 04:05:06, in UTC
            "_STATISTICS_WRITING_DATE_UTC" => utc(date),
            _ => return None,
        };
        Some(value)
    }
}

/// `date` in UTC, as `2001-02-03 04:05:06`. A DateUTC holds the years 1708
/// to 2293, so a date before 1970 is one a source may have
fn utc(date: SystemTime) -> String {
    let seconds = match date.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => since.as_secs() as i64,
        // a second that has begun counts as the one before it
        Err(before) => -(before.duration().as_nanos().div_ceil(1_000_000_000) as i64),
    };
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));

    // the days of the calendar count in eras of 400 years that start on a
    // 1 March, so that a leap day is an era's last
    let days = days + 719_468;
    let (era, day_of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = (month_from_march + 2) % 12 + 1;
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    let (hours, minutes, seconds) = (of_day / 3600, of_day / 60 % 60, of_day % 60);
    format!("{year:04}-{month:02}-{day:02} {hours:02}:{minutes:02}:{seconds:02}")
}

/// What an edit changes in the Tags
#[derive(Debug)]
pub(super) struct TagEdits<'a> {
    /// The UIDs of the output's tracks. A TagTrackUID naming another is
    /// dropped
    pub(super) output_uids: &'a HashSet<u64>,
    /// The editions and the chapters the output holds. A TagEditionUID or
    /// a TagChapterUID naming none of them is dropped. `None` keeps every
    /// one
    pub(super) kept_chapters: Option<&'a ChapterUids>,
    /// The UIDs of the attachments the output keeps. A TagAttachmentUID
    /// naming another is dropped. `None` keeps every one
    pub(super) attachment_uids: Option<&'a HashSet<u64>>,
}

impl<'a> TagEdits<'a> {
    pub(super) fn new(
        output_uids: &'a HashSet<u64>,
        kept_chapters: Option<&'a ChapterUids>,
        attachment_uids: Option<&'a HashSet<u64>>,
    ) -> TagEdits<'a> {
        TagEdits {
            output_uids,
            kept_chapters,
            attachment_uids,
        }
    }

    /// Whether the target `id` with `uid` goes
    fn drops(&self, id: Id, uid: u64) -> bool {
        match id {
            id::TAG_TRACK_UID => uid != 0 && !self.output_uids.contains(&uid),
            id::TAG_EDITION_UID => (self.kept_chapters).is_some_and(|kept| !kept.hold_edition(uid)),
            id::TAG_CHAPTER_UID => (self.kept_chapters).is_some_and(|kept| !kept.hold_chapter(uid)),
            id::TAG_ATTACHMENT_UID => {
                uid != 0
                    && self
                        .attachment_uids
                        .is_some_and(|kept| !kept.contains(&uid))
            }
            _ => false,
        }
    }
}

/// The Tag elements of every Tags of a file, for an edit to write as one
/// Tags
#[derive(Debug, Default)]
pub(super) struct Tags {
    /// The first Tags element's header
    header: Option<Header>,
    /// Whether the first Tags element has a CRC-32
    crc: bool,
    /// Each Tag, with the count of Tags elements read ahead of its own
    tags: Vec<(usize, Vec<u8>)>,
    /// The count of Tags elements read
    elements: usize,
}

impl Tags {
    /// Adds the Tag elements of a Tags element of the source
    pub(super) fn read(&mut self, header: Header, data: &[u8]) -> Result<(), Error> {
        let elements = children(data)?;
        if self.header.is_none() {
            self.header = Some(header);
            self.crc = elements.first().is_some_and(|c| c.header.id == id::CRC_32);
        }

        let element = self.elements;
        self.elements += 1;
        let tags = elements.iter().filter(|c| c.header.id == id::TAG);
        self.tags
            .extend(tags.map(|tag| (element, tag.bytes.to_vec())));
        Ok(())
    }

    /// Whether `edits` change a Tag or take one away
    pub(super) fn change(&self, edits: &TagEdits) -> Result<bool, Error> {
        let mut written = Vec::new();
        for (_, tag) in &self.tags {
            written.clear();
            write_tag(&mut written, tag, edits)?;
            if written != *tag {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Fails when a Tag that `edits` change, or its Targets, starts with a
    /// CRC-32 that its data does not match. RFC 8794, 14.2, asks for that
    /// before a change in place. A Tag that stays as it is, or goes whole,
    /// is not held to its own
    pub(super) fn changed_tags_match_their_crcs(&self, edits: &TagEdits) -> Result<(), Error> {
        let mut written = Vec::new();
        for (_, tag) in &self.tags {
            written.clear();
            write_tag(&mut written, tag, edits)?;
            if written.is_empty() || written == *tag {
                continue;
            }

            let header = Header::parse(tag)?;
            let data = &tag[header.len()..];
            let fields = children(data)?;
            let targets = fields.iter().filter(|f| f.header.id == id::TARGETS);
            let masters = [(header.id, data)]
                .into_iter()
                .chain(targets.map(|f| (f.header.id, f.data)));
            for (id, data) in masters {
                if !crc_32_holds(data)? {
                    return Err(Error::Format(format!(
                        "the CRC-32 of an element {id:#x} of the Tags does not match its data"
                    )));
                }
            }
        }

        Ok(())
    }

    /// The Tags with `edits` made. `false` when no Tag remains, and nothing
    /// is written.
    ///
    /// A Tag that two of the Tags elements hold is written once, where the
    /// edits leave the same bytes of both. An edit that stopped left its
    /// new Tags beside the old, and the same edit then finds each Tag that
    /// stays in both. A Tag that one Tags element holds twice stays twice
    pub(super) fn write(&self, out: &mut Vec<u8>, edits: &TagEdits) -> Result<bool, Error> {
        let mut data = Vec::new();
        // each Tag as it is written, with the Tags element it was first
        // read from
        let mut first_in: HashMap<Vec<u8>, usize> = HashMap::new();
        for (element, tag) in &self.tags {
            let mut written = Vec::new();
            write_tag(&mut written, tag, edits)?;
            if first_in.get(&written).is_some_and(|first| first != element) {
                continue;
            }

            data.extend_from_slice(&written);
            first_in.entry(written).or_insert(*element);
        }

        let Some(header) = self.header.filter(|_| !data.is_empty()) else {
            return Ok(false);
        };

        write_master(out, header, self.crc, &data);
        Ok(true)
    }
}

/// `tags`, Tag elements one after another, each without the targets
/// `edits` drop. A Tag that loses all its targets of one kind is left out
pub(super) fn without_targets(tags: &[u8], edits: &TagEdits) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(tags.len());
    for tag in children(tags)? {
        if tag.header.id == id::TAG {
            write_tag(&mut out, tag.bytes, edits)?;
        }
    }

    Ok(out)
}

/// Each UID a Targets of the Tag whose data is `tag` names, with the kind
/// of target it is
fn target_uids(tag: &[u8]) -> Result<Vec<(Id, u64)>, Error> {
    let mut targets = Vec::new();
    for field in children(tag)? {
        if field.header.id != id::TARGETS {
            continue;
        }
        for target in children(field.data)? {
            if is_target_uid(target.header.id) {
                targets.push((target.header.id, read_uint(target.data)?));
            }
        }
    }

    Ok(targets)
}

/// The Tag `tag`, with each UID of its Targets that `kept` does not take
/// left out, and each one it takes written as `kept` gives it. A CRC-32
/// the Tag or its Targets start with is counted again
fn write_tag_with_targets(
    out: &mut Vec<u8>,
    tag: &Child,
    kept: &dyn Fn(Id, u64) -> Option<u64>,
) -> Result<(), Error> {
    rebuild(out, tag.header, tag.data, |out, field| {
        if field.header.id != id::TARGETS {
            out.extend_from_slice(field.bytes);
            return Ok(());
        }

        rebuild(out, field.header, field.data, |out, target| {
            let id = target.header.id;
            if !is_target_uid(id) {
                out.extend_from_slice(target.bytes);
                return Ok(());
            }

            let uid = read_uint(target.data)?;
            match kept(id, uid) {
                Some(written) if written == uid => out.extend_from_slice(target.bytes),
                Some(written) => write_uint(out, id, written),
                None => {}
            }
            Ok(())
        })
    })
}

/// `tags`, Tag elements one after another, with each TagTrackUID of `from`
/// naming `to`. A Tag that does not name `from` goes out byte for byte
pub(super) fn retargeted(tags: &[u8], from: u64, to: u64) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(tags.len());
    for tag in children(tags)? {
        let names = |(id, uid): &(Id, u64)| (*id, *uid) == (id::TAG_TRACK_UID, from);
        if tag.header.id != id::TAG || !target_uids(tag.data)?.iter().any(names) {
            out.extend_from_slice(tag.bytes);
            continue;
        }

        write_tag_with_targets(&mut out, &tag, &|id, uid| match (id, uid) {
            (id::TAG_TRACK_UID, uid) if uid == from => Some(to),
            (_, uid) => Some(uid),
        })?;
    }

    Ok(out)
}

/// The Tag elements of `tags` that go with the tracks `uids` into another
/// file: each Tag that names one of them, and names no edition, chapter or
/// attachment, which stay behind. Its TagTrackUIDs of other tracks are
/// left out, and so is one of 0, which stands for every track of the file
/// the Tag is in
pub(super) fn of_tracks(tags: &[u8], uids: &HashSet<u64>) -> Result<Vec<u8>, Error> {
    let goes = |id: Id, uid: u64| id == id::TAG_TRACK_UID && uid != 0 && uids.contains(&uid);
    let mut out = Vec::new();
    for tag in children(tags)? {
        if tag.header.id != id::TAG {
            continue;
        }

        let targets = target_uids(tag.data)?;
        let names_other = targets.iter().any(|(id, _)| *id != id::TAG_TRACK_UID);
        if names_other || !targets.iter().any(|(id, uid)| goes(*id, *uid)) {
            continue;
        }

        match targets.iter().all(|(id, uid)| goes(*id, *uid)) {
            true => out.extend_from_slice(tag.bytes),
            false => {
                write_tag_with_targets(&mut out, &tag, &|id, uid| goes(id, uid).then_some(uid))?
            }
        }
    }

    Ok(out)
}

/// `tags`, Tag elements one after another, without each SimpleTag named
/// one of `names` that a Tag naming one of the tracks `uids` holds itself.
/// A SimpleTag inside another stays. A Tag left with no SimpleTag is left
/// out, since a Tag holds one or more (RFC 9559, 5.1.8.1.2). A CRC-32
/// that a changed Tag starts with is counted again. Every other Tag goes
/// out byte for byte
pub(super) fn without_simple_tags(
    tags: &[u8],
    names: &[&str],
    uids: &HashSet<u64>,
) -> Result<Vec<u8>, Error> {
    let goes = |field: &Child| -> Result<bool, Error> {
        if field.header.id != id::SIMPLE_TAG {
            return Ok(false);
        }

        let name = first_child(field.data, id::TAG_NAME)?;
        // a string ends at its first NUL (RFC 8794, 7.4)
        let name = name.map(|name| {
            name.data
                .split(|byte| *byte == 0)
                .next()
                .unwrap_or_default()
        });

        Ok(name.is_some_and(|name| names.iter().any(|named| named.as_bytes() == name)))
    };

    let mut out = Vec::with_capacity(tags.len());
    for tag in children(tags)? {
        let of_a_track = |(id, uid): &(Id, u64)| *id == id::TAG_TRACK_UID && uids.contains(uid);
        if tag.header.id != id::TAG || !target_uids(tag.data)?.iter().any(of_a_track) {
            out.extend_from_slice(tag.bytes);
            continue;
        }

        let (mut gone, mut left) = (0, 0);
        for field in children(tag.data)? {
            match (field.header.id == id::SIMPLE_TAG, goes(&field)?) {
                (_, true) => gone += 1,
                (true, false) => left += 1,
                (false, false) => {}
            }
        }
        match (gone, left) {
            (0, _) => out.extend_from_slice(tag.bytes),
            (_, 0) => {}
            _ => rebuild(&mut out, tag.header, tag.data, |out, field| {
                if !goes(&field)? {
                    out.extend_from_slice(field.bytes);
                }
                Ok(())
            })?,
        }
    }

    Ok(out)
}

/// The name and the string of each SimpleTag of the Tag elements `tags`
/// that name track `uid` and nothing else, as a track's statistics do. A
/// Tag that does not read gives none
pub(super) fn simple_tags_of_track(tags: &[u8], uid: u64) -> Vec<(String, String)> {
    let text = |data: &[u8]| {
        let text = String::from_utf8_lossy(data);
        text.trim_end_matches('\0').to_owned()
    };
    let mut found = Vec::new();
    for tag in children(tags).unwrap_or_default() {
        if target_uids(tag.data).ok() != Some(vec![(id::TAG_TRACK_UID, uid)]) {
            continue;
        }

        let fields = children(tag.data).unwrap_or_default();
        for simple in fields.iter().filter(|f| f.header.id == id::SIMPLE_TAG) {
            let inside = children(simple.data).unwrap_or_default();
            let of = |id| inside.iter().find(|field| field.header.id == id);
            if let (Some(name), Some(string)) = (of(id::TAG_NAME), of(id::TAG_STRING)) {
                found.push((text(name.data), text(string.data)));
            }
        }
    }

    found
}

/// The UID of each track the Tag elements `tags` name
pub(super) fn named_tracks(tags: &[u8]) -> Result<HashSet<u64>, Error> {
    let mut uids = HashSet::new();
    for tag in children(tags)? {
        for field in children(tag.data)? {
            if field.header.id != id::TARGETS {
                continue;
            }
            for target in children(field.data)? {
                if target.header.id == id::TAG_TRACK_UID {
                    uids.insert(read_uint(target.data)?);
                }
            }
        }
    }

    Ok(uids)
}

/// `tag` without its dropped targets. A Tag that loses all its targets of
/// one kind is left out, since without them it would apply to every
/// track, edition, chapter or attachment
fn write_tag(out: &mut Vec<u8>, tag: &[u8], edits: &TagEdits) -> Result<(), Error> {
    let header = Header::parse(tag)?;
    let data = &tag[header.len()..];
    let fields = children(data)?;
    let mut targets = Vec::new();
    for field in fields.iter().filter(|f| f.header.id == id::TARGETS) {
        for target in children(field.data)? {
            if is_target_uid(target.header.id) {
                targets.push((target.header.id, read_uint(target.data)?));
            }
        }
    }

    let emptied = targets.iter().any(|(kind, _)| {
        (targets.iter())
            .filter(|(id, _)| id == kind)
            .all(|(id, uid)| edits.drops(*id, *uid))
    });
    if emptied {
        return Ok(());
    }

    let kept = (targets.iter()).filter(|(id, uid)| !edits.drops(*id, *uid));
    if kept.count() == targets.len() {
        // nothing of the Tag changes, so it goes out byte for byte, with the
        // CRC-32 it has
        out.extend_from_slice(tag);
        return Ok(());
    }

    rebuild(out, header, data, |out, field| {
        match field.header.id {
            id::TARGETS => rebuild(out, field.header, field.data, |out, target| {
                let id = target.header.id;
                if !is_target_uid(id) || !edits.drops(id, read_uint(target.data)?) {
                    out.extend_from_slice(target.bytes);
                }
                Ok(())
            })?,
            _ => out.extend_from_slice(field.bytes),
        }
        Ok(())
    })
}

/// Whether `id` is a UID a Targets names
fn is_target_uid(id: Id) -> bool {
    matches!(
        id,
        id::TAG_TRACK_UID | id::TAG_EDITION_UID | id::TAG_CHAPTER_UID | id::TAG_ATTACHMENT_UID
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each date is the one the calendar gives it, leap days and the years
    /// before 1970 too, where a DateUTC may lie
    #[test]
    fn a_date_is_written_as_the_calendar_has_it() {
        let cases: [(i64, &str); 8] = [
            (0, "1970-01-01 00:00:00"),
            (1_700_000_000, "2023-11-14 22:13:20"),
            (951_825_600, "2000-02-29 12:00:00"),
            (-1, "1969-12-31 23:59:59"),
            (-2_203_891_200, "1900-03-01 00:00:00"),
            (4_107_542_400, "2100-03-01 00:00:00"),
            (-8_267_875_200, "1708-01-02 00:00:00"),
            (10_000_000_000, "2286-11-20 17:46:40"),
        ];
        for (seconds, written) in cases {
            let date = match seconds >= 0 {
                true => SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64),
                false => SystemTime::UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs()),
            };
            assert_eq!(utc(date), written, "{seconds} seconds from 1970");
        }

        // a second that has begun before 1970 is the one before it
        let before = SystemTime::UNIX_EPOCH - Duration::from_millis(500);
        assert_eq!(utc(before), "1969-12-31 23:59:59");
    }
    use crate::testing::{Element, tag};

    const TITLE: [(&str, &str); 1] = [("TITLE", "t")];

    fn track(uid: u64) -> Element {
        Element::uint(id::TAG_TRACK_UID, uid)
    }

    fn edits<'a>(kept: &'a HashSet<u64>, chapters: Option<&'a ChapterUids>) -> TagEdits<'a> {
        TagEdits::new(kept, chapters, None)
    }

    /// `tags` read as one Tags element and written with `edits`, without
    /// the header
    fn written(tags: &[Element], edits: &TagEdits) -> Option<Vec<u8>> {
        let input = Element::Master(id::TAGS, tags.to_vec()).bytes();
        let header = Header::parse(&input).unwrap();
        let mut source = Tags::default();
        source.read(header, &input[header.len()..]).unwrap();
        let mut out = Vec::new();
        if !source.write(&mut out, edits).unwrap() {
            return None;
        }
        Some(out[Header::parse(&out).unwrap().len()..].to_vec())
    }

    fn bytes(tags: &[Element]) -> Vec<u8> {
        tags.iter().flat_map(Element::bytes).collect()
    }

    #[test]
    fn the_tags_of_dropped_tracks_and_chapters_are_left_out() {
        let chapter = Element::uint(id::TAG_CHAPTER_UID, 7);
        let whole_file = tag(Vec::new(), &TITLE);
        let one = tag(vec![track(1)], &TITLE);
        // TagTrackUID 0 is every track
        let every = tag(vec![track(0)], &TITLE);
        let input = [
            whole_file.clone(),
            one.clone(),
            tag(vec![track(2)], &TITLE),
            tag(vec![track(1), track(2)], &TITLE),
            tag(vec![chapter.clone()], &TITLE),
            tag(vec![chapter, track(1)], &TITLE),
            every.clone(),
        ];
        let kept = HashSet::from([1]);
        let no_chapters = ChapterUids::default();
        let without_chapters = edits(&kept, Some(&no_chapters));

        // a Tag on track 1 in a chapter goes with the chapter
        let expected = [whole_file, one.clone(), one, every];
        assert_eq!(written(&input, &without_chapters), Some(bytes(&expected)));
        assert_eq!(written(&input[2..3], &without_chapters), None);

        // a Tag on track 2 in a chapter goes with the track
        let chapter = Element::uint(id::TAG_CHAPTER_UID, 7);
        let in_chapter = [tag(vec![chapter, track(2)], &TITLE)];
        assert_eq!(written(&in_chapter, &edits(&kept, None)), None);
    }

    /// An edit that stopped leaves its new Tags beside the old. A Tag is
    /// in both where it stays, and the old one of them may still name a
    /// chapter that went. The same edit writes it once
    #[test]
    fn a_tag_that_two_tags_elements_hold_is_written_once() {
        let chapter = |uid| Element::uint(id::TAG_CHAPTER_UID, uid);
        let of_track = tag(vec![track(1)], &TITLE);
        let of_two = tag(vec![chapter(8), chapter(9)], &TITLE);
        let of_one = tag(vec![chapter(8)], &TITLE);
        let old = vec![of_track.clone(), of_track.clone(), of_two];
        let new = vec![of_track.clone(), of_track.clone(), of_one.clone()];
        let mut source = Tags::default();
        for element in [old, new] {
            let input = Element::Master(id::TAGS, element).bytes();
            let header = Header::parse(&input).unwrap();
            source.read(header, &input[header.len()..]).unwrap();
        }
        let tracks = HashSet::from([1]);
        let chapters = ChapterUids {
            chapters: HashSet::from([8]),
            ..ChapterUids::default()
        };

        let mut out = Vec::new();
        let remains = source.write(&mut out, &edits(&tracks, Some(&chapters)));

        // the Tag of the track is twice in each Tags, and stays twice
        assert!(remains.unwrap());
        let written = &out[Header::parse(&out).unwrap().len()..];
        assert_eq!(written, bytes(&[of_track.clone(), of_track, of_one]));
    }

    #[test]
    fn a_dropped_attachment_takes_its_tags_along() {
        let attachment = |uid| Element::uint(id::TAG_ATTACHMENT_UID, uid);
        let input = [
            tag(vec![attachment(5)], &TITLE),
            tag(vec![attachment(6)], &TITLE),
            tag(vec![attachment(5), attachment(6)], &TITLE),
        ];
        let tracks = HashSet::new();
        let kept = HashSet::from([6]);
        let edits = TagEdits {
            attachment_uids: Some(&kept),
            ..edits(&tracks, None)
        };

        let expected = [input[1].clone(), tag(vec![attachment(6)], &TITLE)];
        assert_eq!(written(&input, &edits), Some(bytes(&expected)));
    }
}
