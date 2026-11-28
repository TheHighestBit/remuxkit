use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::ops::{ControlFlow, Range};

use crate::matroska::block::{MAX_BLOCK_HEAD, block_head};
use crate::matroska::ebml::{Header, children, first_child, read_int, read_uint, read_vint};
use crate::matroska::read::{ends_cluster, read_data, too_large, unknown_size};
use crate::matroska::{Error, id};

/// The largest block a read takes. A frame of 8K video in a high quality
/// encode is a few MiB
const MOST_BLOCK_BYTES: u64 = 1 << 28;

/// The most bytes an element header takes: a 4-byte ID and an 8-byte size
const MOST_HEADER_BYTES: u64 = 12;

/// The bytes read at a time while looking for a cluster past damage
const RESYNC_CHUNK: usize = 1 << 16;

/// The bytes a Cluster's element starts with
const CLUSTER_ID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];

/// A block of a track the extraction reads
#[derive(Debug)]
pub(super) struct ReadBlock {
    pub(super) track: u64,
    /// Ticks after its cluster's Timestamp
    pub(super) timecode: i16,
    /// A SimpleBlock's flag. A block in a group is a keyframe when no
    /// ReferenceBlock names another block
    pub(super) keyframe: bool,
    /// The block after its head: the lacing, then the frames
    laced: Vec<u8>,
    /// Where each frame lies in `laced`
    frames: Vec<Range<usize>>,
    /// `None` for a SimpleBlock
    pub(super) group: Option<GroupFields>,
}

/// What a BlockGroup holds beside its Block
#[derive(Debug, Default)]
pub(super) struct GroupFields {
    /// BlockDuration, in ticks
    pub(super) duration: Option<u64>,
    pub(super) codec_state: Option<Vec<u8>>,
    /// The BlockAdditional of the first BlockMore, whatever its BlockAddID
    pub(super) addition: Option<Vec<u8>>,
    /// Nanoseconds of padding at the block's end. Negative at its start
    pub(super) discard_padding: Option<i64>,
}

impl ReadBlock {
    /// The block's frames, unlaced
    pub(super) fn frames(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.frames.iter().map(|frame| &self.laced[frame.clone()])
    }
}

/// One cluster's blocks of the tracks an extraction reads
#[derive(Debug)]
pub(super) struct ReadCluster {
    /// Ticks. 0 when the cluster has no Timestamp
    pub(super) timestamp: u64,
    pub(super) blocks: Vec<ReadBlock>,
}

/// Why the read of an element stopped
enum Stop {
    /// The file ends inside the element
    CutShort,
    Damaged(String),
    Io(io::Error),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Stop {
        match error {
            Error::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof => Stop::CutShort,
            Error::Io(e) => Stop::Io(e),
            Error::Format(reason) => Stop::Damaged(reason),
        }
    }
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Stop {
        Error::Io(error).into()
    }
}

/// Reads a Segment's clusters one at a time. A file that ends inside a
/// cluster ends the read there. Damage is passed over to the next cluster.
/// Both leave a warning
pub(super) struct ClusterReader {
    input: BufReader<File>,
    /// The file's length in bytes
    len: u64,
    /// Where the Segment ends. `None` when its size is unknown
    end: Option<u64>,
    /// The header that ended a cluster of unknown size
    pending: Option<Header>,
    /// The file ended inside an element, or no cluster follows damage
    ended: bool,
    warnings: Vec<String>,
}

impl ClusterReader {
    /// A reader of the file of `len` bytes on `input`, from `first`, where
    /// the first Cluster starts, to `end`
    pub(super) fn new(
        mut input: BufReader<File>,
        len: u64,
        first: u64,
        end: Option<u64>,
    ) -> io::Result<ClusterReader> {
        input.seek(SeekFrom::Start(first))?;

        Ok(ClusterReader {
            input,
            len,
            end,
            pending: None,
            ended: false,
            warnings: Vec::new(),
        })
    }

    pub(super) fn position(&mut self) -> io::Result<u64> {
        self.input.stream_position()
    }

