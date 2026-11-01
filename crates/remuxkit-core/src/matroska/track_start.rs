use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow::{self, Break, Continue};
use std::path::Path;

use super::copy::{
    DEFAULT_TIMESTAMP_SCALE, MAX_BLOCK_HEAD, block_head, cut_short, ends_cluster, read_data, skip,
    timestamp_scale, too_large, unknown_size,
};
use super::ebml::{Header, child, first_child, read_uint};
use super::id::{self, Id};
use super::index::seek_entries;
use super::{Error, FrameBuf};

/// The most bytes of clusters a read takes. A minute of a Blu-ray's
/// largest audio, 5.1 PCM at 24 bits and 192 kHz, is 207 MB
const MOST_CLUSTER_BYTES: u64 = 1 << 29;

/// The largest Tracks a read takes. A FLAC track's CodecPrivate may hold
/// cover art
const MOST_TRACKS_BYTES: u64 = 16 << 20;

/// The largest Info a read takes
const MOST_INFO_BYTES: u64 = 1 << 20;

/// The largest SeekHead a read takes. One that lists every cluster of a
/// long film is a few hundred KiB
const MOST_SEEK_HEAD_BYTES: u64 = 1 << 20;

/// How many SeekHeads a read follows. mkvpropedit chains a second one to
/// the first when an edit outgrows it
const MOST_SEEK_HEADS: usize = 8;

/// The largest frame a read gives
const MOST_FRAME_BYTES: u64 = 1 << 26;

/// A track's entry, and the frame of its first block
#[derive(Debug)]
pub(crate) struct TrackStart {
    /// The data of the track's TrackEntry
    pub(crate) entry: Vec<u8>,
    /// The frame of the track's first block. `None` when that block is
    /// laced, lies more than `most_lead_nanos` past the file's first block
    /// or more than `MOST_CLUSTER_BYTES` into the clusters, or is missing
    pub(crate) first_frame: Option<FrameBuf>,
}

/// The entry and the first frame of track `number` in the Matroska file
/// `path`, looked for up to `most_lead_nanos` past the file's first block.
/// Info and Tracks past the first Cluster, where an edit can move them,
/// are read through the SeekHeads. Fails when the file cannot be read or
/// is malformed, has no entry of the track, or the track's first frame is
/// larger than `MOST_FRAME_BYTES`
pub(crate) fn read_track_start(
    path: &Path,
    number: u64,
    most_lead_nanos: u64,
) -> Result<TrackStart, Error> {
    let mut input = BufReader::new(File::open(path)?);
    let (segment, _) = open_segment(&mut input)?;
    let head = read_head(&mut input, segment)?;
    let tracks = (head.tracks.as_deref())
        .ok_or_else(|| Error::Format("the file has no Tracks".to_owned()))?;
    let entry = track_entry(tracks, number)?
        .ok_or_else(|| Error::Format(format!("the file has no track {number}")))?;
    let scale =
        (head.info.as_deref().map(timestamp_scale).transpose()?).unwrap_or(DEFAULT_TIMESTAMP_SCALE);

    let first_frame = match head.first_cluster {
        Some(at) => {
            input.seek(SeekFrom::Start(at))?;
            let mut search = Search::new(number, most_lead_nanos / scale.max(1));
            search.first_frame(&mut input)?
        }
        None => None,
    };

    Ok(TrackStart { entry, first_frame })
}

/// Reads past the EBML header of the Matroska file on `input`, and its
/// Segment's header. Returns where the Segment's data starts, and its
/// size when the header gives one
pub(super) fn open_segment(input: &mut BufReader<File>) -> Result<(u64, Option<u64>), Error> {
    let not_matroska = || Error::Format("the input is not a Matroska file".to_owned());
    let ebml = Header::read(input)?.filter(|header| header.id == id::EBML);
    skip(input, ebml.ok_or_else(not_matroska)?)?;
    let segment = Header::read(input)?.filter(|header| header.id == id::SEGMENT);
    let segment = segment.ok_or_else(not_matroska)?;

    Ok((input.stream_position()?, segment.size))
}