    /// The warnings of the damage and the cut-off end the read met so far
    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// The blocks of the next cluster whose track `wanted` takes. Elements
    /// between the clusters are passed over. `None` at the Segment's end,
    /// or where a second Segment starts
    pub(super) fn next_cluster(
        &mut self,
        wanted: &dyn Fn(u64) -> bool,
    ) -> Result<Option<ReadCluster>, Error> {
        while !self.ended {
            let at = self.position()?;
            let header = match self.next_header() {
                Ok(Some(header)) => header,
                Ok(None) => return Ok(None),
                Err(error) => {
                    self.stopped(at, error.into())?;
                    continue;
                }
            };

            match (header.id, header.size) {
                (id::CLUSTER, size) => return self.cluster(size, wanted).map(Some),
                (id::EBML | id::SEGMENT, _) => return Ok(None),
                (_, Some(size)) => {
                    let after = self.position()?.saturating_add(size).min(self.len);
                    self.input.seek(SeekFrom::Start(after))?;
                }
                (other, None) => {
                    self.stopped(at, Stop::Damaged(unknown_size(other).to_string()))?
                }
            }
        }

        Ok(None)
    }

    /// The next header of the Segment's level. `None` past its end
    fn next_header(&mut self) -> Result<Option<Header>, Error> {
        if let Some(header) = self.pending.take() {
            return Ok(Some(header));
        }

        if let Some(end) = self.end
            && self.input.stream_position()? >= end
        {
            return Ok(None);
        }

        let at = self.position()?;
        match Header::read(&mut self.input) {
            // a header cut short by the file's end
            Err(Error::Format(_)) if at + MOST_HEADER_BYTES > self.len => {
                Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())
            }
            read => read,
        }
    }

    /// The cluster of `size` bytes whose children start where the input
    /// is. A cluster of unknown size ends at the first element that cannot
    /// be its child. A file that ends inside it, or damage in it, ends it
    /// with the blocks read before
    fn cluster(
        &mut self,
        size: Option<u64>,
        wanted: &dyn Fn(u64) -> bool,
    ) -> Result<ReadCluster, Error> {
        let mut cluster = ReadCluster {
            timestamp: 0,
            blocks: Vec::new(),
        };
        let mut left = size;
        // where the next child starts. A child that is read takes the bytes
        // of its element and no more, so the count holds, and the input is
        // asked where it is once a cluster and not three times a block
        let mut at = self.position()?;
        loop {
            match self.cluster_child(at, &mut left, &mut cluster, wanted) {
                Ok(ControlFlow::Continue(whole)) => at += whole,
                Ok(ControlFlow::Break(())) => return Ok(cluster),
                Err(stop) => {
                    self.stopped(at, stop)?;
                    return Ok(cluster);
                }
            }
        }
    }

    /// Reads the cluster's next child, which starts at `at`, into
    /// `cluster`. `left` counts the cluster's bytes still to read.
    /// Continues with the bytes the child took. Breaks at the cluster's end
    fn cluster_child(
        &mut self,
        at: u64,
        left: &mut Option<u64>,
        cluster: &mut ReadCluster,
        wanted: &dyn Fn(u64) -> bool,
    ) -> Result<ControlFlow<(), u64>, Stop> {
        debug_assert_eq!(self.position().ok(), Some(at), "the count left the input");
        if *left == Some(0) {
            return Ok(ControlFlow::Break(()));
        }

        let Some(field) = self.next_header_in_cluster(at)? else {
            return match left {
                Some(_) => Err(Stop::CutShort),
                None => Ok(ControlFlow::Break(())),
            };
        };
        if left.is_none() && ends_cluster(field.id) {
            self.pending = Some(field);
            return Ok(ControlFlow::Break(()));
        }

        let size = field.size.ok_or_else(|| unknown_size(field.id))?;
        let whole = field.len() as u64 + size;
        if let Some(left) = left {
            *left = (left.checked_sub(whole)).ok_or_else(|| {
                Error::Format(format!("element {:#x} runs past its cluster", field.id))
            })?;
        }

        if at.saturating_add(whole) > self.len {
            return Err(Stop::CutShort);
        }

        let block = match field.id {
            id::TIMESTAMP => {
                cluster.timestamp = read_uint(&read_data(&mut self.input, field)?)?;
                None
            }
            id::SIMPLE_BLOCK => self.simple_block(field, wanted)?,
            id::BLOCK_GROUP => self.block_group(field, wanted)?,
            _ => {
                self.input.seek_relative(size as i64)?;
                None
            }
        };
        cluster.blocks.extend(block);

        Ok(ControlFlow::Continue(whole))
    }

    /// The next header inside a cluster, which starts at `at`. `None` at
    /// the file's end
    fn next_header_in_cluster(&mut self, at: u64) -> Result<Option<Header>, Stop> {
        match Header::read(&mut self.input) {
            Err(Error::Format(_)) if at + MOST_HEADER_BYTES > self.len => Err(Stop::CutShort),
            read => Ok(read?),
        }
    }

    /// Ends the read at the element at `at` that `stop` stopped, with a
    /// warning. Damage goes on at the next cluster after it
    fn stopped(&mut self, at: u64, stop: Stop) -> Result<(), Error> {
        let reason = match stop {
            Stop::Io(error) => return Err(Error::Io(error)),
            Stop::CutShort => {
                self.ended = true;
                self.warnings.push(format!(
                    "the source ends inside an element at byte {at}. Its tracks end there"
                ));
                return Ok(());
            }
            Stop::Damaged(reason) => reason,
        };

        self.pending = None;
        match self.next_cluster_start(at + 1)? {
            Some(next) => self.warnings.push(format!(
                "the source is damaged at byte {at}: {reason}. The tracks go on at the cluster at byte {next}"
            )),
            None => {
                self.ended = true;
                self.warnings.push(format!(
                    "the source is damaged at byte {at}: {reason}. No cluster follows, and the tracks end there"
                ));
            }
        }

        Ok(())
    }

    /// Looks for the first cluster that starts at `from` or after, and
    /// moves the input there. A cluster starts with its ID, a size that
    /// reads, and a Timestamp or CRC-32 as its first child
    fn next_cluster_start(&mut self, from: u64) -> Result<Option<u64>, Error> {
        self.input.seek(SeekFrom::Start(from))?;
        let mut window = Vec::with_capacity(2 * RESYNC_CHUNK);
        let mut window_at = from;
        loop {
            let read = (&mut self.input)
                .take(RESYNC_CHUNK as u64)
                .read_to_end(&mut window)?;
            let at_end = read == 0;

            let mut search = 0;
            while let Some(found) =
                (window[search..].windows(CLUSTER_ID.len())).position(|bytes| bytes == CLUSTER_ID)
            {
                let candidate = search + found;
                // a cluster's header and its first child's need 2 + 12 bytes
                if window.len() - candidate < 2 * MOST_HEADER_BYTES as usize && !at_end {
                    break;
                }

                if starts_cluster(&window[candidate..]) {
                    let next = window_at + candidate as u64;
                    self.input.seek(SeekFrom::Start(next))?;
                    return Ok(Some(next));
                }

                search = candidate + 1;
            }

            if at_end {
                return Ok(None);
            }

            // keep what may hold the start of a cluster's header
            let kept = window.len().saturating_sub(2 * MOST_HEADER_BYTES as usize);
            window.drain(..kept);
            window_at += kept as u64;
        }
    }

    /// The SimpleBlock of `header`, when its track is wanted. Another
    /// track's is passed over once its head is read
    fn simple_block(
        &mut self,
        header: Header,
        wanted: &dyn Fn(u64) -> bool,
    ) -> Result<Option<ReadBlock>, Error> {
        let size = header.size.ok_or_else(|| unknown_size(header.id))?;
        let mut head_bytes = [0; MAX_BLOCK_HEAD];
        let head_len = usize::try_from(size).map_or(MAX_BLOCK_HEAD, |s| s.min(MAX_BLOCK_HEAD));
        self.input.read_exact(&mut head_bytes[..head_len])?;
        let head = block_head(&head_bytes[..head_len])?;
        let rest = size - head_len as u64;
        if !wanted(head.track) {
            self.input.seek_relative(rest as i64)?;
            return Ok(None);
        }

        if size > MOST_BLOCK_BYTES {
            return Err(too_large(header.id, MOST_BLOCK_BYTES));
        }

        let mut laced = head_bytes[head.length..head_len].to_vec();
        laced.resize(laced.len() + rest as usize, 0);
        self.input
            .read_exact(&mut laced[head_len - head.length..])?;

        Ok(Some(ReadBlock {
            track: head.track,
            timecode: head.timecode,
            keyframe: head.keyframe(),
            frames: unlace(&laced, head.lacing())?,
            laced,
            group: None,
        }))
    }

    /// The Block of the BlockGroup of `header` and its fields, when its
    /// track is wanted. A group without a Block is passed over
    fn block_group(
        &mut self,
        header: Header,
        wanted: &dyn Fn(u64) -> bool,
    ) -> Result<Option<ReadBlock>, Error> {
        let data = read_data(&mut self.input, header)?;
        let fields = children(&data)?;
        let Some(block) = fields.iter().find(|field| field.header.id == id::BLOCK) else {
            return Ok(None);
        };
        let head = block_head(block.data)?;
        if !wanted(head.track) {
            return Ok(None);
        }

        let mut group = GroupFields::default();
        let mut references = false;
        let mut additions_read = false;
        for field in &fields {
            match field.header.id {
                id::BLOCK_DURATION => group.duration = Some(read_uint(field.data)?),
                id::REFERENCE_BLOCK => references |= read_int(field.data)? != 0,
                id::CODEC_STATE => group.codec_state = Some(field.data.to_vec()),
                id::DISCARD_PADDING => group.discard_padding = Some(read_int(field.data)?),
                id::BLOCK_ADDITIONS if !additions_read => {
                    group.addition = first_addition(field.data);
                    additions_read = true;
                }
                _ => {}
            }
        }

        let laced = block.data[head.length..].to_vec();
        Ok(Some(ReadBlock {
            track: head.track,
            timecode: head.timecode,
            keyframe: !references,
            frames: unlace(&laced, head.lacing())?,
            laced,
            group: Some(group),
        }))
    }
}

/// The BlockAdditional of the first BlockMore of the BlockAdditions whose
/// data is `additions`. Additions that cannot be read hold none
fn first_addition(additions: &[u8]) -> Option<Vec<u8>> {
    let more = first_child(additions, id::BLOCK_MORE).ok()??;
    let additional = first_child(more.data, id::BLOCK_ADDITIONAL).ok()??;

    Some(additional.data.to_vec())
}

/// Whether `bytes` start with a Cluster's header and a Timestamp or a
/// CRC-32 header after it
fn starts_cluster(bytes: &[u8]) -> bool {
    let Ok(header) = Header::parse(bytes) else {
        return false;
    };
    let first_child = bytes
        .get(header.len()..)
        .and_then(|after| Header::parse(after).ok());

    header.id == id::CLUSTER
        && first_child.is_some_and(|child| matches!(child.id, id::TIMESTAMP | id::CRC_32))
}

/// Where each frame lies in a block's data after its head, laced as
/// `lacing`, the lacing bits of its flags
fn unlace(laced: &[u8], lacing: u8) -> Result<Vec<Range<usize>>, Error> {
    let cut = || Error::Format("a laced block is cut short".to_owned());
    if lacing == 0 {
        return Ok(std::iter::once(0..laced.len()).collect());
    }

    let (&last_index, mut rest) = laced.split_first().ok_or_else(cut)?;
    let count = usize::from(last_index) + 1;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        // Xiph: each size but the last as bytes that add up, 255 going on
        0x02 => {
            for _ in 1..count {
                let mut size = 0;
                loop {
                    let (&byte, after) = rest.split_first().ok_or_else(cut)?;
                    rest = after;
                    size += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }

                sizes.push(size);
            }
        }
        // EBML: the first size as a vint, each next one as a signed
        // difference from the one before. One frame codes no size
        0x06 if count > 1 => {
            let (first, length) = read_vint(rest).ok_or_else(cut)?;
            rest = &rest[usize::from(length)..];
            let mut size = i128::from(first);
            sizes.push(size_of_lace(size)?);
            for _ in 2..count {
                let (raw, length) = read_vint(rest).ok_or_else(cut)?;
                rest = &rest[usize::from(length)..];
                let bias = (1i128 << (7 * u32::from(length) - 1)) - 1;
                size += i128::from(raw) - bias;
                sizes.push(size_of_lace(size)?);
            }
        }
        0x06 => {}
        // fixed: every frame the same size
        _ => {
            if !rest.len().is_multiple_of(count) {
                return Err(Error::Format(format!(
                    "a block of {} bytes does not split into {count} frames of one size",
                    rest.len()
                )));
            }
            sizes.resize(count - 1, rest.len() / count);
        }
    }

    let mut at = laced.len() - rest.len();
    let mut frames = Vec::with_capacity(count);
    for size in sizes {
        let end = at.checked_add(size).filter(|&end| end <= laced.len());
        let end = end.ok_or_else(cut)?;
        frames.push(at..end);
        at = end;
    }
    frames.push(at..laced.len());

    Ok(frames)
}