/// The data of the entry of track `number` among the children of
/// `tracks`, a Tracks' data. `None` when it has none
pub(super) fn track_entry(tracks: &[u8], number: u64) -> Result<Option<Vec<u8>>, Error> {
    let mut at = 0;
    while at < tracks.len() {
        let entry = child(tracks, at)?;
        at += entry.bytes.len();
        if entry.header.id != id::TRACK_ENTRY {
            continue;
        }
        if let Some(field) = first_child(entry.data, id::TRACK_NUMBER)?
            && read_uint(field.data)? == number
        {
            return Ok(Some(entry.data.to_vec()));
        }
    }

    Ok(None)
}

/// What a Segment holds ahead of its first Cluster, or names in its
/// SeekHeads
#[derive(Debug, Default)]
pub(super) struct SegmentHead {
    pub(super) info: Option<Vec<u8>>,
    tracks: Option<Vec<u8>>,
    /// Where the first Cluster starts in the file
    pub(super) first_cluster: Option<u64>,
}

/// The Info, the Tracks and the first Cluster's place of the Segment whose
/// data starts at `segment`, read from where `input` is, at the Segment's
/// first child. Info or Tracks that comes after a Cluster is read where a
/// SeekHead says it is. One that is too large is passed over
pub(super) fn read_head(input: &mut BufReader<File>, segment: u64) -> Result<SegmentHead, Error> {
    let mut head = SegmentHead::default();
    let mut seek_heads = VecDeque::new();
    loop {
        let at = input.stream_position()?;
        let Some(header) = Header::read(input)? else {
            break;
        };
        match header.id {
            id::CLUSTER => {
                head.first_cluster = Some(at);
                break;
            }
            id::INFO if head.info.is_none() => {
                head.info = read_capped(input, header, MOST_INFO_BYTES)?;
            }
            id::TRACKS if head.tracks.is_none() => {
                head.tracks = read_capped(input, header, MOST_TRACKS_BYTES)?;
            }
            id::SEEK_HEAD => {
                seek_heads.push_back(at);
                skip(input, header)?;
            }
            _ => skip(input, header)?,
        }
    }

    if head.info.is_none() || head.tracks.is_none() {
        read_sought(input, segment, seek_heads, &mut head)?;
    }

    Ok(head)
}

/// Fills in the Info and the Tracks `head` lacks, from where the SeekHeads
/// at `seek_heads` on `input` say they are. Their positions count from
/// `segment`, where the Segment's data starts. A SeekHead may name another,
/// and `MOST_SEEK_HEADS` are followed. A SeekHead, an Info or a Tracks
/// that is malformed or too large is passed over
fn read_sought(
    input: &mut BufReader<File>,
    segment: u64,
    mut seek_heads: VecDeque<u64>,
    head: &mut SegmentHead,
) -> Result<(), Error> {
    let mut followed = Vec::new();
    while let Some(at) = seek_heads.pop_front() {
        if followed.len() == MOST_SEEK_HEADS {
            break;
        }
        if followed.contains(&at) {
            continue;
        }
        followed.push(at);

        let read = read_at(input, at, id::SEEK_HEAD, MOST_SEEK_HEAD_BYTES);
        let Some(data) = passed_over(read)? else {
            continue;
        };
        let Ok(entries) = seek_entries(&data) else {
            continue;
        };
        for (target, position) in entries {
            let Some(at) = segment.checked_add(position) else {
                continue;
            };
            let (slot, most) = match target {
                id::SEEK_HEAD => {
                    seek_heads.push_back(at);
                    continue;
                }
                id::INFO => (&mut head.info, MOST_INFO_BYTES),
                id::TRACKS => (&mut head.tracks, MOST_TRACKS_BYTES),
                _ => continue,
            };
            if slot.is_none() {
                *slot = passed_over(read_at(input, at, target, most))?;
            }
        }
    }

    Ok(())
}

/// The data of the element at `at` on `input`, when it is a `target` of
/// at most `most` bytes. `None` for another element
fn read_at(
    input: &mut BufReader<File>,
    at: u64,
    target: Id,
    most: u64,
) -> Result<Option<Vec<u8>>, Error> {
    input.seek(SeekFrom::Start(at))?;
    let header = Header::read(input)?.filter(|header| header.id == target);

    match header {
        Some(header) => read_capped(input, header, most),
        None => Ok(None),
    }
}

/// The data of `header`'s element. `None` once it is passed over for
/// being larger than `most` bytes
fn read_capped(
    input: &mut BufReader<File>,
    header: Header,
    most: u64,
) -> Result<Option<Vec<u8>>, Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    if size > most {
        skip(input, header)?;
        return Ok(None);
    }

    read_data(input, header).map(Some)
}

/// `read`, with a malformed element passed over as `None`. An I/O error
/// still fails
fn passed_over<T>(read: Result<Option<T>, Error>) -> Result<Option<T>, Error> {
    match read {
        Err(Error::Format(_)) => Ok(None),
        read => read,
    }
}

/// The search for the first frame of one track, through a file's
/// clusters
struct Search {
    number: u64,
    /// How many ticks past the file's first block the search goes
    most_lead: u64,
    /// The time of the file's first block, once one is timed
    first_time: Option<u64>,
    /// The bytes of clusters read so far
    cluster_bytes: u64,
}

impl Search {
    fn new(number: u64, most_lead: u64) -> Search {
        Search {
            number,
            most_lead,
            first_time: None,
            cluster_bytes: 0,
        }
    }

    /// The first frame of the track in the clusters that start where
    /// `input` is
    fn first_frame(&mut self, input: &mut BufReader<File>) -> Result<Option<FrameBuf>, Error> {
        let mut next = Header::read(input)?;
        while let Some(header) = next {
            next = match header.id {
                id::CLUSTER => match self.cluster(input, header.size)? {
                    Continue(next) => next,
                    Break(frame) => return Ok(frame),
                },
                _ => {
                    skip(input, header)?;
                    Header::read(input)?
                }
            };
        }

        Ok(None)
    }

    /// Searches the cluster of `size` bytes whose children start where
    /// `input` is. Each child is read on its own. A cluster of unknown size
    /// ends at the first element that cannot be its child. Continues with
    /// the header that follows the cluster
    fn cluster(
        &mut self,
        input: &mut BufReader<File>,
        size: Option<u64>,
    ) -> Result<ControlFlow<Option<FrameBuf>, Option<Header>>, Error> {
        let mut left = size;
        // Matroska puts the cluster's Timestamp first. A block ahead of it
        // has no time
        let mut timestamp = None;
        loop {
            if left == Some(0) {
                return Ok(Continue(Header::read(input)?));
            }
            let Some(field) = Header::read(input)? else {
                return Ok(Break(None));
            };
            if left.is_none() && ends_cluster(field.id) {
                return Ok(Continue(Some(field)));
            }

            let size = field.size.ok_or_else(|| unknown_size(field.id))?;
            let whole = field.len() as u64 + size;
            if let Some(left) = &mut left {
                *left = (left.checked_sub(whole)).ok_or_else(|| {
                    Error::Format(format!("element {:#x} runs past its cluster", field.id))
                })?;
            }
            self.cluster_bytes += whole;
            if self.cluster_bytes > MOST_CLUSTER_BYTES {
                return Ok(Break(None));
            }

            let searched = match field.id {
                id::TIMESTAMP => {
                    if let Some(data) = read_capped(input, field, 8)? {
                        timestamp = Some(read_uint(&data)?);
                    }
                    Continue(())
                }
                id::SIMPLE_BLOCK => self.block(input, field.id, size, timestamp)?,
                id::BLOCK_GROUP => self.block_group(input, size, timestamp)?,
                _ => {
                    skip(input, field)?;
                    Continue(())
                }
            };
            if let Break(frame) = searched {
                return Ok(Break(frame));
            }
        }
    }