/// A frame size of EBML lacing. Fails for a negative one
fn size_of_lace(size: i128) -> Result<usize, Error> {
    usize::try_from(size).map_err(|_| Error::Format(format!("a laced frame of {size} bytes")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matroska::layout::Layout;
    use crate::testing::{Element, block_group, cluster, matroska, simple_block};

    /// The clusters of the Matroska file `bytes`, their blocks of track 1,
    /// and the read's warnings
    fn clusters_of(bytes: &[u8]) -> (Vec<ReadCluster>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, bytes).unwrap();
        let mut input = BufReader::new(File::open(&path).unwrap());
        let layout = Layout::read(&mut input).unwrap();
        let segment = layout.segment.data_at();
        let end = (layout.segment.header.size).map(|size| segment + size);
        let len = bytes.len() as u64;
        let mut reader = ClusterReader::new(input, len, segment, end).unwrap();
        let mut clusters = Vec::new();
        while let Some(cluster) = reader.next_cluster(&|track| track == 1).unwrap() {
            clusters.push(cluster);
        }

        (clusters, reader.take_warnings())
    }

    /// A block's timecode and frames
    type Timed<'a> = (i16, Vec<&'a [u8]>);

    /// Each cluster's time, and each of its blocks' timecode and frames
    fn timed(clusters: &[ReadCluster]) -> Vec<(u64, Vec<Timed<'_>>)> {
        fn blocks(c: &ReadCluster) -> Vec<Timed<'_>> {
            (c.blocks.iter())
                .map(|b| (b.timecode, b.frames().collect()))
                .collect()
        }

        clusters.iter().map(|c| (c.timestamp, blocks(c))).collect()
    }

    #[test]
    fn the_blocks_of_the_wanted_track_are_read_with_their_group_s_fields() {
        let group = block_group(
            1,
            -2,
            &[3],
            vec![
                Element::uint(id::BLOCK_DURATION, 40),
                Element::Data(id::REFERENCE_BLOCK, vec![0xFE]),
                Element::Data(id::CODEC_STATE, vec![9, 9]),
                Element::Data(id::DISCARD_PADDING, vec![0xFF, 0x38]),
            ],
        );
        let unsized_cluster = Element::Unsized(
            id::CLUSTER,
            vec![
                simple_block(1, 0, &[4]),
                Element::uint(id::TIMESTAMP, 2000),
                Element::Data(id::VOID, vec![0; 3]),
            ],
        );
        let segment = vec![
            cluster(
                1000,
                vec![simple_block(2, 0, &[1]), simple_block(1, 5, &[2]), group],
            ),
            Element::Data(id::CUES, vec![0; 4]),
            unsized_cluster,
            cluster(3000, vec![simple_block(2, 0, &[5])]),
        ];
        let (clusters, warnings) = clusters_of(&matroska(segment));

        assert_eq!(
            timed(&clusters),
            [
                (1000, vec![(5, vec![&[2][..]]), (-2, vec![&[3]])]),
                (2000, vec![(0, vec![&[4][..]])]),
                (3000, vec![])
            ]
        );
        let group = clusters[0].blocks[1].group.as_ref().unwrap();
        assert_eq!(group.duration, Some(40));
        assert!(!clusters[0].blocks[1].keyframe);
        assert_eq!(group.codec_state.as_deref(), Some(&[9, 9][..]));
        assert_eq!(group.discard_padding, Some(-200));
        assert!(clusters[0].blocks[0].keyframe);
        assert!(warnings.is_empty());
    }

    #[test]
    fn additions_that_cannot_be_read_hold_none() {
        let more = Element::Master(
            id::BLOCK_MORE,
            vec![Element::Data(id::BLOCK_ADDITIONAL, vec![7])],
        );
        let additions = |additions| {
            block_group(
                1,
                0,
                &[1],
                vec![
                    additions,
                    Element::Master(id::BLOCK_ADDITIONS, vec![more.clone()]),
                ],
            )
        };
        // a BlockMore said to run past its BlockAdditions
        let cut = Element::Data(id::BLOCK_ADDITIONS, vec![0xA6, 0x85, 0x01]);
        let read = Element::Master(id::BLOCK_ADDITIONS, vec![more.clone()]);
        let segment = vec![cluster(
            0,
            vec![additions(cut), additions(read), simple_block(1, 1, &[2])],
        )];
        let (clusters, warnings) = clusters_of(&matroska(segment));

        let blocks = &clusters[0].blocks;
        assert_eq!(blocks.len(), 3);
        let addition = |index: usize| blocks[index].group.as_ref().unwrap().addition.clone();
        assert_eq!(addition(0), None);
        assert_eq!(addition(1), Some(vec![7]));
        assert!(warnings.is_empty());
    }

    #[test]
    fn the_read_ends_with_the_segment() {
        let mut bytes = matroska(vec![cluster(0, vec![simple_block(1, 0, &[1])])]);
        // not an element
        bytes.extend([0, 0, 0, 0]);
        let (clusters, warnings) = clusters_of(&bytes);
        assert_eq!(clusters.len(), 1);
        assert!(warnings.is_empty());
    }

    #[test]
    fn a_file_cut_inside_a_cluster_ends_with_the_blocks_before_the_cut() {
        let blocks = (0..3).map(|n| simple_block(1, n, &[n as u8; 20])).collect();
        let mut bytes = matroska(vec![
            cluster(0, vec![simple_block(1, 0, &[9])]),
            cluster(100, blocks),
        ]);
        bytes.truncate(bytes.len() - 10);
        let (clusters, warnings) = clusters_of(&bytes);

        let frames: Vec<usize> = clusters.iter().map(|c| c.blocks.len()).collect();
        assert_eq!(frames, [1, 2], "the third block is cut short");
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("ends inside an element"),
            "{warnings:?}"
        );
    }

    #[test]
    fn damage_is_passed_over_to_the_next_cluster() {
        let segment = vec![
            cluster(
                0,
                vec![simple_block(1, 0, &[1]), simple_block(1, 1, &[2; 8])],
            ),
            cluster(100, vec![simple_block(1, 0, &[3])]),
            cluster(200, vec![simple_block(1, 0, &[4])]),
        ];
        let mut bytes = matroska(segment);
        let second_block = simple_block(1, 1, &[2; 8]).bytes();
        let at = (bytes.windows(second_block.len()))
            .position(|window| window == second_block)
            .unwrap();
        // an ID that starts with a zero byte
        bytes[at] = 0;
        bytes[at + 1] = 0;
        let (clusters, warnings) = clusters_of(&bytes);

        assert_eq!(
            timed(&clusters),
            [
                (0, vec![(0, vec![&[1][..]])]),
                (100, vec![(0, vec![&[3][..]])]),
                (200, vec![(0, vec![&[4][..]])]),
            ]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("damaged at byte"), "{warnings:?}");
    }

    #[test]
    fn every_lacing_splits_the_frames() {
        let frames = |laced: &[u8], lacing| -> Vec<Vec<u8>> {
            let ranges = unlace(laced, lacing).unwrap();
            ranges
                .into_iter()
                .map(|range| laced[range].to_vec())
                .collect()
        };
        assert_eq!(frames(&[1, 2, 3], 0), [vec![1, 2, 3]]);

        // Xiph: 2 frames before the last, of 256 and 1 bytes
        let mut xiph = vec![2, 255, 1, 1];
        xiph.extend([7; 256]);
        xiph.extend([8, 9, 9]);
        let unlaced = frames(&xiph, 0x02);
        assert_eq!(
            unlaced.iter().map(Vec::len).collect::<Vec<_>>(),
            [256, 1, 2]
        );
        assert_eq!(unlaced[1], [8]);

        // EBML: 3 bytes, then 3 - 1 = 2 bytes, then the rest
        let ebml = [2, 0x83, 0xBE, 1, 1, 1, 2, 2, 3, 3, 3, 3];
        assert_eq!(
            frames(&ebml, 0x06),
            [vec![1, 1, 1], vec![2, 2], vec![3, 3, 3, 3]]
        );

        let fixed = [2, 1, 1, 2, 2, 3, 3];
        assert_eq!(frames(&fixed, 0x04), [vec![1, 1], vec![2, 2], vec![3, 3]]);

        // a lace of one frame codes no size, in any lacing
        for lacing in [0x02, 0x04, 0x06] {
            assert_eq!(frames(&[0, 0x81, 5], lacing), [vec![0x81, 5]], "{lacing}");
        }
    }

    #[test]
    fn a_lacing_that_runs_past_its_block_fails() {
        assert!(unlace(&[], 0x02).is_err());
        assert!(unlace(&[1, 255], 0x02).is_err(), "cut inside a size");
        assert!(unlace(&[1, 9, 1, 2], 0x02).is_err(), "a size past the end");
        assert!(unlace(&[1, 1, 2, 3], 0x04).is_err(), "3 bytes in 2 frames");
        // EBML: 1 byte, then a difference of -2
        assert!(unlace(&[2, 0x81, 0xBD, 1, 1], 0x06).is_err());
    }
}