    /// Searches the BlockGroup of `size` bytes whose children start where
    /// `input` is, of a cluster at `timestamp`. Its Block is searched as
    /// `block` does, and the rest is passed over
    fn block_group(
        &mut self,
        input: &mut BufReader<File>,
        size: u64,
        timestamp: Option<u64>,
    ) -> Result<ControlFlow<Option<FrameBuf>>, Error> {
        let mut left = size;
        while left > 0 {
            let field = Header::read(input)?.ok_or_else(|| cut_short(id::BLOCK_GROUP))?;
            let size = field.size.ok_or_else(|| unknown_size(field.id))?;
            left = (left.checked_sub(field.len() as u64 + size)).ok_or_else(|| {
                Error::Format(format!("element {:#x} runs past its BlockGroup", field.id))
            })?;
            if field.id != id::BLOCK {
                skip(input, field)?;
                continue;
            }

            let searched = self.block(input, field.id, size, timestamp)?;
            if searched.is_continue() {
                skip(input, Header::new(id::BLOCK_GROUP, left))?;
            }
            return Ok(searched);
        }

        Ok(Continue(()))
    }

    /// Whether the block `id`, a SimpleBlock or a Block, of `size` bytes
    /// where `input` is, of a cluster at `timestamp`, ends the search. It
    /// breaks with the track's first frame, or with `None` for a laced
    /// block or one past the lead. A block of another track is passed over
    /// once its head is read
    fn block(
        &mut self,
        input: &mut BufReader<File>,
        id: Id,
        size: u64,
        timestamp: Option<u64>,
    ) -> Result<ControlFlow<Option<FrameBuf>>, Error> {
        let mut head_bytes = [0; MAX_BLOCK_HEAD];
        let head_len =
            usize::try_from(size).map_or(MAX_BLOCK_HEAD, |size| size.min(MAX_BLOCK_HEAD));
        input.read_exact(&mut head_bytes[..head_len])?;
        let head = block_head(&head_bytes[..head_len])?;
        if let Some(timestamp) = timestamp {
            let time = timestamp.saturating_add_signed(head.timecode.into());
            let first = *self.first_time.get_or_insert(time);
            if time.saturating_sub(first) > self.most_lead {
                return Ok(Break(None));
            }
        }

        let rest = size - head_len as u64;
        if head.track != self.number {
            skip(input, Header::new(id, rest))?;
            return Ok(Continue(()));
        }
        if head.laced() {
            return Ok(Break(None));
        }
        if size > MOST_FRAME_BYTES {
            return Err(too_large(id, MOST_FRAME_BYTES));
        }

        let mut frame = head_bytes[head.length..head_len].to_vec();
        input.take(rest).read_to_end(&mut frame)?;
        if frame.len() as u64 != size - head.length as u64 {
            return Err(cut_short(id));
        }

        Ok(Break(Some(frame)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matroska::ebml::{children, uint_child};
    use crate::testing::{
        Element, block, block_group, cluster, matroska, seek_head, simple_block, track_entry,
    };

    const MINUTE_NANOS: u64 = 60_000_000_000;

    /// The start of track `number` in a Matroska file of `segment`, looked
    /// for up to a minute into it
    fn start_of(number: u64, segment: Vec<Element>) -> Result<TrackStart, Error> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska(segment)).unwrap();

        read_track_start(&path, number, MINUTE_NANOS)
    }

    /// The first frame of track 1 in a Matroska file of `segment`
    fn first_frame_in(segment: Vec<Element>) -> Option<FrameBuf> {
        start_of(1, segment).unwrap().first_frame
    }

    /// An Info whose ticks last `scale` nanoseconds
    fn info(scale: u64) -> Element {
        Element::Master(id::INFO, vec![Element::uint(id::TIMESTAMP_SCALE, scale)])
    }

    /// Tracks 1 to 3, with UIDs 101 to 103
    fn tracks() -> Element {
        let entries = (1..=3).map(|number| track_entry(number, 100 + number, Vec::new()));
        Element::Master(id::TRACKS, entries.collect())
    }

    /// A cluster at `ticks` holding a second of two TrueHD tracks, 2 and 3:
    /// 1,200 blocks of each
    fn truehd_cluster(ticks: u64) -> Element {
        let blocks = (0..1200).flat_map(|_| [simple_block(2, 0, &[2]), simple_block(3, 0, &[3])]);

        cluster(ticks, blocks.collect())
    }

    /// How many bytes `elements` take, written out
    fn written_len(elements: &[&Element]) -> u64 {
        elements
            .iter()
            .map(|element| element.bytes().len() as u64)
            .sum()
    }

    #[test]
    fn a_track_s_first_frame_is_read_up_to_a_minute_into_the_file() {
        // the video starts after 59 s of two TrueHD tracks, 141,600 blocks
        let mut segment = vec![info(1_000_000), tracks()];
        segment.extend((0..59).map(|second| truehd_cluster(second * 1000)));
        segment.push(cluster(59_000, vec![simple_block(1, 0, &[1, 1])]));
        assert_eq!(first_frame_in(segment), Some(vec![1, 1]));
    }

    #[test]
    fn a_first_frame_past_the_minute_gives_none() {
        let segment = vec![
            info(1_000_000),
            tracks(),
            cluster(0, vec![simple_block(2, 0, &[2])]),
            cluster(61_000, vec![simple_block(1, 0, &[1])]),
        ];
        assert_eq!(first_frame_in(segment), None);
    }

    #[test]
    fn a_track_without_a_block_gives_no_frame() {
        let segment = vec![info(1_000_000), tracks(), truehd_cluster(0)];
        assert_eq!(first_frame_in(segment), None);
    }

    #[test]
    fn a_title_that_is_not_utf_8_does_not_stop_the_read() {
        let latin1 = Element::Data(id::TITLE, b"Z\xe9zz".to_vec());
        let info = Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000), latin1],
        );
        let segment = vec![info, tracks(), cluster(0, vec![simple_block(1, 0, &[1])])];
        assert_eq!(first_frame_in(segment), Some(vec![1]));
    }

    #[test]
    fn a_laced_first_block_gives_no_frame() {
        // Xiph lacing: frames [7] and [8]
        let laced = Element::Data(id::SIMPLE_BLOCK, block(1, 0, 0x82, &[1, 1, 7, 8]));
        let segment = vec![info(1_000_000), tracks(), cluster(0, vec![laced])];
        assert_eq!(first_frame_in(segment), None);
    }

    #[test]
    fn a_block_group_s_block_is_read_wherever_it_lies_in_the_group() {
        let duration_first = Element::Master(
            id::BLOCK_GROUP,
            vec![
                Element::uint(id::BLOCK_DURATION, 40),
                Element::Data(id::BLOCK, block(2, 0, 0, &[2])),
            ],
        );
        let additions = Element::Data(id::BLOCK_ADDITIONS, vec![0; 40]);
        let video = block_group(1, 0, &[1, 1], vec![additions]);
        let segment = vec![
            info(1_000_000),
            tracks(),
            cluster(0, vec![duration_first, video]),
        ];
        assert_eq!(first_frame_in(segment), Some(vec![1, 1]));
    }

    #[test]
    fn a_cluster_of_unknown_size_is_read_up_to_the_next_cluster() {
        let unsized_cluster = |ticks, blocks: Vec<Element>| {
            let mut children = vec![Element::uint(id::TIMESTAMP, ticks)];
            children.extend(blocks);
            Element::Unsized(id::CLUSTER, children)
        };
        // a Void does not end a cluster of unknown size
        let void = Element::Data(id::VOID, vec![0; 8]);
        let segment = vec![
            info(1_000_000),
            tracks(),
            unsized_cluster(0, vec![simple_block(2, 0, &[2]), void]),
            unsized_cluster(40, vec![simple_block(1, 0, &[1, 1])]),
        ];
        assert_eq!(first_frame_in(segment), Some(vec![1, 1]));
    }

    #[test]
    fn a_child_that_runs_past_its_cluster_fails() {
        // the block's header says 12 bytes, and the cluster ends after 5
        let mut data = Element::uint(id::TIMESTAMP, 0).bytes();
        data.extend(&simple_block(1, 0, &[1; 8]).bytes()[..5]);
        let segment = vec![info(1_000_000), tracks(), Element::Data(id::CLUSTER, data)];
        let failed = start_of(1, segment).unwrap_err().to_string();
        assert!(failed.contains("runs past its cluster"), "{failed}");
    }

    #[test]
    fn a_block_ahead_of_its_cluster_s_timestamp_starts_no_lead() {
        // the file starts at 120 s. Timed from 0, the video would lie past
        // the minute
        let late_timestamp = Element::Master(
            id::CLUSTER,
            vec![
                simple_block(2, 0, &[2]),
                Element::uint(id::TIMESTAMP, 120_000),
                simple_block(2, 20, &[2]),
            ],
        );
        let segment = vec![
            info(1_000_000),
            tracks(),
            late_timestamp,
            cluster(120_040, vec![simple_block(1, 0, &[1])]),
        ];
        assert_eq!(first_frame_in(segment), Some(vec![1]));
    }

    #[test]
    fn info_and_tracks_moved_past_the_clusters_are_read_through_the_seek_head() {
        // ticks of 10 µs, which the moved Info gives. At Matroska's
        // default of 1 ms, 59 s would lie past the minute
        let (info, tracks) = (info(10_000), tracks());
        let first = cluster(0, vec![simple_block(2, 0, &[2])]);
        let video = cluster(5_900_000, vec![simple_block(1, 0, &[1, 1])]);
        // `seek_head` writes each position in eight bytes, so its length
        // does not hang on them
        let seek_head_len = written_len(&[&seek_head(&[(id::INFO, 0), (id::TRACKS, 0)])]);
        let info_at = seek_head_len + written_len(&[&first, &video]);
        let tracks_at = info_at + written_len(&[&info]);

        let seeks = seek_head(&[(id::INFO, info_at), (id::TRACKS, tracks_at)]);
        let start = start_of(1, vec![seeks, first, video, info, tracks]).unwrap();
        assert_eq!(start.first_frame, Some(vec![1, 1]));
        let fields = children(&start.entry).unwrap();
        assert_eq!(uint_child(&fields, id::TRACK_UID).unwrap(), Some(101));
    }

    #[test]
    fn a_seek_head_that_names_another_is_followed() {
        // the first SeekHead names only the second, past the clusters,
        // which names Tracks
        let (info, tracks) = (info(1_000_000), tracks());
        let clusters = cluster(0, vec![simple_block(1, 0, &[1])]);
        let first_len = written_len(&[&seek_head(&[(id::SEEK_HEAD, 0)])]);
        let second_at = first_len + written_len(&[&info, &clusters]);
        let tracks_at = second_at + written_len(&[&seek_head(&[(id::TRACKS, 0)])]);

        let segment = vec![
            seek_head(&[(id::SEEK_HEAD, second_at)]),
            info,
            clusters,
            seek_head(&[(id::TRACKS, tracks_at)]),
            tracks,
        ];
        assert_eq!(first_frame_in(segment), Some(vec![1]));
    }

    #[test]
    fn a_malformed_seek_head_is_passed_over() {
        // its one byte starts an ID the SeekHead ends inside
        let malformed = Element::Data(id::SEEK_HEAD, vec![0x42]);
        let (info, tracks) = (info(1_000_000), tracks());
        let clusters = cluster(0, vec![simple_block(1, 0, &[1])]);
        let seeks_len = written_len(&[&seek_head(&[(id::TRACKS, 0)])]);
        let tracks_at = written_len(&[&malformed, &info, &clusters]) + seeks_len;

        let seeks = seek_head(&[(id::TRACKS, tracks_at)]);
        let segment = vec![malformed, seeks, info, clusters, tracks];
        assert_eq!(first_frame_in(segment), Some(vec![1]));
    }

    #[test]
    fn a_seek_head_that_names_itself_is_followed_once() {
        let segment = vec![
            seek_head(&[(id::SEEK_HEAD, 0)]),
            info(1_000_000),
            cluster(0, vec![simple_block(1, 0, &[1])]),
        ];
        let failed = start_of(1, segment).unwrap_err().to_string();
        assert!(failed.contains("no Tracks"), "{failed}");
    }

    #[test]
    fn a_file_without_the_track_fails() {
        let segment = vec![info(1_000_000), tracks(), truehd_cluster(0)];
        let missing = start_of(4, segment).unwrap_err().to_string();
        assert!(missing.contains("no track 4"), "{missing}");
    }
}
